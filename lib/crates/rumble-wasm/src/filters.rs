//! Filters: expressions held in Rust, JS holds handles.

mod field_path;
mod fields;

use std::cell::RefCell;

use js_sys::Function;
use rumble_core::filter;
use toasty_core::stmt::Expr;
use wasm_bindgen::prelude::*;

use crate::errors::{err, setup_error};
use crate::js;

pub use field_path::FieldPath;
pub use fields::RelatedRows;
pub(crate) use fields::{FieldCache, fields};

/// A filter expression held in Rust.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Filter {
    pub(crate) expr: Expr,
}

#[wasm_bindgen]
impl Filter {
    pub fn and(&self, other: &Filter) -> Filter {
        Filter { expr: filter::and(vec![self.expr.clone(), other.expr.clone()]) }
    }

    pub fn or(&self, other: &Filter) -> Filter {
        Filter { expr: filter::or(vec![self.expr.clone(), other.expr.clone()]) }
    }

    pub fn not(&self) -> Filter {
        Filter { expr: filter::not(self.expr.clone()) }
    }

    /// Leaves a copy for [`Filter::read`].
    #[wasm_bindgen(js_name = __handOver, skip_typescript)]
    pub fn hand_over(&self) {
        HANDED_OVER.set(Some(self.clone()));
    }

    pub fn always() -> Filter {
        Filter { expr: filter::always() }
    }

    pub fn never() -> Filter {
        Filter { expr: filter::never() }
    }
}

thread_local! {
    static HANDED_OVER: RefCell<Option<Filter>> = const { RefCell::new(None) };
}

impl Filter {
    /// Copies the filter `value` holds, which JS keeps; `None` for other values.
    /// Conditions of abilities are read on every request, so the copy takes no
    /// JS object of its own.
    pub(crate) fn read(value: &JsValue) -> Result<Option<Filter>, JsValue> {
        if !value.is_object() {
            return Ok(None);
        }

        let Ok(hand_over) = js::get(value, "__handOver")?.dyn_into::<Function>() else {
            return Ok(None);
        };

        // fails for a freed filter
        hand_over.call0(value)?;
        HANDED_OVER.take().map(Some).ok_or_else(|| err("rumble: expected a filter of this rumble instance"))
    }
}

#[wasm_bindgen]
extern "C" {
    /// A filter of a list. Taking a `Filter` would leave JS without it.
    #[wasm_bindgen(typescript_type = "Filter | undefined")]
    pub type ListedFilter;
}

fn exprs(filters: &[ListedFilter]) -> Result<Vec<Expr>, JsValue> {
    let given = filters.iter().filter(|f| !f.is_falsy());
    given.map(|f| Ok(Filter::read(f)?.ok_or_else(|| wrong_filter(f))?.expr)).collect()
}

fn wrong_filter(got: &JsValue) -> JsValue {
    setup_error(format!("`and` and `or` take filters, got {}", js::json_text(got)))
}

/// Matches when all filters match. `undefined` entries are skipped.
///
/// @example
/// ```ts
/// where: (p) => and(p.published.eq(true), p.authorId.eq(userId)),
/// ```
#[wasm_bindgen(variadic)]
pub fn and(filters: Vec<ListedFilter>) -> Result<Filter, JsValue> {
    Ok(Filter { expr: filter::and(exprs(&filters)?) })
}

/// Matches when any filter matches. `undefined` entries are skipped.
///
/// @example
/// ```ts
/// where: (p) => or(p.published.eq(true), p.authorId.eq(userId)),
/// ```
#[wasm_bindgen(variadic)]
pub fn or(filters: Vec<ListedFilter>) -> Result<Filter, JsValue> {
    Ok(Filter { expr: filter::or(exprs(&filters)?) })
}

/// Matches when the filter doesn't.
///
/// @example
/// ```ts
/// where: (p) => not(p.published.eq(true)),
/// ```
#[wasm_bindgen]
pub fn not(filter: &Filter) -> Filter {
    filter.not()
}
