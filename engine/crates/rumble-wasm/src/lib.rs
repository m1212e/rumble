//! The rumble engine for JavaScript hosts.
//!
//! Filters mirror Toasty's builder call for call: `path("posts",
//! ["ownerId"]).eq(1)` builds the same expression as
//! `Post::fields().owner_id().eq(1)` in Rust. Filters stay in Rust; JS holds
//! handles to them, so there is no wire format.

mod driver;
mod runtime;
mod tracing_js;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function, Promise, Reflect};
use rumble::filter::{self, Op, Target};
use rumble::{
    BoxFuture, Builder, Catalog, CountConfig, CustomField, Grant, ObjectConfig, Outcome, Output,
    QueryConfig, ResolveParams, Rule,
};
use futures_util::StreamExt;
use send_wrapper::SendWrapper;
use toasty_core::stmt::{Expr, Path};
use wasm_bindgen::prelude::*;

fn err(e: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

fn js_to_json(v: &JsValue) -> Result<serde_json::Value, JsValue> {
    if v.is_undefined() {
        return Ok(serde_json::Value::Null);
    }
    let s = js_sys::JSON::stringify(v)?
        .as_string()
        .unwrap_or_else(|| "null".into());
    serde_json::from_str(&s).map_err(err)
}

fn json_to_js(v: &serde_json::Value) -> Result<JsValue, JsValue> {
    js_sys::JSON::parse(&v.to_string())
}

/// A filter expression held in Rust.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Filter {
    expr: Expr,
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
    path: Path,
    target: Target,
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
    outcome: Outcome,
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

type Ctx = SendWrapper<JsValue>;

fn ctx_js(ctx: &rumble::Ctx) -> JsValue {
    ctx.downcast_ref::<Ctx>()
        .map(|c| (**c).clone())
        .unwrap_or(JsValue::UNDEFINED)
}

/// Calls a JS function and awaits its result if it is a promise.
async fn call_js(f: &Function, args: &Array) -> Result<JsValue, JsValue> {
    let result = f.apply(&JsValue::UNDEFINED, args)?;
    if result.is_instance_of::<Promise>() {
        runtime::await_js(result.unchecked_into()).await
    } else {
        Ok(result)
    }
}

fn boxed<T: 'static>(f: impl std::future::Future<Output = T> + 'static) -> BoxFuture<T> {
    Box::pin(SendWrapper::new(f))
}

#[wasm_bindgen]
pub struct EngineBuilder {
    inner: Rc<RefCell<Option<Builder>>>,
}

fn with<T>(b: &EngineBuilder, f: impl FnOnce(&mut Builder) -> Result<T, rumble::Error>) -> Result<T, JsValue> {
    let mut guard = b.inner.borrow_mut();
    let builder = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
    f(builder).map_err(err)
}

/// A custom field: `{ name, type, model?, list?, nullable?, args: [[name, type]], description?, resolve }`.
fn custom_field(b: &mut Builder, def: &JsValue) -> Result<CustomField, JsValue> {
    let get = |k: &str| Reflect::get(def, &JsValue::from_str(k));
    let name = get("name")?.as_string().ok_or_else(|| err("a field needs a name"))?;
    let output = match get("model")?.as_string() {
        Some(model) => Output::Model {
            model: b.model(&model).map_err(err)?,
            list: get("list")?.is_truthy(),
            nullable: get("nullable")?.is_truthy(),
        },
        None => Output::Type(get("type")?.as_string().ok_or_else(|| err("a field needs a type"))?),
    };
    let mut args = Vec::new();
    let js_args = get("args")?;
    if js_args.is_object() {
        for pair in Array::from(&js_args).iter() {
            let pair = Array::from(&pair);
            args.push((
                pair.get(0).as_string().unwrap_or_default(),
                pair.get(1).as_string().unwrap_or_default(),
            ));
        }
    }
    let resolve: Function = get("resolve")?.dyn_into().unwrap_or_else(|_| Function::new_no_args("return null"));
    let resolve = SendWrapper::new(resolve);
    let resolver: rumble::Resolver = Arc::new(move |params: ResolveParams| {
        let resolve = resolve.clone();
        boxed(async move {
            let parent = match &params.parent {
                Some(p) => json_to_js(p).map_err(js_error)?,
                None => JsValue::NULL,
            };
            let args = json_to_js(&params.args).map_err(js_error)?;
            let session = JsValue::from(Session { inner: params.session.clone() });
            let ctx = ctx_js(&params.session.ctx());
            let result = call_js(&resolve, &Array::of4(&parent, &args, &ctx, &session))
                .await
                .map_err(js_error)?;
            js_to_json(&result).map_err(js_error)
        })
    });
    Ok(CustomField {
        name,
        output,
        args,
        description: get("description")?.as_string(),
        resolve: resolver,
        mcp: mcp_tool(get("mcp")?)?,
    })
}

/// `mcp: true` or `mcp: { confirm }` of a field.
fn mcp_tool(value: JsValue) -> Result<Option<rumble::McpTool>, JsValue> {
    if value.is_undefined() || value.is_null() || value == JsValue::FALSE {
        return Ok(None);
    }
    if value == JsValue::TRUE {
        return Ok(Some(rumble::McpTool::default()));
    }
    let confirm = Reflect::get(&value, &JsValue::from_str("confirm"))?.as_bool().unwrap_or(false);
    Ok(Some(rumble::McpTool { confirm }))
}

/// A JS async iterator as a stream. Dropping the stream aborts the
/// subscription's signal (so a pending `await` in a generator can give up)
/// and calls the iterator's `return()`.
struct JsIterator(JsValue, Option<JsValue>);

