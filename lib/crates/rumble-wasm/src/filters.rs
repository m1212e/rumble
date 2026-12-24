//! Filters and field paths: expressions held in Rust, JS holds handles.

use std::collections::HashMap;
use std::rc::Weak;

use super::*;
use crate::setup::Tables;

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

        let Ok(hand_over) = Reflect::get(value, &JsValue::from_str("__handOver"))?.dyn_into::<Function>() else {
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
    config::refused(format!("`and` and `or` take filters, got {}", config::json_text(got)))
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
    path: Path,
    target: Target,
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

impl FieldPath {
    /// The table the path ends in.
    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    pub(crate) fn is_column(&self) -> bool {
        self.target.column.is_some()
    }

    /// Some related row matches.
    pub(crate) fn some(&self, f: &Filter) -> Filter {
        Filter { expr: self.target.reaches(f.expr.clone()) }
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
        Filter { expr: self.target.is_not_null() }
    }

    pub fn like(&self, pattern: String) -> Filter {
        self.column(|path| filter::like(path, pattern))
    }

    pub fn ilike(&self, pattern: String) -> Filter {
        self.column(|path| filter::ilike(path, pattern))
    }
}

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
            let Some(path) = FieldPath::resolve(&*self.tables.meta()?, &root, &path)? else {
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

        // the prototype is only asked for names the object does not have yet
        let look_up = Closure::<dyn Fn(JsValue, JsValue, JsValue) -> Result<JsValue, JsValue>>::new(look_up);
        let handler = js_sys::Object::new();
        let _ = Reflect::set(&handler, &"get".into(), &look_up.into_js_value());
        let prototype = js_sys::Proxy::new(&js_sys::Object::new(), &handler);
        js_sys::Object::create(prototype.unchecked_ref::<js_sys::Object>()).into()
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
        if filter.is_undefined() {
            return Ok(Filter::always());
        }

        let table = self.path.table();
        let wrong = |what: &str, got: &JsValue| {
            config::refused(format!("`{method}` on \"{table}\" needs {what}, got {}", config::json_text(got)))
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
