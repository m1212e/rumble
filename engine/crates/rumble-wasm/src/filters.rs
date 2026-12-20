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

    #[wasm_bindgen(js_name = andAll)]
    pub fn and_all(filters: Vec<Filter>) -> Filter {
        Filter { expr: filter::and(filters.into_iter().map(|f| f.expr).collect()) }
    }

    #[wasm_bindgen(js_name = orAll)]
    pub fn or_all(filters: Vec<Filter>) -> Filter {
        Filter { expr: filter::or(filters.into_iter().map(|f| f.expr).collect()) }
    }
}

/// A path to a field, e.g. `posts.author.firstName`.
#[wasm_bindgen]
pub struct FieldPath {
    pub(crate) path: Path,
    pub(crate) target: Target,
}

#[wasm_bindgen]
impl FieldPath {
    fn value(&self, v: &JsValue) -> Result<toasty_core::stmt::Value, JsValue> {
        let ty = self
            .target
            .column
            .as_ref()
            .ok_or_else(|| err("a relation cannot be compared with a value"))?;
        rumble::value::from_json(ty, &js_to_json(v)?).map_err(err)
    }

    fn values(&self, v: &Array) -> Result<Vec<toasty_core::stmt::Value>, JsValue> {
        v.iter().map(|v| self.value(&v)).collect()
    }

    fn cmp(&self, op: Op, value: JsValue) -> Result<Filter, JsValue> {
        let value = self.value(&value)?;
        Ok(Filter { expr: filter::compare(self.path.clone(), op, value) })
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
        Ok(Filter { expr: filter::in_list(self.path.clone(), self.values(&values)?) })
    }
    #[wasm_bindgen(js_name = notIn)]
    pub fn not_in(&self, values: Array) -> Result<Filter, JsValue> {
        Ok(Filter { expr: filter::not_in_list(self.path.clone(), self.values(&values)?) })
    }
    #[wasm_bindgen(js_name = isNull)]
    pub fn is_null(&self) -> Filter {
        Filter { expr: filter::is_null(self.path.clone()) }
    }
    #[wasm_bindgen(js_name = isNotNull)]
    pub fn is_not_null(&self) -> Filter {
        Filter { expr: filter::is_not_null(self.path.clone()) }
    }
    pub fn like(&self, pattern: String) -> Filter {
        Filter { expr: filter::like(self.path.clone(), pattern) }
    }
    pub fn ilike(&self, pattern: String) -> Filter {
        Filter { expr: filter::ilike(self.path.clone(), pattern) }
    }
    /// Some related row matches (has-many relations).
    pub fn some(&self, f: &Filter) -> Filter {
        Filter { expr: filter::any(self.path.clone(), self.target.model, f.expr.clone()) }
    }
    /// No related row matches (has-many relations).
    pub fn none(&self, f: &Filter) -> Filter {
        Filter { expr: filter::none(self.path.clone(), self.target.model, f.expr.clone()) }
    }
    /// Every related row matches (has-many relations).
    pub fn every(&self, f: &Filter) -> Filter {
        Filter { expr: filter::all(self.path.clone(), self.target.model, f.expr.clone()) }
    }
    #[wasm_bindgen(getter, js_name = isMany)]
    pub fn is_many(&self) -> bool {
        self.target.many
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
            outcome: Outcome::Grant(Grant {
                filter: filter.map(|f| f.expr),
                columns,
                limit: limit.map(|l| l as i64),
            }),
        }
    }
}