impl Drop for JsIterator {
    fn drop(&mut self) {
        if let Some(controller) = &self.1 {
            if let Ok(abort) = Reflect::get(controller, &JsValue::from_str("abort")).and_then(|f| f.dyn_into::<Function>()) {
                let _ = abort.call0(controller);
            }
        }
        if let Ok(f) = Reflect::get(&self.0, &JsValue::from_str("return")).and_then(|f| f.dyn_into::<Function>()) {
            if let Ok(p) = f.call0(&self.0).and_then(|v| v.dyn_into::<Promise>()) {
                // a generator stuck in an await rejects or never settles: fine
                runtime::ignore(p);
            }
        }
    }
}

/// A new `AbortController`, where the runtime has one.
fn abort_controller() -> Option<JsValue> {
    let ctor: Function = Reflect::get(&js_sys::global(), &JsValue::from_str("AbortController")).ok()?.dyn_into().ok()?;
    Reflect::construct(&ctor, &Array::new()).ok()
}

fn js_stream(iterable: JsValue, controller: Option<JsValue>) -> futures_util::stream::BoxStream<'static, Result<serde_json::Value, rumble::Error>> {
    let start = || -> Result<JsIterator, JsValue> {
        let symbol = js_sys::Symbol::async_iterator();
        let method: Function = Reflect::get(&iterable, &symbol)?.dyn_into()?;
        Ok(JsIterator(method.call0(&iterable)?, controller))
    };
    let iterator = match start() {
        Ok(it) => it,
        Err(e) => {
            let e = js_error(e);
            return futures_util::stream::once(async move { Err(e) }).boxed();
        }
    };
    let events = futures_util::stream::unfold(Some(iterator), |iterator| async move {
        let iterator = iterator?;
        let next = async {
            let next: Function = Reflect::get(&iterator.0, &JsValue::from_str("next"))?.dyn_into()?;
            let result = next.call0(&iterator.0)?;
            let result = match result.dyn_into::<Promise>() {
                Ok(p) => runtime::await_js_idle(p).await?,
                Err(v) => v,
            };
            if Reflect::get(&result, &JsValue::from_str("done"))?.is_truthy() {
                return Ok(None);
            }
            js_to_json(&Reflect::get(&result, &JsValue::from_str("value"))?).map(Some)
        };
        match next.await {
            Ok(Some(value)) => Some((Ok(value), Some(iterator))),
            Ok(None) => None,
            Err(e) => Some((Err(js_error(e)), None)),
        }
    });
    SendWrapper::new(events).boxed()
}

/// A subscription field: `subscribe(args, ctx, session, signal)` returns an
/// async iterable of events; `signal` aborts when the subscription stops.
fn subscription_def(b: &mut Builder, def: &JsValue) -> Result<rumble::SubscriptionDef, JsValue> {
    let field = custom_field(b, def)?;
    let subscribe: Function = Reflect::get(def, &JsValue::from_str("subscribe"))?.dyn_into()?;
    let subscribe = SendWrapper::new(subscribe);
    let subscriber: rumble::Subscriber = Arc::new(move |params: ResolveParams| {
        let controller = abort_controller();
        let signal = controller
            .as_ref()
            .and_then(|c| Reflect::get(c, &JsValue::from_str("signal")).ok())
            .unwrap_or(JsValue::UNDEFINED);
        let started = (|| {
            let args = json_to_js(&params.args)?;
            let session = JsValue::from(Session { inner: params.session.clone() });
            let ctx = ctx_js(&params.session.ctx());
            subscribe.apply(&JsValue::UNDEFINED, &Array::of4(&args, &ctx, &session, &signal))
        })();
        match started {
            Ok(iterable) => js_stream(iterable, controller),
            Err(e) => {
                let e = js_error(e);
                futures_util::stream::once(async move { Err(e) }).boxed()
            }
        }
    });
    Ok(rumble::SubscriptionDef {
        name: field.name,
        output: field.output,
        args: field.args,
        description: field.description,
        subscribe: subscriber,
    })
}

/// A synchronous JS function `(value) => value` as a codec; throwing rejects.
fn codec(f: JsValue) -> Option<rumble::types::Codec> {
    let f: Function = f.dyn_into().ok()?;
    let f = SendWrapper::new(f);
    Some(Arc::new(move |value: serde_json::Value| {
        let arg = json_to_js(&value).map_err(js_error)?;
        let out = f.call1(&JsValue::NULL, &arg).map_err(js_error)?;
        if out.is_undefined() {
            return Ok(serde_json::Value::Null);
        }
        js_to_json(&out).map_err(js_error)
    }))
}

fn pairs(fields: Array) -> Vec<(String, String)> {
    fields
        .iter()
        .filter_map(|f| {
            let f: Array = f.dyn_into().ok()?;
            Some((f.get(0).as_string()?, f.get(1).as_string()?))
        })
        .collect()
}

/// A rumble error as a JS error: client-facing ones are `RumbleError`s, so
/// they stay unmasked when a resolver lets them through.
fn rumble_err(e: rumble::Error) -> JsValue {
    let error = js_sys::Error::new(e.message());
    if !e.is_internal() {
        error.set_name("RumbleError");
    }
    if let Some(code) = e.code() {
        let _ = Reflect::set(&error, &JsValue::from_str("code"), &JsValue::from_str(code));
    }
    error.into()
}

fn js_error(e: JsValue) -> rumble::Error {
    let msg = Reflect::get(&e, &JsValue::from_str("message"))
        .ok()
        .and_then(|m| m.as_string())
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"));
    // a RumbleError is meant for the client, anything else is masked in production
    let safe = Reflect::get(&e, &JsValue::from_str("name")).ok().and_then(|n| n.as_string()).as_deref()
        == Some("RumbleError");
    if !safe {
        return rumble::Error::internal(msg);
    }
    // `new RumbleError(message, { code: "NOT_FOUND" })` picks the HTTP status over REST
    let code = Reflect::get(&e, &JsValue::from_str("code")).ok().and_then(|c| c.as_string());
    match code.as_deref().and_then(rumble::Error::known_code) {
        Some(code) => rumble::Error::new(msg).with_code(code),
        None => rumble::Error::new(msg),
    }
}

