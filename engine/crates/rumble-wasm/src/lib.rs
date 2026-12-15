//! wasm bindings for the rumble engine spike.
//!
//! The filter API mirrors Toasty's own builder call for call: `path("post",
//! ["authorId"]).eq(1)` builds the same `stmt::Expr` as
//! `Post::fields().author_id().eq(1)` does in Rust. Filters stay in Rust and
//! JS only holds handles to them, so there is no wire format.

mod driver;
mod runtime;

use std::sync::{Arc, Mutex};

use js_sys::Array;
use rumble_engine::{Abilities, Catalog, Condition, FindMany, IncludeSpec, filter};
use toasty_core::schema::app::{FieldTy, ModelId};
use toasty_core::stmt::{self, Expr, Path, Value};
use wasm_bindgen::prelude::*;

fn err(e: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

#[wasm_bindgen]
pub struct Engine {
    inner: Arc<rumble_engine::Engine>,
    abilities: Arc<Mutex<Abilities>>,
}

/// A filter expression held in Rust.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Filter {
    expr: Expr,
}

/// A path to a field, e.g. `post.author.name`.
#[wasm_bindgen]
pub struct FieldPath {
    path: Path,
    /// Model the path ends on (the relation target for relation fields).
    target: ModelId,
    /// Scalar type of the field, used to convert JS values.
    ty: Option<stmt::Type>,
}

fn to_value(v: &JsValue, ty: Option<&stmt::Type>) -> Result<Value, JsValue> {
    if v.is_null() || v.is_undefined() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        Some(stmt::Type::I64) => match v.as_f64() {
            Some(n) => Value::I64(n as i64),
            None => Value::I64(
                v.as_string()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| err("expected an integer"))?,
            ),
        },
        Some(stmt::Type::I32) => {
            Value::I32(v.as_f64().ok_or_else(|| err("expected a number"))? as i32)
        }
        Some(stmt::Type::F64) => Value::F64(v.as_f64().ok_or_else(|| err("expected a number"))?),
        Some(stmt::Type::Bool) => {
            Value::Bool(v.as_bool().ok_or_else(|| err("expected a boolean"))?)
        }
        Some(stmt::Type::String) => {
            Value::String(v.as_string().ok_or_else(|| err("expected a string"))?)
        }
        _ => return Err(err("cannot compare this field with a value")),
    })
}

#[wasm_bindgen]
impl FieldPath {
    fn cmp(&self, op: filter::Op, value: JsValue) -> Result<Filter, JsValue> {
        let value = to_value(&value, self.ty.as_ref())?;
        Ok(Filter {
            expr: filter::compare(self.path.clone(), op, value),
        })
    }

    pub fn eq(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Eq, value)
    }
    pub fn ne(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Ne, value)
    }
    pub fn gt(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Gt, value)
    }
    pub fn ge(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Ge, value)
    }
    pub fn lt(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Lt, value)
    }
    pub fn le(&self, value: JsValue) -> Result<Filter, JsValue> {
        self.cmp(filter::Op::Le, value)
    }

    #[wasm_bindgen(js_name = inList)]
    pub fn in_list(&self, values: Array) -> Result<Filter, JsValue> {
        let values = values
            .iter()
            .map(|v| to_value(&v, self.ty.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Filter {
            expr: filter::in_list(self.path.clone(), values),
        })
    }

    #[wasm_bindgen(js_name = isNull)]
    pub fn is_null(&self) -> Filter {
        Filter {
            expr: filter::is_null(self.path.clone()),
        }
    }

    pub fn ilike(&self, pattern: String) -> Filter {
        Filter {
            expr: filter::ilike(self.path.clone(), pattern),
        }
    }

    /// At least one related row of a has-many relation matches.
    pub fn any(&self, f: &Filter) -> Filter {
        Filter {
            expr: filter::any(self.path.clone(), self.target, f.expr.clone()),
        }
    }
}

