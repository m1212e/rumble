//! Finds the scalars among the types of the models' fields: a column whose
//! field is an `EmailAddress` is one in the API, too.
//!
//! The schema of a model names the types of its fields only by id, so every
//! scalar that can be a field submits itself to a list, as Toasty's models do.

use std::marker::PhantomData;
use std::sync::Arc;

use crate::engine::meta::ModelHints;
use crate::engine::types::{ScalarType, Types};
use crate::engine::value;
use toasty::schema::{Embed, Load, inventory};
use toasty::stmt::IntoExpr;
use toasty_core::schema::app::{EmbeddedStruct, FieldTy, Model, ModelId, Schema};
use toasty_core::stmt::{Type, Value, ValueRecord};

use crate::api::rows::key_of;
use crate::{Error, InputType, Json, OutputType};

/// A type that is a scalar, and maybe the type of a model's field.
pub struct ColumnScalar {
    /// Its id as the type of a field; `None` without `toasty::Embed`.
    pub newtype: fn() -> Option<ModelId>,

    /// The scalar of a column that holds the given type.
    pub scalar: fn(Type) -> ScalarType,

    pub register: fn(&mut Types),
}

inventory::collect!(ColumnScalar);

/// Tells whether `T` can be a field, which the derive can't see:
/// `newtype_id()` is the method below if `T` is embedded, and else the one of
/// [`NotEmbedded`].
pub struct Probe<T>(pub PhantomData<T>);

impl<T: Embed + 'static> Probe<T> {
    pub fn newtype_id(self) -> Option<ModelId> {
        Some(T::id())
    }

    pub fn scalar(self, stored: Type) -> ScalarType
    where
        T: OutputType + InputType + Load<Output = T> + IntoExpr<T>,
    {
        ScalarType {
            name: <T as OutputType>::type_ref().trim_end_matches('!').into(),
            description: None,
            parse: Some(Arc::new(to_stored::<T>)),
            serialize: Some(Arc::new(move |json| from_stored::<T>(&stored, &json))),
            json_schema: None,
        }
    }
}

pub trait NotEmbedded: Sized {
    fn newtype_id(self) -> Option<ModelId> {
        None
    }

    fn scalar(self, _stored: Type) -> ScalarType {
        unreachable!("only the types of fields are asked for it")
    }
}

impl<T> NotEmbedded for Probe<T> {}

/// What the database holds for a client's value.
fn to_stored<T: InputType + IntoExpr<T>>(json: Json) -> Result<Json, Error> {
    let fields = key_of(&T::from_json(json)?)?;
    Ok(fields.first().map_or(Json::Null, value::to_json))
}

/// What clients get of a value the database holds.
fn from_stored<T: OutputType + Load<Output = T>>(stored: &Type, json: &Json) -> Result<Json, Error> {
    let newtype = Value::Record(ValueRecord::from_vec(vec![value::from_json(stored, json)?]));
    T::load(newtype).map_err(|e| Error::internal(e.to_string()))?.into_json()
}

/// The scalars the models of `schema` have as fields: what the engine has to
/// know, and those to add to the types of the API.
pub(crate) fn of(schema: &Schema) -> Result<(ModelHints, Vec<&'static ColumnScalar>), Error> {
    let mut hints = ModelHints::default();
    let mut used = Vec::new();

    for known in inventory::iter::<ColumnScalar> {
        let model = (known.newtype)().and_then(|id| schema.models().find(|model| model.id() == id));
        let Some(Model::EmbeddedStruct(newtype)) = model else { continue };

        let scalar = (known.scalar)(plain_value(newtype)?);
        hints.scalars.insert(newtype.id.field(0), Arc::new(scalar));
        used.push(known);
    }

    Ok((hints, used))
}

/// The type of the one value in a newtype.
fn plain_value(newtype: &EmbeddedStruct) -> Result<Type, Error> {
    match &newtype.fields[..] {
        [field] if field.name.app.is_none() => match &field.ty {
            FieldTy::Primitive(value) if !matches!(value.ty, Type::List(_) | Type::Model(_)) => Ok(value.ty.clone()),
            _ => Err(not_plain(newtype)),
        },
        _ => Err(not_plain(newtype)),
    }
}

fn not_plain(newtype: &EmbeddedStruct) -> Error {
    let name = newtype.name.upper_camel_case();
    Error::new(format!(
        "the scalar `{name}` can't be a column: make it a struct around one plain value, like `struct {name}(String)`"
    ))
}