#[wasm_bindgen]
impl EngineBuilder {
    /// Connects to the models of `catalog` (JSON) through a JS driver.
    pub fn create(catalog: String, driver: JsValue) -> Promise {
        console_error_panic_hook::set_once();
        runtime::spawn(async move {
            let catalog = Catalog::from_json(&catalog).map_err(err)?;
            // writes run in transactions when the driver can hold a
            // connection for one (`begin`); a single shared connection can't
            let atomic = js_sys::Reflect::get(&driver, &"begin".into()).is_ok_and(|b| b.is_function());
            let driver = driver::JsDriver::new(driver);
            let mut builder = Builder::from_catalog(&catalog, driver).await.map_err(err)?;
            builder.atomic_writes = atomic;
            builder.clock = Some(Arc::new(js_sys::Date::now));
            Ok(EngineBuilder { inner: Rc::new(RefCell::new(Some(builder))) }.into())
        })
    }

    pub fn path(&self, model: &str, segments: Vec<String>) -> Result<FieldPath, JsValue> {
        with(self, |b| {
            let id = b.model(model)?;
            let segments: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
            let (path, target) = filter::path(b.meta(), id, &segments)?;
            Ok(FieldPath { path, target })
        })
    }

    /// Registers a bare `allow`; returns the rule id to refine it.
    pub fn allow(&self, model: &str, actions: Vec<String>) -> Result<usize, JsValue> {
        with(self, |b| {
            let id = b.model(model)?;
            let rule = b.abilities.allow(id, actions);
            Ok(rule.index())
        })
    }

    #[wasm_bindgen(js_name = ruleStatic)]
    pub fn rule_static(
        &self,
        rule: usize,
        filter: Option<Filter>,
        columns: Option<Vec<String>>,
        limit: Option<f64>,
    ) -> Result<(), JsValue> {
        with(self, |b| {
            b.abilities.set(
                rumble::RuleId::from_index(rule),
                Rule::Static(Grant {
                    filter: filter.map(|f| f.expr),
                    columns,
                    limit: limit.map(|l| l as i64),
                }),
            );
            Ok(())
        })
    }

    /// `f(ctx)` answers with a `GrantAnswer` (or a promise of one).
    #[wasm_bindgen(js_name = ruleDynamic)]
    pub fn rule_dynamic(&self, rule: usize, f: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(f);
        with(self, |b| {
            b.abilities.set(
                rumble::RuleId::from_index(rule),
                Rule::Dynamic(Arc::new(move |ctx: rumble::Ctx| {
                    let f = f.clone();
                    boxed(async move {
                        let answer = call_js(&f, &Array::of1(&ctx_js(&ctx))).await.map_err(js_error)?;
                        let answer = GrantAnswer::try_from_js_value(answer)
                            .map_err(|_| rumble::Error::new("an ability rule must answer with a GrantAnswer"))?;
                        Ok(answer.outcome)
                    })
                })),
            );
            Ok(())
        })
    }

    /// `f(ctx, entities)` answers with the indices of the entities to keep.
    #[wasm_bindgen(js_name = appFilter)]
    pub fn app_filter(&self, model: &str, actions: Vec<String>, f: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(f);
        with(self, |b| {
            let id = b.model(model)?;
            b.abilities.app_filter(
                id,
                actions,
                Arc::new(move |ctx: rumble::Ctx, entities: Vec<serde_json::Value>| {
                    let f = f.clone();
                    boxed(async move {
                        let entities = json_to_js(&serde_json::Value::Array(entities)).map_err(js_error)?;
                        let keep = call_js(&f, &Array::of2(&ctx_js(&ctx), &entities)).await.map_err(js_error)?;
                        let keep: Vec<usize> = Array::from(&keep)
                            .iter()
                            .filter_map(|v| v.as_f64().map(|n| n as usize))
                            .collect();
                        Ok(keep)
                    })
                }),
            );
            Ok(())
        })
    }

    /// A scalar; `parse` and `serialize` check and normalize values (throw to reject).
    pub fn scalar(&self, name: String, description: Option<String>, parse: JsValue, serialize: JsValue) -> Result<(), JsValue> {
        with(self, |b| {
            let scalar = rumble::types::ScalarType {
                name: name.clone(),
                description,
                parse: codec(parse),
                serialize: codec(serialize),
            };
            b.schema.types.scalars.insert(name, scalar);
            Ok(())
        })
    }

    /// An input object type: `fields` as `[name, type]` pairs, `validate(value)` returns the value to use.
    #[wasm_bindgen(js_name = inputType)]
    pub fn input_type(&self, name: String, description: Option<String>, fields: Array, validate: JsValue) -> Result<(), JsValue> {
        let fields = pairs(fields);
        with(self, |b| {
            let input = rumble::types::InputType { name: name.clone(), description, fields, validate: codec(validate) };
            b.schema.types.inputs.insert(name, input);
            Ok(())
        })
    }

    /// An object type read from the JSON resolvers return: `fields` as `[name, type]` pairs.
    #[wasm_bindgen(js_name = objectType)]
    pub fn object_type(&self, name: String, description: Option<String>, fields: Array) -> Result<(), JsValue> {
        let fields = pairs(fields);
        with(self, |b| {
            let object = rumble::types::ObjectType { name: name.clone(), description, fields };
            b.schema.types.objects.insert(name, object);
            Ok(())
        })
    }

    /// An enum type; resolvers and arguments see its values as strings.
    #[wasm_bindgen(js_name = enumType)]
    pub fn enum_type(&self, name: String, description: Option<String>, values: Vec<String>) -> Result<(), JsValue> {
        with(self, |b| {
            let e = rumble::types::EnumType { name: name.clone(), description, values };
            b.schema.types.enums.insert(name, e);
            Ok(())
        })
    }

