//! Types the host adds to the schema besides its models: scalars with their
//! own parsing (e.g. `EmailAddress`), input objects with validation (e.g.
//! `AddressInput`), plain object types (e.g. `Address`) and enums. Custom fields
//! use them by name in their argument and output types.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::Value as Gql;
use async_graphql::dynamic::{Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, Scalar};
use serde_json::Value as Json;

use crate::Error;

/// Turns one JSON value into another, or rejects it.
pub type Codec = Arc<dyn Fn(Json) -> Result<Json, Error> + Send + Sync>;

#[derive(Clone)]
pub struct ScalarType {
    pub name: String,
    pub description: Option<String>,

    /// Checks and normalizes input values.
    pub parse: Option<Codec>,

    /// Checks and normalizes output values.
    pub serialize: Option<Codec>,
}

#[derive(Clone)]
pub struct InputType {
    pub name: String,
    pub description: Option<String>,

    /// Field name and GraphQL type.
    pub fields: Vec<(String, String)>,

    /// Runs on the whole value after its fields were parsed.
    pub validate: Option<Codec>,
}

/// An output object whose fields are read from the JSON a resolver returns.
#[derive(Clone)]
pub struct ObjectType {
    pub name: String,
    pub description: Option<String>,

    /// Field name and GraphQL type.
    pub fields: Vec<(String, String)>,
}

/// An enum: resolvers return and arguments receive its values as strings.
#[derive(Clone)]
pub struct EnumType {
    pub name: String,
    pub description: Option<String>,
    pub values: Vec<String>,
}

/// The host's types by name.
#[derive(Clone, Default)]
pub struct Types {
    pub scalars: HashMap<String, ScalarType>,
    pub inputs: HashMap<String, InputType>,
    pub objects: HashMap<String, ObjectType>,
    pub enums: HashMap<String, EnumType>,
}

/// A GraphQL type string split into its shape.
enum Shape<'a> {
    List(&'a str),
    Named(&'a str),
}

fn shape(ty: &str) -> Shape<'_> {
    let ty = ty.trim().trim_end_matches('!');
    match ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        Some(inner) => Shape::List(inner),
        None => Shape::Named(ty),
    }
}

impl Types {
    /// Parses an argument value of type `ty`: scalars through their `parse`,
    /// input objects field by field and then through `validate`.
    pub fn parse(&self, ty: &str, value: Json) -> Result<Json, Error> {
        if value.is_null() {
            return Ok(value);
        }

        match shape(ty) {
            Shape::List(inner) => match value {
                Json::Array(items) => {
                    Ok(Json::Array(items.into_iter().map(|v| self.parse(inner, v)).collect::<Result<_, _>>()?))
                }
                // GraphQL coerces a single value to a list
                other => Ok(Json::Array(vec![self.parse(inner, other)?])),
            },
            Shape::Named(name) => {
                if let Some(s) = self.scalars.get(name) {
                    return match &s.parse {
                        Some(parse) => parse(value),
                        None => Ok(value),
                    };
                }

                if let Some(input) = self.inputs.get(name) {
                    let Json::Object(mut fields) = value else {
                        return Err(Error::new(format!("expected an object for `{name}`")));
                    };

                    for (field, field_ty) in &input.fields {
                        if let Some(v) = fields.remove(field) {
                            fields.insert(field.clone(), self.parse(field_ty, v)?);
                        }
                    }

                    let value = Json::Object(fields);

                    return match &input.validate {
                        Some(validate) => validate(value),
                        None => Ok(value),
                    };
                }

                Ok(value)
            }
        }
    }

    /// The field value of a resolver's JSON result of type `ty`.
    pub fn output(&self, ty: &str, value: Json) -> Result<Option<FieldValue<'static>>, Error> {
        if value.is_null() {
            return Ok(None);
        }

