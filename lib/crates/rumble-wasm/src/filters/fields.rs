//! The fields of a table by name: `p` in `where: (p) => p.title.eq("a")`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use js_sys::{Function, Reflect};
use wasm_bindgen::prelude::*;

use super::{FieldPath, Filter};
use crate::errors::{err, setup_error};
use crate::js;
use crate::setup::Tables;

/// The [`fields`] of each table, kept for the next filter.
pub(crate) type FieldCache = RefCell<HashMap<String, JsValue>>;

/// What users write filters with: `p` in `where: (p) => p.title.eq("a")`. A
/// name read from it leads to a column, to a list of related rows, or to the
/// fields of a related row.
///
/// Rules use them on every request: a name is looked up once and then a plain
/// property of the object.
pub(crate) fn fields(tables: &Tables, cache: &Rc<FieldCache>, table: &str) -> JsValue {
    if let Some(fields) = cache.borrow().get(table) {
        return fields.clone();
    }

    let source = FieldSource { tables: tables.clone(), cache: Rc::downgrade(cache) };
    let fields = source.fields(table.into(), vec![], table.into());
    cache.borrow_mut().insert(table.into(), fields.clone());
    fields
}

/// Where fields look up their names. JS objects hold it, and the cache holds
/// them, so it must not keep the cache alive.
#[derive(Clone)]
struct FieldSource {
    tables: Tables,
    cache: Weak<FieldCache>,
}

impl FieldSource {
    /// The fields of `table`, reached from `root` over the relations `names`.
    fn fields(self, root: Rc<str>, names: Vec<String>, table: String) -> JsValue {
        let look_up = move |_target: JsValue, name: JsValue, fields: JsValue| -> Result<JsValue, JsValue> {
            // symbols are no field names
            let Some(name) = name.as_string() else {
                return Ok(JsValue::UNDEFINED);
            };

            let path: Vec<&str> = names.iter().map(String::as_str).chain([name.as_str()]).collect();
            let Some(path) = FieldPath::resolve(self.tables.schema(&*self.tables.meta()?), &root, &path)? else {
                return Err(err(format!("rumble: \"{table}\" has no field \"{name}\"")));
            };

            let key = JsValue::from_str(&name);
            let field = if path.is_column() {
                path.into()
            } else if path.target.many {
                RelatedRows { source: self.clone(), path }.into()
            } else {
                let names = names.iter().cloned().chain([name]).collect();
                self.clone().fields(root.clone(), names, path.table)
            };

            Reflect::set(&fields, &key, &field)?;
            Ok(field)
        };

        js::object_with_fallback(look_up)
    }
}

/// A has-many relation in a filter. `filter` is a function of the related
/// row's fields; without one, every row matches it.
#[wasm_bindgen]
pub struct RelatedRows {
    source: FieldSource,
    path: FieldPath,
}

#[wasm_bindgen]
impl RelatedRows {
    /// Some related row matches.
    pub fn some(&self, filter: &JsValue) -> Result<Filter, JsValue> {
        Ok(self.path.some(&self.matching("some", filter)?))
    }

    /// No related row matches.
    pub fn none(&self, filter: &JsValue) -> Result<Filter, JsValue> {
        Ok(self.path.some(&self.matching("none", filter)?).not())
    }

    /// Every related row matches.
    pub fn every(&self, filter: &JsValue) -> Result<Filter, JsValue> {
        Ok(self.path.some(&self.matching("every", filter)?.not()).not())
    }

    fn matching(&self, method: &str, filter: &JsValue) -> Result<Filter, JsValue> {
        // every row matches no filter, so `every` would say nothing
        if filter.is_undefined() && method != "every" {
            return Ok(Filter::always());
        }

        let table = self.path.table();
        let wrong = |what: &str, got: &JsValue| {
            setup_error(format!("`{method}` on \"{table}\" needs {what}, got {}", js::json_text(got)))
        };

        let Some(function) = filter.dyn_ref::<Function>() else {
            return Err(wrong("a function of the fields", filter));
        };

        let FieldSource { tables, cache } = &self.source;
        let fields = fields(tables, &cache.upgrade().unwrap_or_default(), table);
        let answer = function.call1(&JsValue::UNDEFINED, &fields)?;
        Filter::read(&answer)?.ok_or_else(|| wrong("a function that returns a filter", &answer))
    }
}
