//! Filters, field paths and grant answers: expressions held in Rust, JS
//! holds handles.

use super::*;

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

    /// A copy for calls that take ownership (JS loses an object passed by value).
    #[wasm_bindgen(js_name = clone)]
    pub fn clone_filter(&self) -> Filter {
        self.clone()
    }

    pub fn always() -> Filter {
        Filter { expr: filter::always() }
    }

    pub fn never() -> Filter {
        Filter { expr: filter::never() }
    }
}

#[wasm_bindgen]
extern "C" {
    /// A filter of a list. Taking a `Filter` would leave JS without it.
    #[wasm_bindgen(typescript_type = "Filter | undefined")]
    pub type ListedFilter;

    #[wasm_bindgen(method, catch, js_name = clone)]
    fn read(this: &ListedFilter) -> Result<Filter, JsValue>;
}

fn exprs(filters: &[ListedFilter]) -> Result<Vec<Expr>, JsValue> {
    filters.iter().filter(|f| !f.is_falsy()).map(|f| Ok(f.read()?.expr)).collect()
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

/// A path to a field, e.g. `posts.author.firstName`.
#[wasm_bindgen]
pub struct FieldPath {
    pub(crate) path: Path,
    pub(crate) target: Target,
    table: String,
}

impl FieldPath {
    /// Resolves `["author", "name"]` on `posts`; `None` when the last name is
    /// no field.
    pub(crate) fn resolve(meta: &Meta, table: &str, names: &[&str]) -> Result<Option<FieldPath>, JsValue> {
        let table = meta.by_name(table).map_err(|_| err(format!("rumble: unknown table \"{table}\"")))?;

        // relations drizzle does not know about
        if names.last().is_some_and(|name| name.starts_with("__")) {
            return Ok(None);
        }

        Ok(filter::path(meta, table.id, names).ok().map(|(path, target)| {
            let table = meta.model(target.model).name.clone();
            FieldPath { path, target, table }
        }))
    }
}

#[wasm_bindgen]
impl FieldPath {
    /// The table the path ends in.
    #[wasm_bindgen(getter)]
    pub fn table(&self) -> String {
        self.table.clone()
    }

    #[wasm_bindgen(getter, js_name = isColumn)]
    pub fn is_column(&self) -> bool {
        self.target.column.is_some()
    }

    /// Leads to several rows, over a has-many relation.
    #[wasm_bindgen(getter, js_name = isMany)]
    pub fn is_many(&self) -> bool {
        self.target.many
    }

    fn value(&self, v: &JsValue) -> Result<toasty_core::stmt::Value, JsValue> {
        let ty = self.target.column.as_ref().ok_or_else(|| err("a relation cannot be compared with a value"))?;
        rumble::value::from_json(ty, &js_to_json(v)?).map_err(err)
    }

    fn values(&self, v: &Array) -> Result<Vec<toasty_core::stmt::Value>, JsValue> {
        v.iter().map(|v| self.value(&v)).collect()
    }

    /// The condition `on` puts on the column, reached over related rows only.
    fn column(&self, on: impl FnOnce(Path) -> Expr) -> Filter {
        let expr = if self.target.filtered() {
            self.target.reaches(on(self.target.leaf.clone()))
        } else {
            on(self.path.clone())
        };

        Filter { expr }
    }

    fn cmp(&self, op: Op, value: JsValue) -> Result<Filter, JsValue> {
        let value = self.value(&value)?;
        Ok(self.column(|path| filter::compare(path, op, value)))
    }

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
        Filter { expr: self.target.is_not_null() }
    }

    pub fn like(&self, pattern: String) -> Filter {
        self.column(|path| filter::like(path, pattern))
    }

    pub fn ilike(&self, pattern: String) -> Filter {
        self.column(|path| filter::ilike(path, pattern))
    }

    /// Some related row matches (has-many relations).
    pub fn some(&self, f: &Filter) -> Filter {
        Filter { expr: self.target.reaches(f.expr.clone()) }
    }

    /// No related row matches (has-many relations).
    pub fn none(&self, f: &Filter) -> Filter {
        self.some(f).not()
    }

    /// Every related row matches (has-many relations).
    pub fn every(&self, f: &Filter) -> Filter {
        self.none(&f.not())
    }
}

/// What a dynamic ability rule granted, built fresh for each answer.
#[wasm_bindgen]
pub struct GrantAnswer {
    pub(crate) outcome: Outcome,
}

#[wasm_bindgen]
impl GrantAnswer {
    pub fn allow() -> GrantAnswer {
        GrantAnswer { outcome: Outcome::Allow }
    }

    pub fn deny() -> GrantAnswer {
        GrantAnswer { outcome: Outcome::Deny }
    }

    pub fn grant(filter: Option<Filter>, columns: Option<Vec<String>>, limit: Option<f64>) -> GrantAnswer {
        GrantAnswer {
            outcome: Outcome::Grant(Grant { filter: filter.map(|f| f.expr), columns, limit: limit.map(|l| l as i64) }),
        }
    }
}