        match shape(ty) {
            Shape::List(inner) => {
                let Json::Array(items) = value else {
                    return Err(Error::new(format!("expected a list for `{ty}`")));
                };

                let items = items
                    .into_iter()
                    .map(|v| Ok(self.output(inner, v)?.unwrap_or(FieldValue::NULL)))
                    .collect::<Result<Vec<_>, Error>>()?;

                Ok(Some(FieldValue::list(items)))
            }
            Shape::Named(name) => {
                if self.objects.contains_key(name) {
                    return Ok(Some(FieldValue::owned_any(ObjectValue(value))));
                }

                if let Some(e) = self.enums.get(name) {
                    return match value {
                        Json::String(v) if e.values.contains(&v) => {
                            Ok(Some(FieldValue::value(Gql::Enum(async_graphql::Name::new(v)))))
                        }
                        other => Err(Error::new(format!("`{other}` is not a value of `{name}`"))),
                    };
                }

                let value = match self.scalars.get(name).and_then(|s| s.serialize.as_ref()) {
                    Some(serialize) => serialize(value)?,
                    None => built_in(name, value),
                };

                Ok(Some(FieldValue::value(Gql::from_json(value).map_err(|e| Error::new(e.to_string()))?)))
            }
        }
    }

    /// The schema types for the host's types.
    pub(crate) fn schema_types(self: &Arc<Self>) -> (Vec<Scalar>, Vec<InputObject>, Vec<Object>, Vec<Enum>) {
        let scalars = self
            .scalars
            .values()
            .map(|s| {
                let mut scalar = Scalar::new(&s.name);
                if let Some(d) = &s.description {
                    scalar = scalar.description(d.clone());
                }

                scalar
            })
            .collect();

        let inputs = self
            .inputs
            .values()
            .map(|i| {
                let mut input = InputObject::new(&i.name);
                for (name, ty) in &i.fields {
                    input = input.field(InputValue::new(name.clone(), crate::graphql::type_ref(ty)));
                }

                if let Some(d) = &i.description {
                    input = input.description(d.clone());
                }

                input
            })
            .collect();

        let objects = self
            .objects
            .values()
            .map(|o| {
                let mut object = Object::new(&o.name);
                for (name, ty) in &o.fields {
                    let types = self.clone();
                    let key = name.clone();
                    let field_ty = ty.clone();
                    object = object.field(Field::new(name.clone(), crate::graphql::type_ref(ty), move |ctx| {
                        let types = types.clone();
                        let key = key.clone();
                        let field_ty = field_ty.clone();

                        FieldFuture::new(async move {
                            let parent = ctx.parent_value.try_downcast_ref::<ObjectValue>()?;
                            let value = parent.0.get(&key).cloned().unwrap_or(Json::Null);

                            types
                                .output(&field_ty, value)
                                .map_err(|e| async_graphql::Error::new(e.message().to_string()))
                        })
                    }));
                }

                if let Some(d) = &o.description {
                    object = object.description(d.clone());
                }

                object
            })
            .collect();

        let enums = self
            .enums
            .values()
            .map(|e| {
                let mut gql = Enum::new(&e.name);
                for v in &e.values {
                    gql = gql.item(v.clone());
                }

                if let Some(d) = &e.description {
                    gql = gql.description(d.clone());
                }

                gql
            })
            .collect();

        (scalars, inputs, objects, enums)
    }
}

/// The JSON behind an [`ObjectType`] value.
pub(crate) struct ObjectValue(pub Json);

/// A host's value as the scalar `name` writes it: ids as text, and days
/// without a time.
fn built_in(name: &str, value: Json) -> Json {
    match (name, value) {
        ("ID", Json::Number(id)) => Json::String(id.to_string()),
        ("Date", Json::String(mut day)) => {
            // `Date` objects arrive as `2024-05-01T00:00:00.000Z`
            day.truncate(day.find('T').unwrap_or(day.len()));
            Json::String(day)
        }
        (_, value) => value,
    }
}