    /// Reports the engine's spans: `start(parent, name, attributes) => id`,
    /// `set(id, attributes)`, `end(id, error)`, `traceId(id)`.
    pub fn telemetry(
        &self,
        start: Function,
        set: Function,
        end: Function,
        include_document: bool,
        include_variables: bool,
        trace_id: Option<Function>,
    ) -> Result<(), JsValue> {
        let hooks = tracing_js::Hooks {
            start: SendWrapper::new(start),
            set: SendWrapper::new(set),
            end: SendWrapper::new(end),
            trace_id: trace_id.map(SendWrapper::new),
        };
        with(self, |b| {
            tracing_js::register(&b.instance, hooks);
            b.telemetry.include_document = include_document;
            b.telemetry.include_variables = include_variables;
            Ok(())
        })
    }

    /// Sees every change this instance makes (a table name), to share it
    /// with other instances through a broker.
    #[wasm_bindgen(js_name = onChange)]
    pub fn on_change(&self, f: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(f);
        with(self, |b| {
            b.on_change = Some(Arc::new(move |table: &str| {
                let _ = f.call1(&JsValue::NULL, &JsValue::from_str(table));
            }));
            Ok(())
        })
    }

    /// The engine-wide options that are data (see `rumble::Options`).
    pub fn configure(&self, options: tsify::Ts<rumble::Options>) -> Result<(), JsValue> {
        let options = options.to_rust().map_err(err)?;
        with(self, |b| {
            b.configure(options);
            Ok(())
        })
    }

    /// `sleep(ms)` resolves after `ms`: the timer for subscription lifetimes
    /// and live query windows. Also lets live queries share runs.
    pub fn timers(&self, sleep: Function) -> Result<(), JsValue> {
        let sleep = Arc::new(SendWrapper::new(sleep));
        with(self, |b| {
            b.sleep = Some(Arc::new(move |d: std::time::Duration| {
                let sleep = sleep.clone();
                Box::pin(SendWrapper::new(async move {
                    if let Ok(p) = sleep.call1(&JsValue::NULL, &JsValue::from_f64(d.as_millis() as f64)) {
                        if let Ok(p) = p.dyn_into::<Promise>() {
                            let _ = runtime::await_js_idle(p).await;
                        }
                    }
                }))
            }));
            // shared live queries run as background tasks of the runtime
            b.spawn = Some(Arc::new(|f| runtime::spawn_detached(f)));
            Ok(())
        })
    }

    /// `read(name)` resolves to a UI file (gzipped bytes) or `undefined`:
    /// GraphiQL and the API reference, served with the API docs.
    #[wasm_bindgen(js_name = uiAssets)]
    pub fn ui_assets(&self, read: Function) -> Result<(), JsValue> {
        let read = Arc::new(SendWrapper::new(read));
        with(self, |b| {
            b.ui_assets = Some(Arc::new(move |name: String| {
                let read = read.clone();
                Box::pin(SendWrapper::new(async move {
                    let p = read.call1(&JsValue::NULL, &JsValue::from_str(&name)).ok()?;
                    let value = match p.dyn_into::<Promise>() {
                        Ok(p) => runtime::await_js(p).await.ok()?,
                        Err(v) => v,
                    };
                    value.dyn_into::<js_sys::Uint8Array>().ok().map(|a| a.to_vec())
                }))
            }));
            Ok(())
        })
    }

    /// `report(message)` sees every internal error.
    #[wasm_bindgen(js_name = onError)]
    pub fn on_error(&self, report: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(report);
        with(self, |b| {
            b.schema.errors.report = Some(Arc::new(move |e: &rumble::Error| {
                let info = js_sys::Object::new();
                // reports run inside the operation's span
                if let Some(id) = tracing_js::current_trace_id() {
                    let _ = Reflect::set(&info, &JsValue::from_str("traceId"), &JsValue::from_str(&id));
                }
                let _ = f.call2(&JsValue::NULL, &JsValue::from_str(e.message()), &info);
            }));
            Ok(())
        })
    }

    /// `hook(call, ctx)` sees every MCP tool call.
    #[wasm_bindgen(js_name = onMcpCall)]
    pub fn on_mcp_call(&self, hook: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(hook);
        with(self, |b| {
            b.on_mcp_call = Some(Arc::new(move |call: rumble::McpCall, ctx: &rumble::Ctx| {
                let info = js_sys::Object::new();
                let set = |k: &str, v: &JsValue| {
                    let _ = Reflect::set(&info, &JsValue::from_str(k), v);
                };
                set("tool", &JsValue::from_str(&call.tool));
                set("arguments", &json_to_js(&call.arguments).unwrap_or(JsValue::NULL));
                set("outcome", &JsValue::from_str(call.outcome));
                if let Some(e) = &call.error {
                    set("error", &JsValue::from_str(e));
                }
                let _ = f.call2(&JsValue::NULL, &info, &ctx_js(ctx));
            }));
            Ok(())
        })
    }

    /// Hides `columns` of a model, or the whole model without them, from AI callers.
    #[wasm_bindgen(js_name = hideFromAI)]
    pub fn hide_from_ai(&self, model: &str, columns: Option<Vec<String>>) -> Result<(), JsValue> {
        with(self, |b| {
            let id = b.model(model)?;
            b.abilities.hide_from_ai(id, columns);
            Ok(())
        })
    }

    /// `isAI(ctx)` tells AI callers apart; requests over MCP always are.
    #[wasm_bindgen(js_name = isAI)]
    pub fn is_ai(&self, f: Function) -> Result<(), JsValue> {
        let f = SendWrapper::new(f);
        let f: rumble::AiDetect = Arc::new(move |ctx: &rumble::Ctx| {
            f.call1(&JsValue::NULL, &ctx_js(ctx)).map(|v| v.is_truthy()).unwrap_or(false)
        });
        with(self, |b| {
            b.ai_detect = Some(f);
            Ok(())
        })
    }

