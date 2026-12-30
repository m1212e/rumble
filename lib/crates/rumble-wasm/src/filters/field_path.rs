//! A path to a field, and the filters that compare what it leads to.

use std::rc::Rc;

use js_sys::Array;
use rumble::engine::filter::{self, Op};
use toasty_core::stmt::{Expr, Path, Value};
use wasm_bindgen::prelude::*;

use super::Filter;
use crate::columns::Column;
use crate::errors::err;
use crate::filter_path::{self, Target};
use crate::setup::Schema;

/// A path to a field, e.g. `posts.author.firstName`.
#[wasm_bindgen]
pub struct FieldPath {
    path: Path,

    /// Where the path ends.
    pub(super) target: Target,

    /// The table it ends in.
    pub(super) table: String,

    /// The column it leads to, unless that is a relation.
    column: Option<Rc<Column>>,
}

impl FieldPath {
    /// Resolves `["author", "name"]` on `posts`; `None` when the last name is
    /// no field.
    pub(crate) fn resolve(schema: Schema<'_>, table: &str, names: &[&str]) -> Result<Option<FieldPath>, JsValue> {
        let Schema { meta, columns } = schema;
        let table = meta.by_name(table).map_err(|_| err(format!("rumble: unknown table \"{table}\"")))?;

        // relations drizzle does not know about
        if names.last().is_some_and(|name| name.starts_with("__")) {
            return Ok(None);
        }

        Ok(filter_path::resolve(meta, table.id, names).ok().map(|(path, target)| {
            let table = meta.model(target.model).name.clone();
            let column = names.last().and_then(|name| columns.get(target.model, name)).cloned();
            FieldPath { path, target, table, column }
        }))
    }

    /// The table the path ends in.
    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    /// The path as an expression.
    pub(crate) fn path(&self) -> Expr {
        self.path.clone().into_stmt()
    }

    pub(crate) fn is_column(&self) -> bool {
        self.target.column.is_some()
    }

    /// Some related row matches.
    pub(crate) fn some(&self, f: &Filter) -> Filter {
        Filter { expr: self.target.reaches(f.expr.clone()), ..*f }
    }

    fn value(&self, v: &JsValue) -> Result<Value, JsValue> {
        if v.is_undefined() {
            return Err(err("rumble: a filter compares with `undefined`: leave out the condition, or use `null`"));
        }

        self.column.as_ref().ok_or_else(|| err("a relation cannot be compared with a value"))?.value(v)
    }

    fn values(&self, v: &Array) -> Result<Vec<Value>, JsValue> {
        v.iter().map(|v| self.value(&v)).collect()
    }

    /// The condition `on` puts on the column, reached over related rows only.
    fn column(&self, on: impl FnOnce(Path) -> Expr) -> Filter {
        if self.target.filtered() { self.target.reaches(on(self.target.leaf.clone())) } else { on(self.path.clone()) }
            .into()
    }

    fn cmp(&self, op: Op, value: JsValue) -> Result<Filter, JsValue> {
        let value = self.value(&value)?;
        Ok(self.column(|path| filter::compare(path, op, value)))
    }
}

#[wasm_bindgen]
impl FieldPath {
    pub fn eq(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Eq, value)
    }

    pub fn ne(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Ne, value)
    }

    pub fn gt(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Gt, value)
    }

    pub fn gte(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Ge, value)
    }

    pub fn lt(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Lt, value)
    }

    pub fn lte(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(Op::Le, value)
    }

    #[wasm_bindgen(js_name = in)]
    pub fn in_list(&self, values: Array) -> Result<Filter, JsValue> {
        let values = self.values(&values)?;
        Ok(self.column(|path| filter::in_list(path, values)))
    }

    #[wasm_bindgen(js_name = notIn)]
    pub fn not_in(&self, values: Array) -> Result<Filter, JsValue> {
        let values = self.values(&values)?;
        Ok(self.column(|path| filter::not_in_list(path, values)))
    }

    #[wasm_bindgen(js_name = isNull)]
    pub fn is_null(&self) -> Filter {
        // no related row reads as null, as in a left join
        self.is_not_null().not()
    }

    #[wasm_bindgen(js_name = isNotNull)]
    pub fn is_not_null(&self) -> Filter {
        self.target.is_not_null().into()
    }

    pub fn like(&self, pattern: String) -> Filter {
        self.column(|path| filter::like(path, pattern))
    }

    pub fn ilike(&self, pattern: String) -> Filter {
        self.column(|path| filter::ilike(path, pattern))
    }
}
