//! What resolvers may return.

use crate::engine::Output;
use crate::engine::types::Types;
use toasty::schema::Model;
use toasty::stmt::IntoExpr;

use crate::api::rows::key_json;
use crate::{Error, Json, OutputType};

/// What a resolver may return: an [`OutputType`], or rows of a model (`Post`,
/// `Option<Post>`, `Vec<Post>`), which the engine reads again through the
/// caller's abilities. `K` tells the kinds apart; it is inferred.
pub trait IntoOutput<K> {
    #[doc(hidden)]
    fn output(types: &mut Types) -> Output;

    #[doc(hidden)]
    fn into_json(self) -> Result<Json, Error>;
}

#[doc(hidden)]
pub struct AsType;

#[doc(hidden)]
pub struct AsRow;

#[doc(hidden)]
pub struct AsOptionalRow;

#[doc(hidden)]
pub struct AsRows;

impl<T: OutputType> IntoOutput<AsType> for T {
    fn output(types: &mut Types) -> Output {
        T::register(types);
        Output::Type(T::type_ref())
    }

    fn into_json(self) -> Result<Json, Error> {
        OutputType::into_json(self)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsRow> for M {
    fn output(_: &mut Types) -> Output {
        Output::Model { model: M::id(), list: false, nullable: false }
    }

    fn into_json(self) -> Result<Json, Error> {
        key_json(&self)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsOptionalRow> for Option<M> {
    fn output(_: &mut Types) -> Output {
        Output::Model { model: M::id(), list: false, nullable: true }
    }

    fn into_json(self) -> Result<Json, Error> {
        self.as_ref().map_or(Ok(Json::Null), key_json)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsRows> for Vec<M> {
    fn output(_: &mut Types) -> Output {
        Output::Model { model: M::id(), list: true, nullable: false }
    }

    fn into_json(self) -> Result<Json, Error> {
        self.iter().map(key_json).collect::<Result<_, _>>().map(Json::Array)
    }
}