    /// Delivers subscriptions to webhooks under the REST base path (call
    /// after `configure`). `send(url, body)` POSTs JSON and rejects on failure;
    /// `sleep(ms)` and `newId()` back the lifetime and ids. `termination`:
    /// `undefined`/`false` none, `true` the reason, a string, or a function
    /// of the reason.
    pub fn webhooks(
        &self,
        send: Function,
        sleep: Function,
        new_id: Function,
        max_lifetime_ms: Option<f64>,
        termination: JsValue,
    ) -> Result<(), JsValue> {
        let send = Arc::new(SendWrapper::new(send));
        let sleep = Arc::new(SendWrapper::new(sleep));
        let new_id = SendWrapper::new(new_id);
        let termination = if termination.is_function() {
            let f = SendWrapper::new(termination.unchecked_into::<Function>());
            Some(rumble::Termination::Custom(Arc::new(move |reason: &str| {
                f.call1(&JsValue::NULL, &JsValue::from_str(reason))
                    .ok()
                    .and_then(|v| js_to_json(&v).ok())
                    .unwrap_or(serde_json::Value::Null)
            })))
        } else if let Some(text) = termination.as_string() {
            Some(rumble::Termination::Text(text))
        } else if termination.as_bool() == Some(true) {
            Some(rumble::Termination::Reason)
        } else {
            None
        };
        let config = rumble::WebhookConfig {
            send: Arc::new(move |url: String, body: serde_json::Value| {
                let send = send.clone();
                Box::pin(SendWrapper::new(async move {
                    let body = json_to_js(&body).map_err(|e| rumble::Error::new(format!("{e:?}")))?;
                    call_js(&send, &Array::of2(&JsValue::from_str(&url), &body))
                        .await
                        .map(|_| ())
                        .map_err(|e| rumble::Error::new(format!("{e:?}")))
                }))
            }),
            spawn: Arc::new(|task| runtime::spawn_detached(task)),
            sleep: Arc::new(move |d: std::time::Duration| {
                let sleep = sleep.clone();
                Box::pin(SendWrapper::new(async move {
                    if let Ok(p) = sleep.call1(&JsValue::NULL, &JsValue::from_f64(d.as_millis() as f64)) {
                        if let Ok(p) = p.dyn_into::<Promise>() {
                            let _ = runtime::await_js_idle(p).await;
                        }
                    }
                }))
            }),
            new_id: Arc::new(move || new_id.call0(&JsValue::NULL).ok().and_then(|v| v.as_string()).unwrap_or_default()),
            max_lifetime: max_lifetime_ms.map(|ms| std::time::Duration::from_millis(ms as u64)),
            termination,
        };
        let mut guard = self.inner.borrow_mut();
        let b = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
        let rest = b.http.rest.as_mut().ok_or_else(|| err("webhooks need the REST API"))?;
        rest.webhooks = Some(config);
        Ok(())
    }

    /// Exposes a model as an object type with extra fields.
    /// `search`: `undefined` searches every text column, `null` none, a list those columns.
    pub fn object(&self, model: &str, type_name: String, fields: Array, search: JsValue) -> Result<(), JsValue> {
        let mut guard = self.inner.borrow_mut();
        let b = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
        let id = b.model(model).map_err(err)?;
        let fields = fields
            .iter()
            .map(|f| custom_field(b, &f))
            .collect::<Result<Vec<_>, _>>()?;
        b.schema.objects.retain(|o| o.model != id);
        let search = if search.is_undefined() {
            rumble::SearchColumns::Text
        } else if search.is_null() {
            rumble::SearchColumns::Off
        } else {
            let columns: Array = search.dyn_into().map_err(|_| err("search: expected a list of columns"))?;
            rumble::SearchColumns::Only(columns.iter().filter_map(|c| c.as_string()).collect())
        };
        b.schema.objects.push(ObjectConfig { search, fields, ..ObjectConfig::new(id, type_name) });
        Ok(())
    }

    pub fn query(
        &self,
        model: &str,
        list_name: Option<String>,
        single_name: Option<String>,
        list_action: Option<String>,
        read_action: Option<String>,
    ) -> Result<(), JsValue> {
        with(self, |b| {
            let id = b.model(model)?;
            b.schema.queries.retain(|q| q.model != id);
            b.schema.queries.push(QueryConfig {
                model: id,
                list_name,
                single_name,
                list_action,
                read_action,
            });
            Ok(())
        })
    }

    pub fn count(
        &self,
        model: &str,
        name: Option<String>,
        is_allowed: Option<Function>,
        list_action: Option<String>,
    ) -> Result<(), JsValue> {
        let guard: Option<rumble::graphql::Guard> = is_allowed.map(|f| {
            let f = SendWrapper::new(f);
            let g: rumble::graphql::Guard = Arc::new(move |ctx: rumble::Ctx| {
                let f = f.clone();
                boxed(async move {
                    let r = call_js(&f, &Array::of1(&ctx_js(&ctx))).await.map_err(js_error)?;
                    Ok(r.is_truthy())
                })
            });
            g
        });
        with(self, |b| {
            let id = b.model(model)?;
            let name = name.clone();
            b.schema.counts.retain(|c| !(c.model == id && c.name == name));
            b.schema.counts.push(CountConfig { model: id, name, is_allowed: guard, list_action });
            Ok(())
        })
    }

    #[wasm_bindgen(js_name = queryField)]
    pub fn query_field(&self, def: JsValue) -> Result<(), JsValue> {
        let mut guard = self.inner.borrow_mut();
        let b = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
        let f = custom_field(b, &def)?;
        b.schema.query_fields.retain(|q| q.name != f.name);
        b.schema.query_fields.push(f);
        Ok(())
    }

    /// A subscription field: `def.subscribe(args, ctx, session)` returns
    /// an async iterable of events, each read like a field's result.
    #[wasm_bindgen(js_name = subscriptionField)]
    pub fn subscription_field(&self, def: JsValue) -> Result<(), JsValue> {
        let mut guard = self.inner.borrow_mut();
        let b = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
        let f = subscription_def(b, &def)?;
        b.schema.subscription_fields.retain(|q| q.name != f.name);
        b.schema.subscription_fields.push(f);
        Ok(())
    }

