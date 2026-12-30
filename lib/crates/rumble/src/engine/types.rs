//! Types the host adds to the schema besides its models: scalars with their
//! own parsing (e.g. `EmailAddress`), input objects with validation (e.g.
//! `AddressInput`), plain object types (e.g. `Address`) and enums. Custom fields
//! use them by name in their argument and output types.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::Value as Gql;
use async_graphql::dynamic::{Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, Scalar};
use async_graphql::registry::MetaTypeName;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value as Json;

use crate::engine::graphql::{SchemaTypes, gql_err, type_ref};
use crate::engine::scalars;
use crate::engine::value::json_to_gql;
use crate::engine::{Error, Resolved};

/// `$ty` with a description, if it has one.
macro_rules! described {
    ($ty:expr, $description:expr) => {
        match &$description {
            Some(text) => $ty.description(text.clone()),
            None => $ty,
        }
    };
}

pub(crate) use described;

/// Turns one JSON value into another, or rejects it.
pub type Codec = Arc<dyn Fn(Json) -> Result<Json, Error> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ScalarType {
    pub name: String,
    pub description: Option<String>,

    /// Checks and converts what clients send.
    pub parse: Option<Codec>,

    /// Converts what clients get; sent as it is without.
    pub serialize: Option<Codec>,

    /// What its values look like to clients, for the descriptions of REST and
    /// MCP and for generated clients: any JSON without.
    pub json_schema: Option<Json>,
}

impl std::fmt::Debug for ScalarType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalarType").field("name", &self.name).finish_non_exhaustive()
    }
}

/// An argument, or a field of an input or object type.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedName {
    pub name: String,

    /// Its GraphQL type, e.g. `ID!`.
    pub ty: String,

    pub description: Option<String>,
}

impl TypedName {
    pub fn new(name: impl Into<String>, ty: impl Into<String>) -> Self {
        Self { name: name.into(), ty: ty.into(), description: None }
    }

    pub(crate) fn input(&self) -> InputValue {
        described!(InputValue::new(&self.name, type_ref(&self.ty)), self.description)
    }
}

#[derive(Clone)]
pub struct InputType {
    pub name: String,
    pub description: Option<String>,

    pub fields: Vec<TypedName>,

    /// Runs on the whole value after its fields were parsed.
    pub validate: Option<Codec>,
}

/// An output object whose fields are read from what a resolver returns.
#[derive(Clone)]
pub struct ObjectType {
    pub name: String,
    pub description: Option<String>,

    pub fields: Vec<TypedName>,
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

/// The type itself or that of its items, of a text like `[String!]!`.
pub fn nullable(ty: &str) -> MetaTypeName<'_> {
    MetaTypeName::create(ty.trim()).unwrap_non_null()
}

impl Types {
    /// Whether one of them is called `name`.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.scalars.contains_key(name)
            || self.inputs.contains_key(name)
            || self.objects.contains_key(name)
            || self.enums.contains_key(name)
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.scalars.remove(name);
        self.inputs.remove(name);
        self.objects.remove(name);
        self.enums.remove(name);
    }

    /// Parses an argument value of type `ty`: scalars through their `parse`,
    /// input objects field by field and then through `validate`.
    pub fn parse(&self, ty: &str, value: Json) -> Result<Json, Error> {
        if value.is_null() {
            return Ok(value);
        }

        match nullable(ty) {
            MetaTypeName::List(inner) => match value {
                Json::Array(items) => {
                    Ok(Json::Array(items.into_iter().map(|v| self.parse(inner, v)).collect::<Result<_, _>>()?))
                }
                // GraphQL coerces a single value to a list
                other => Ok(Json::Array(vec![self.parse(inner, other)?])),
            },
            MetaTypeName::Named(name) | MetaTypeName::NonNull(name) => {
                if let Some(scalar) = self.scalars.get(name) {
                    return match &scalar.parse {
                        Some(parse) => parse(value),
                        None => Ok(value),
                    };
                }

                match (self.inputs.get(name), value) {
                    (Some(input), value) => self.parse_input(name, input, value),
                    // clients may write an id as a number
                    (None, Json::Number(id)) if name == "ID" => Ok(Json::String(id.to_string())),
                    (None, value) => Ok(value),
                }
            }
        }
    }

    fn parse_input(&self, name: &str, input: &InputType, value: Json) -> Result<Json, Error> {
        let Json::Object(mut fields) = value else {
            return Err(Error::new(format!("expected an object for `{name}`")));
        };

        for TypedName { name, ty, .. } in &input.fields {
            if let Some(value) = fields.get_mut(name) {
                *value = self.parse(ty, value.take())?;
            }
        }

        let value = Json::Object(fields);

        match &input.validate {
            Some(validate) => validate(value),
            None => Ok(value),
        }
    }

    /// The field value of a resolver's JSON result of type `ty`. One that doesn't
    /// fit is a mistake of the host, so its error is internal.
    pub fn output(&self, ty: &str, value: impl Into<Resolved>) -> Result<Option<FieldValue<'static>>, Error> {
        let value = value.into();
        if value.is_null() {
            let is_required = ty.trim_end().ends_with('!');
            return if is_required { Err(Error::internal(format!("expected `{ty}`, got nothing"))) } else { Ok(None) };
        }

        match nullable(ty) {
            MetaTypeName::List(inner) => {
                let Some(items) = value.into_items() else {
                    return Err(Error::internal(format!("expected a list for `{ty}`")));
                };

                let items = items
                    .into_iter()
                    .map(|v| Ok(self.output(inner, v)?.unwrap_or(FieldValue::NULL)))
                    .collect::<Result<Vec<_>, Error>>()?;

                Ok(Some(FieldValue::list(items)))
            }
            MetaTypeName::Named(name) | MetaTypeName::NonNull(name) => {
                if self.objects.contains_key(name) {
                    return Ok(Some(FieldValue::owned_any(value)));
                }

                self.output_leaf(name, value.into_json()?).map(|value| Some(FieldValue::value(value)))
            }
        }
    }

    /// An enum or scalar value of a resolver's result.
    fn output_leaf(&self, name: &str, value: Json) -> Result<Gql, Error> {
        if let Some(e) = self.enums.get(name) {
            return match value {
                Json::String(v) if e.values.contains(&v) => Ok(Gql::Enum(async_graphql::Name::new(v))),
                other => Err(Error::internal(format!("`{other}` is not a value of `{name}`"))),
            };
        }

        let value = match self.scalars.get(name).and_then(|s| s.serialize.as_ref()) {
            Some(serialize) => serialize(value)?,
            None => built_in(name, &value)
                .ok_or_else(|| Error::internal(format!("expected a value of `{name}`, got `{value}`")))?,
        };

        json_to_gql(value)
    }

    /// Adds the host's types to the schema.
    pub(crate) fn add_to(self: &Arc<Self>, mut schema: SchemaTypes) -> Result<SchemaTypes, Error> {
        for scalar in self.scalars.values() {
            schema = schema.add(scalar.schema_type(), "a scalar")?;
        }

        for input in self.inputs.values() {
            schema = schema.add(input.schema_type(), "an input type")?;
        }

        for object in self.objects.values() {
            schema = schema.add(object.schema_type(self), "an object type")?;
        }

        for e in self.enums.values() {
            schema = schema.add(e.schema_type(), "an enum")?;
        }

        Ok(schema)
    }
}

