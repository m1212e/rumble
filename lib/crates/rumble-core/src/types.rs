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
use crate::graphql::{SchemaTypes, gql_err, type_ref};
use crate::value::json_to_gql;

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

/// An output object whose fields are read from the JSON a resolver returns.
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

/// A GraphQL type string split into its shape.
pub enum Shape<'a> {
    List(&'a str),
    Named(&'a str),
}

pub fn shape(ty: &str) -> Shape<'_> {
    let ty = ty.trim().trim_end_matches('!');
    match ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        Some(inner) => Shape::List(inner),
        None => Shape::Named(ty),
    }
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

        match shape(ty) {
            Shape::List(inner) => match value {
                Json::Array(items) => {
                    Ok(Json::Array(items.into_iter().map(|v| self.parse(inner, v)).collect::<Result<_, _>>()?))
                }
                // GraphQL coerces a single value to a list
                other => Ok(Json::Array(vec![self.parse(inner, other)?])),
            },
            Shape::Named(name) => {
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

                self.output_leaf(name, value).map(|value| Some(FieldValue::value(value)))
            }
        }
    }

    /// An enum or scalar value of a resolver's result.
    fn output_leaf(&self, name: &str, value: Json) -> Result<Gql, Error> {
        if let Some(e) = self.enums.get(name) {
            return match value {
                Json::String(v) if e.values.contains(&v) => Ok(Gql::Enum(async_graphql::Name::new(v))),
                other => Err(Error::new(format!("`{other}` is not a value of `{name}`"))),
            };
        }

        let value = match self.scalars.get(name).and_then(|s| s.serialize.as_ref()) {
            Some(serialize) => serialize(value)?,
            None => built_in(name, value),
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

/// A JSON Schema as a URL, the one thing a GraphQL schema can say about a
/// scalar's values. The client generator reads it.
fn schema_url(schema: &Json) -> String {
    let escaped = schema.to_string().bytes().fold(String::new(), |mut url, byte| {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b':' | b',' => url.push(byte.into()),
            _ => url += &format!("%{byte:02X}"),
        }

        url
    });

    format!("data:application/schema+json,{escaped}")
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

/// A field read from the JSON behind its object.
fn json_field(field: &TypedName, types: &Arc<Types>) -> Field {
    let shared = Arc::new((field.clone(), types.clone()));
    let resolved = Field::new(&field.name, type_ref(&field.ty), move |ctx| {
        let (field, types) = &*shared;
        let value = ctx.parent_value.try_downcast_ref::<ObjectValue>().and_then(|parent| {
            let value = parent.0.get(&field.name).cloned().unwrap_or(Json::Null);
            types.output(&field.ty, value).map_err(gql_err)
        });

        FieldFuture::new(async move { value })
    });

    described!(resolved, field.description)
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
        ("BigInt", number) => crate::value::big_int(number),
        (_, value) => value,
    }
}