    #[wasm_bindgen(js_name = mutationField)]
    pub fn mutation_field(&self, def: JsValue) -> Result<(), JsValue> {
        let mut guard = self.inner.borrow_mut();
        let b = guard.as_mut().ok_or_else(|| err("the engine is already built"))?;
        let f = custom_field(b, &def)?;
        b.schema.mutation_fields.retain(|q| q.name != f.name);
        b.schema.mutation_fields.push(f);
        Ok(())
    }

    pub fn build(&self) -> Result<Engine, JsValue> {
        let builder = self
            .inner
            .borrow_mut()
            .take()
            .ok_or_else(|| err("the engine is already built"))?;
        let rumble = builder.finish().map_err(err)?;
        Ok(Engine { inner: rumble })
    }
}

#[wasm_bindgen]
pub struct Engine {
    inner: rumble::Rumble,
}

impl Drop for Engine {
    fn drop(&mut self) {
        tracing_js::unregister(self.inner.instance());
    }
}

#[wasm_bindgen]
impl Engine {
    pub fn path(&self, model: &str, segments: Vec<String>) -> Result<FieldPath, JsValue> {
        let meta = self.inner.meta();
        let id = meta.by_name(model).map_err(err)?.id;
        let segments: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
        let (path, target) = filter::path(meta, id, &segments).map_err(err)?;
        Ok(FieldPath { path, target })
    }

    pub fn sdl(&self) -> String {
        self.inner.sdl()
    }

    /// Whether a URL addresses the MCP endpoint.
    /// Whether a browser at `origin` may open a WebSocket (see the Rust docs).
    #[wasm_bindgen(js_name = websocketOriginAllowed)]
    pub fn websocket_origin_allowed(&self, origin: Option<String>, host: Option<String>) -> bool {
        self.inner.websocket_origin_allowed(origin.as_deref(), host.as_deref())
    }

    /// The largest request body accepted, in bytes.
    #[wasm_bindgen(js_name = maxBodyBytes)]
    pub fn max_body_bytes(&self) -> Option<f64> {
        self.inner.limits().max_body_bytes.map(|n| n as f64)
    }

    #[wasm_bindgen(js_name = isMcpUrl)]
    pub fn is_mcp_url(&self, url: &str) -> bool {
        self.inner.http_config().mcp.as_ref().is_some_and(|m| rumble::mcp::is_mcp_path(m, url))
    }

    /// Starts a request for the caller described by `ctx`.
    pub fn session(&self, ctx: JsValue) -> Session {
        let ctx: rumble::Ctx = Arc::new(SendWrapper::new(ctx));
        Session { inner: self.inner.session(ctx) }
    }

    /// Answers a GraphQL over HTTP request; resolves to `{ status, headers, body }`.
    /// `context(request)` builds the request context, it may return a promise.
    pub fn handle(
        &self,
        method: String,
        url: String,
        headers: Vec<String>,
        body: String,
        context: Function,
    ) -> Promise {
        let engine = self.inner.clone();
        runtime::spawn(async move {
            let request = rumble::HttpRequest {
                method,
                url,
                headers: headers.chunks(2).map(|p| (p[0].clone(), p.get(1).cloned().unwrap_or_default())).collect(),
                body: body.into_bytes(),
            };
            let context = Arc::new(SendWrapper::new(context));
            let response = engine
                .handle(request, move |_| {
                    let context = context.clone();
                    SendWrapper::new(async move {
                        let value = context.call0(&JsValue::NULL).map_err(js_error)?;
                        let value = match value.dyn_into::<Promise>() {
                            Ok(p) => runtime::await_js(p).await.map_err(js_error)?,
                            Err(v) => v,
                        };
                        Ok(Arc::new(SendWrapper::new(value)) as rumble::Ctx)
                    })
                })
                .await;
            let out = js_sys::Object::new();
            Reflect::set(&out, &"status".into(), &JsValue::from(response.status))?;
            let headers = Array::new();
            for (k, v) in response.headers {
                headers.push(&Array::of2(&k.into(), &v.into()));
            }
            Reflect::set(&out, &"headers".into(), &headers)?;
            match response.body {
                rumble::Body::Bytes(bytes) => {
                    Reflect::set(&out, &"body".into(), &js_sys::Uint8Array::from(&bytes[..]).into())?;
                }
                rumble::Body::Stream(events) => {
                    let events = events.map(|chunk| String::from_utf8_lossy(&chunk).into_owned()).boxed();
                    Reflect::set(&out, &"events".into(), &Listener::new(events).into())?;
                }
            }
            Ok(out.into())
        })
    }

    /// An OpenAPI 3 description of the REST routes, as JSON.
    pub fn openapi(&self) -> String {
        self.inner.openapi().to_string()
    }

    /// Announces that rows of `table` changed outside the engine, so live
    /// queries reading it run again. Forwarded like the engine's own writes.
    pub fn changed(&self, table: &str) {
        self.inner.changed(table);
        runtime::pump();
    }

    /// Announces a change of these rows of `table` (`kind`: insert, update
    /// or delete; `keys`: primary keys, arrays for composite ones).
    #[wasm_bindgen(js_name = changedRows)]
    pub fn changed_rows(&self, table: &str, kind: &str, keys: JsValue) -> Result<(), JsValue> {
        let kind = match kind {
            "insert" => rumble::pubsub::ChangeKind::Insert,
            "update" => rumble::pubsub::ChangeKind::Update,
            "delete" => rumble::pubsub::ChangeKind::Delete,
            other => return Err(err(format!("unknown change `{other}`"))),
        };
        let keys = match js_to_json(&keys)? {
            serde_json::Value::Array(keys) => keys,
            single => vec![single],
        };
        self.inner.changed_rows(table, kind, keys);
        runtime::pump();
        Ok(())
    }