impl ScalarType {
    fn schema_type(&self) -> Scalar {
        let scalar = described!(Scalar::new(&self.name), self.description);
        match &self.json_schema {
            Some(schema) => scalar.specified_by_url(schema_url(schema)),
            None => scalar,
        }
    }
}

/// What a JSON Schema has escaped in a URL.
const ESCAPED: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~').remove(b':').remove(b',');

/// A JSON Schema as a URL, the one thing a GraphQL schema can say about a
/// scalar's values. The client generator reads it.
fn schema_url(schema: &Json) -> String {
    format!("data:application/schema+json,{}", utf8_percent_encode(&schema.to_string(), ESCAPED))
}

impl InputType {
    fn schema_type(&self) -> InputObject {
        let fields = self.fields.iter().map(TypedName::input);
        described!(fields.fold(InputObject::new(&self.name), InputObject::field), self.description)
    }
}

impl ObjectType {
    fn schema_type(&self, types: &Arc<Types>) -> Object {
        let fields = self.fields.iter().map(|field| json_field(field, types));
        described!(fields.fold(Object::new(&self.name), Object::field), self.description)
    }
}

impl EnumType {
    fn schema_type(&self) -> Enum {
        described!(self.values.iter().cloned().fold(Enum::new(&self.name), Enum::item), self.description)
    }
}

/// A field read from the [`Resolved`] behind its object.
fn json_field(field: &TypedName, types: &Arc<Types>) -> Field {
    let shared = Arc::new((field.clone(), types.clone()));
    let resolved = Field::new(&field.name, type_ref(&field.ty), move |ctx| {
        let shared = shared.clone();
        let value = ctx.parent_value.try_downcast_ref::<Resolved>().map(|parent| parent.field(&shared.0.name));

        FieldFuture::new(async move {
            let (field, types) = &*shared;
            let value = value?.loaded().await.map_err(gql_err)?;
            types.output(&field.ty, value).map_err(gql_err)
        })
    });

    described!(resolved, field.description)
}

/// A host's value as the scalar `name` writes it: ids as text, and days
/// without a time. Numbers may come as text, as databases send the large ones,
/// and text as another value. `None` when the scalar can't hold it.
fn built_in(name: &str, value: &Json) -> Option<Json> {
    match (name, value) {
        ("ID" | "String", Json::Number(_)) | ("String", Json::Bool(_)) => Some(value.to_string().into()),
        ("ID" | "String", _) => value.is_string().then(|| value.clone()),
        // `Date` objects arrive as `2024-05-01T00:00:00.000Z`
        ("Date", Json::String(date)) => Some(date.split('T').next()?.into()),
        ("Int", _) => i32::try_from(whole(value)?).ok().map(Json::from),
        ("BigInt", Json::String(digits)) if whole(value).is_none() => {
            digits.parse::<i128>().ok().map(|_| value.clone())
        }
        ("BigInt", _) => Some(crate::engine::value::big_int(whole(value)?.into())),
        ("Decimal", _) => scalars::parse_decimal(value).ok().map(Json::from),
        ("Float", Json::String(number)) => number.parse::<f64>().ok().filter(|n| n.is_finite()).map(Json::from),
        ("Float", _) => value.is_number().then(|| value.clone()),
        ("Boolean", _) => value.is_boolean().then(|| value.clone()),
        _ => Some(value.clone()),
    }
}

fn whole(value: &Json) -> Option<i64> {
    match value {
        Json::String(digits) => digits.parse().ok(),
        _ => value.as_i64(),
    }
}
