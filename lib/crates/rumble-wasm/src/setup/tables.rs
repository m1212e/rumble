//! The tables with their columns, for the setup and the built engine.

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use js_sys::Function;
use rumble_core::Builder;
use rumble_core::meta::Meta;
use wasm_bindgen::prelude::*;

use super::results::Results;
use super::scalars::Scalars;
use crate::columns::Columns;
use crate::errors::err;
use crate::filters::{self, Filter};
use crate::where_object;

/// What the setup shares with the sessions of the built engine.
pub(crate) struct Shared {
    pub(crate) tables: Tables,
    pub(super) fields: Rc<filters::FieldCache>,
    pub(super) scalars: Scalars,

    /// Known once the engine is built.
    pub(super) results: OnceCell<Results>,

    /// The tables of `filter()`s whose `by` was not called yet.
    pub(crate) unfinished_filters: RefCell<Vec<Rc<String>>>,
}

impl Shared {
    /// Reads a `where`: a filter, one of Drizzle's filter objects, or a function
    /// of the fields returning either; nothing when it has no condition.
    pub(crate) fn read_filter(&self, table: &str, value: JsValue) -> Result<Option<Filter>, JsValue> {
        let value = self.called(table, value)?;
        where_object::read(self.tables.schema(&*self.tables.meta()?), table, &value)
    }

    /// Like [`Self::read_filter`], for a write: a part without a condition is
    /// an error, as it would change more rows than meant.
    pub(crate) fn read_written(&self, table: &str, value: JsValue) -> Result<Option<Filter>, JsValue> {
        let value = self.called(table, value)?;
        if value.is_null_or_undefined() {
            return Ok(None);
        }

        where_object::read_strictly(self.tables.schema(&*self.tables.meta()?), table, &value).map(Some)
    }

    /// What a `where` that is a function returns for the fields of the table.
    fn called(&self, table: &str, value: JsValue) -> Result<JsValue, JsValue> {
        match value.dyn_into::<Function>() {
            Ok(function) => function.call1(&JsValue::UNDEFINED, &self.fields_of(table)),
            Err(value) => Ok(value),
        }
    }

    /// The fields of a table to write filters with.
    pub(super) fn fields_of(&self, table: &str) -> JsValue {
        filters::fields(&self.tables, &self.fields, table)
    }
}

/// The tables, known before and after the build.
#[derive(Clone)]
pub(crate) struct Tables {
    pub(super) builder: Rc<RefCell<Option<Builder>>>,

    /// The tables of the built engine; dynamic rules read their answers with
    /// them.
    pub(crate) built: Rc<OnceCell<Arc<Meta>>>,

    pub(crate) columns: Rc<Columns>,
}

impl Tables {
    pub(crate) fn schema<'a>(&'a self, meta: &'a Meta) -> Schema<'a> {
        Schema { meta, columns: &self.columns }
    }

    pub(crate) fn meta(&self) -> Result<Arc<Meta>, JsValue> {
        let builder = self.builder.borrow();
        builder.as_ref().map(Builder::meta).or(self.built.get()).cloned().ok_or_else(|| err("the build failed"))
    }
}

/// The tables with their columns, to read filters with.
#[derive(Clone, Copy)]
pub(crate) struct Schema<'a> {
    pub(crate) meta: &'a Meta,
    pub(crate) columns: &'a Columns,
}