    /// Subscriptions running now, e.g. to watch for leaks.
    #[wasm_bindgen(js_name = activeSubscriptions)]
    pub fn active_subscriptions(&self) -> usize {
        self.inner.active_subscriptions()
    }

    /// Groups of equal live queries sharing their runs now.
    #[wasm_bindgen(js_name = sharedSubscriptionGroups)]
    pub fn shared_subscription_groups(&self) -> usize {
        self.inner.shared_subscription_groups()
    }

    /// Delivers a change another instance announced.
    pub fn notify(&self, table: &str) {
        self.inner.notify(table);
        runtime::pump();
    }

    /// Executes a request that may be a subscription; `start` the returned
    /// listener to receive each JSON response.
    pub fn subscribe(
        &self,
        session: &Session,
        query: String,
        variables: Option<String>,
        operation_name: Option<String>,
    ) -> Result<Listener, JsValue> {
        let request = request(query, variables, operation_name)?;
        let responses = self
            .inner
            .execute_stream(session.inner.clone(), request)
            .map(|r| serde_json::to_string(&r).unwrap_or_default())
            .boxed();
        Ok(Listener::new(responses))
    }

    /// Serves one WebSocket connection (protocol `graphql-transport-ws`).
    /// `context(payload)` builds the request context from the client's
    /// `connection_init` payload and may throw to refuse it; `send(text)` and
    /// `close(code, reason)` act on the socket.
    pub fn websocket(&self, context: Function, send: Function, close: Function) -> WsConnection {
        let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
        let context = Arc::new(SendWrapper::new(context));
        let out = self.inner.websocket(rx, move |payload| {
            let context = context.clone();
            SendWrapper::new(async move {
                let payload = js_sys::JSON::parse(&payload.to_string()).unwrap_or(JsValue::NULL);
                let value = context.call1(&JsValue::NULL, &payload).map_err(js_error)?;
                let value = match value.dyn_into::<Promise>() {
                    Ok(p) => runtime::await_js(p).await.map_err(js_error)?,
                    Err(v) => v,
                };
                Ok(Arc::new(SendWrapper::new(value)) as rumble::Ctx)
            })
        });
        let (abort, registration) = futures_util::future::AbortHandle::new_pair();
        let mut out = futures_util::stream::Abortable::new(out, registration);
        runtime::spawn_detached(async move {
            while let Some(message) = out.next().await {
                match message {
                    rumble::WsOutput::Text(text) => {
                        let _ = send.call1(&JsValue::NULL, &JsValue::from_str(&text));
                    }
                    rumble::WsOutput::Close(code, reason) => {
                        let _ = close.call2(&JsValue::NULL, &JsValue::from(code), &JsValue::from_str(&reason));
                    }
                }
            }
        });
        WsConnection { tx, abort }
    }

    /// Executes a GraphQL request; resolves to the JSON response.
    pub fn execute(&self, session: &Session, query: String, variables: Option<String>, operation_name: Option<String>) -> Promise {
        let engine = self.inner.clone();
        let session = session.inner.clone();
        runtime::spawn(async move {
            let request = request(query, variables, operation_name)?;
            let response = engine.execute(session, request).await;
            Ok(JsValue::from_str(&serde_json::to_string(&response).map_err(err)?))
        })
    }
}

/// A request, handed to custom resolvers to read and write through the
/// caller's abilities.
#[wasm_bindgen]
pub struct Session {
    inner: Arc<rumble::Session>,
}

fn model_id(s: &rumble::Session, model: &str) -> Result<toasty_core::schema::app::ModelId, JsValue> {
    Ok(s.meta().by_name(model).map_err(err)?.id)
}

#[wasm_bindgen]
impl Session {
    /// The filter of the caller's ability on `model` for `action`.
    pub fn filter(&self, model: String, action: String) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let ability = s.ability(id, &action).await.map_err(rumble_err)?;
            Ok(Filter { expr: ability.filter.clone() }.into())
        })
    }

    /// The caller's `action` ability on `model` as SQL for the host's own
    /// queries: `{ sql, params }`, the row's columns written
    /// `__rumble_table__."column"` (the host puts its table there).
    #[wasm_bindgen(js_name = abilitySql)]
    pub fn ability_sql(&self, model: String, action: String) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let (sql, params) = s.ability_sql(id, &action, TABLE_MARKER).await.map_err(rumble_err)?;
            let sql = driver::cast_params(&sql, &params);
            let out = js_sys::Object::new();
            Reflect::set(&out, &"sql".into(), &sql.into())?;
            let values: Array = params.iter().map(|p| driver::param(&p.value)).collect();
            Reflect::set(&out, &"params".into(), &values)?;
            Ok(out.into())
        })
    }

    /// Joins the transaction open on `driver` (a driver over one
    /// connection): the session's statements run there.
    pub fn join(&self, driver: JsValue) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let tx = s.join(driver::JsDriver::new(driver)).await.map_err(rumble_err)?;
            Ok(Transaction { inner: Some(tx) }.into())
        })
    }

    /// Reads rows the caller may `action`, as a JSON string.
    pub fn find(&self, model: String, filter: Option<Filter>, limit: Option<f64>, offset: Option<f64>, action: String) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let rows = s
                .find(
                    id,
                    rumble::loader::ListArgs {
                        filter: filter.map(|f| f.expr),
                        limit: limit.map(|l| l as i64),
                        offset: offset.map(|o| o as i64),
                        ..Default::default()
                    },
                    &action,
                )
                .await
                .map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    pub fn count(&self, model: String, filter: Option<Filter>) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let n = s.count(id, filter.map(|f| f.expr), None).await.map_err(rumble_err)?;
            Ok(JsValue::from_f64(n as f64))
        })
    }

    /// Updates the rows matching `filter` the caller may `action`; resolves
    /// to the updated rows as a JSON string.
    pub fn update(&self, model: String, filter: &Filter, set: String, action: String) -> Promise {
        let s = self.inner.clone();
        let filter = filter.expr.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let set: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&set).map_err(err)?;
            let rows = s.update(id, filter, &set, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    /// Inserts rows (a JSON array of objects); resolves to them as the caller may read them.
    pub fn insert(&self, model: String, rows: String, action: String) -> Promise {
        let s = self.inner.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let rows: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(&rows).map_err(err)?;
            let rows = s.insert(id, &rows, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }

    /// Deletes the matching rows the caller may `action`; resolves to them as they were.
    pub fn delete(&self, model: String, filter: &Filter, action: String) -> Promise {
        let s = self.inner.clone();
        let filter = filter.expr.clone();
        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let rows = s.delete(id, filter, &action).await.map_err(rumble_err)?;
            Ok(JsValue::from_str(&serde_json::Value::Array(rows).to_string()))
        })
    }
}