#[wasm_bindgen]
impl Filter {
    pub fn and(&self, other: &Filter) -> Filter {
        Filter {
            expr: filter::and(vec![self.expr.clone(), other.expr.clone()]),
        }
    }
    pub fn or(&self, other: &Filter) -> Filter {
        Filter {
            expr: filter::or(vec![self.expr.clone(), other.expr.clone()]),
        }
    }
    pub fn not(&self) -> Filter {
        Filter {
            expr: filter::not(self.expr.clone()),
        }
    }
}

#[wasm_bindgen]
impl Engine {
    /// Connects through a JS driver: `{ query(sql, params, returning) }`.
    pub fn create(catalog: String, driver: JsValue) -> js_sys::Promise {
        let driver = driver::JsDriver::new(driver);
        runtime::spawn(async move {
            let catalog = Catalog::from_json(&catalog).map_err(err)?;
            let inner = rumble_engine::Engine::from_catalog(&catalog, driver)
                .await
                .map_err(err)?;
            Ok(Engine {
                inner: Arc::new(inner),
                abilities: Default::default(),
            }
            .into())
        })
    }

    pub fn path(&self, model: &str, segments: Vec<String>) -> Result<FieldPath, JsValue> {
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        let (path, target) = self.inner.path(model, &segments).map_err(err)?;
        // the scalar type of the last segment, if it is a scalar
        let mut model_id = self.inner.names().model(model).map_err(err)?;
        let mut ty = None;
        for segment in &segments {
            let index = self.inner.names().field(model_id, segment).map_err(err)?;
            match &self.inner.schema().model(model_id).fields()[index].ty {
                FieldTy::Primitive(p) => ty = Some(p.ty.clone()),
                FieldTy::BelongsTo(bt) => model_id = bt.target,
                FieldTy::Has(has) => model_id = has.target,
                _ => {}
            }
        }
        Ok(FieldPath { path, target, ty })
    }

    /// Registers a rule. Without a filter the action is allowed on every row.
    pub fn allow(&self, model: &str, action: &str, when: Option<Filter>) -> Result<(), JsValue> {
        let id = self.inner.names().model(model).map_err(err)?;
        let condition = match when {
            Some(f) => Condition::When(f.expr),
            None => Condition::Always,
        };
        self.abilities.lock().unwrap().allow(id, action, condition);
        Ok(())
    }

    /// The filter the abilities grant for one request. `dynamic` are the
    /// filters the host's condition functions returned for this request.
    #[wasm_bindgen(js_name = abilityFilter)]
    pub fn ability_filter(
        &self,
        model: &str,
        action: &str,
        dynamic: Vec<Filter>,
    ) -> Result<Filter, JsValue> {
        let id = self.inner.names().model(model).map_err(err)?;
        let dynamic: Vec<Condition> = dynamic
            .into_iter()
            .map(|f| Condition::When(f.expr))
            .collect();
        let expr = self.abilities.lock().unwrap().filter(id, action, &dynamic);
        Ok(Filter { expr })
    }

    /// Reads rows as a JSON string. `include` is `[{ field, filter? }]`.
    #[wasm_bindgen(js_name = findMany)]
    pub fn find_many(
        &self,
        model: String,
        filter: Option<Filter>,
        include_fields: Vec<String>,
        include_filters: Vec<Filter>,
        include_filtered: Vec<u8>,
        limit: Option<f64>,
    ) -> js_sys::Promise {
        let inner = self.inner.clone();
        let mut filters = include_filters.into_iter();
        let include = include_fields
            .into_iter()
            .zip(include_filtered)
            .map(|(field, has_filter)| IncludeSpec {
                field,
                filter: if has_filter != 0 {
                    filters.next().map(|f| f.expr)
                } else {
                    None
                },
            })
            .collect();
        let query = FindMany {
            filter: filter.map(|f| f.expr),
            include,
            limit: limit.map(|n| n as i64),
        };
        runtime::spawn(async move {
            let rows = inner.find_many(&model, query).await.map_err(err)?;
            Ok(JsValue::from_str(&rows.to_string()))
        })
    }
}