/// Where [`Session::ability_sql`] leaves the table for the host.
const TABLE_MARKER: &str = "__rumble_table__";

/// A transaction the host opened, joined by the engine.
#[wasm_bindgen]
pub struct Transaction {
    inner: Option<rumble::Transaction>,
}

#[wasm_bindgen]
impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> Result<Session, JsValue> {
        let tx = self.inner.as_ref().ok_or_else(|| err("the transaction is over"))?;
        Ok(Session { inner: tx.session().clone() })
    }

    /// The host committed: announce the writes to live queries.
    pub fn committed(&mut self) -> Promise {
        let tx = self.inner.take();
        runtime::spawn(async move {
            if let Some(tx) = tx {
                tx.commit().await.map_err(rumble_err)?;
            }
            Ok(JsValue::UNDEFINED)
        })
    }
}

use wasm_bindgen::convert::TryFromJsValue;

fn request(query: String, variables: Option<String>, operation_name: Option<String>) -> Result<async_graphql::Request, JsValue> {
    let mut request = async_graphql::Request::new(query);
    if let Some(v) = variables {
        let v: serde_json::Value = serde_json::from_str(&v).map_err(err)?;
        request = request.variables(async_graphql::Variables::from_json(v));
    }
    if let Some(op) = operation_name {
        request = request.operation_name(op);
    }
    Ok(request)
}

/// A stream of results (live query responses or server-sent events), pushed
/// to JS once started.
#[wasm_bindgen]
pub struct Listener {
    stream: RefCell<Option<futures_util::stream::BoxStream<'static, String>>>,
    abort: RefCell<Option<futures_util::future::AbortHandle>>,
}

impl Listener {
    fn new(stream: futures_util::stream::BoxStream<'static, String>) -> Self {
        Self { stream: RefCell::new(Some(stream)), abort: RefCell::new(None) }
    }
}

#[wasm_bindgen]
impl Listener {
    /// Calls `next(item)` for each item and `done()` once the stream ends
    /// (not after `close`).
    pub fn start(&self, next: Function, done: Function) -> Result<(), JsValue> {
        let stream = self.stream.borrow_mut().take().ok_or_else(|| err("the listener already started"))?;
        let (abort, registration) = futures_util::future::AbortHandle::new_pair();
        *self.abort.borrow_mut() = Some(abort);
        let mut stream = futures_util::stream::Abortable::new(stream, registration);
        runtime::spawn_detached(async move {
            while let Some(item) = stream.next().await {
                let _ = next.call1(&JsValue::NULL, &JsValue::from_str(&item));
            }
            if !stream.is_aborted() {
                let _ = done.call0(&JsValue::NULL);
            }
        });
        Ok(())
    }

    /// Stops the stream.
    pub fn close(&self) {
        self.stream.borrow_mut().take();
        if let Some(abort) = self.abort.borrow_mut().take() {
            abort.abort();
            runtime::pump();
        }
    }
}

impl Drop for Listener {
    /// A listener JS let go of (garbage collected) stops its stream.
    fn drop(&mut self) {
        if let Some(abort) = self.abort.get_mut().take() {
            abort.abort();
            runtime::pump();
        }
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}

/// One WebSocket connection.
#[wasm_bindgen]
pub struct WsConnection {
    tx: futures_channel::mpsc::UnboundedSender<String>,
    abort: futures_util::future::AbortHandle,
}

#[wasm_bindgen]
impl WsConnection {
    /// A text message from the client.
    pub fn receive(&self, message: String) {
        let _ = self.tx.unbounded_send(message);
        runtime::pump();
    }

    /// The socket closed.
    pub fn close(&self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}

fn scalar_err(e: rumble::Error) -> JsValue {
    err(e.message())
}

/// Packs change announcements into as few broker messages as fit:
/// `<instance>:<change>\n<change>…`, same model changes merged.
#[wasm_bindgen(js_name = packChanges)]
pub fn pack_changes(instance: &str, changes: Vec<String>) -> Vec<String> {
    rumble::pubsub::pack(instance, changes)
}

/// Validates an email address and lowercases it, as the `EmailAddress` scalar does.
#[wasm_bindgen(js_name = scalarEmailAddress)]
pub fn normalize_email_address(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_email_address(&js_to_json(&value)?).map_err(scalar_err)
}

/// Validates a phone number and returns its E.164 form, as the `PhoneNumber` scalar does.
#[wasm_bindgen(js_name = scalarPhoneNumber)]
pub fn normalize_phone_number(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_phone_number(&js_to_json(&value)?).map_err(scalar_err)
}

/// Normalizes and validates a person's name, as the `PersonName` scalar does.
#[wasm_bindgen(js_name = scalarPersonName)]
pub fn normalize_person_name(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_person_name(&js_to_json(&value)?).map_err(scalar_err)
}

/// Normalizes and validates an address, as the `AddressInput` type does.
#[wasm_bindgen(js_name = scalarAddressInput)]
pub fn parse_address_input(value: JsValue) -> Result<JsValue, JsValue> {
    let address = rumble::scalars::parse_address_input(&js_to_json(&value)?).map_err(scalar_err)?;
    json_to_js(&serde_json::to_value(address).map_err(err)?)
}
