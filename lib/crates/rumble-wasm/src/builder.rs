//! EngineBuilder: models, abilities, types and fields from JS.

use super::*;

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
            args.push((pair.get(0).as_string().unwrap_or_default(), pair.get(1).as_string().unwrap_or_default()));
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
            let result = call_js(&resolve, &Array::of4(&parent, &args, &ctx, &session)).await.map_err(js_error)?;
            js_to_json(&result).map_err(js_error)
        })
    });
    Ok(CustomField {
        name,
        output,
        args,
        arg_descriptions: vec![],
        description: get("description")?.as_string(),
        resolve: resolver,
        mcp: mcp_tool(get("mcp")?)?,
    })
}

/// `mcp: "allow"` or `mcp: "confirm"` of a mutation field.
fn mcp_tool(value: JsValue) -> Result<Option<rumble::McpTool>, JsValue> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    match value.as_string().as_deref() {
        Some("allow") => Ok(Some(rumble::McpTool { confirm: false })),
        Some("confirm") => Ok(Some(rumble::McpTool { confirm: true })),
        _ => Err(JsValue::from_str("rumble: `mcp` of a field is \"allow\" or \"confirm\"")),
    }
}

/// A JS async iterator as a stream. Dropping the stream aborts the
/// subscription's signal (so a pending `await` in a generator can give up)
/// and calls the iterator's `return()`.
struct JsIterator(JsValue, Option<JsValue>);

impl Drop for JsIterator {
    fn drop(&mut self) {
        if let Some(controller) = &self.1
            && let Ok(abort) =
                Reflect::get(controller, &JsValue::from_str("abort")).and_then(|f| f.dyn_into::<Function>())
        {
            let _ = abort.call0(controller);
        }
        if let Ok(f) = Reflect::get(&self.0, &JsValue::from_str("return")).and_then(|f| f.dyn_into::<Function>())
            && let Ok(p) = f.call0(&self.0).and_then(|v| v.dyn_into::<Promise>())
        {
            // a generator stuck in an await rejects or never settles: fine
            runtime::ignore(p);
        }
    }
}

/// A new `AbortController`, where the runtime has one.
fn abort_controller() -> Option<JsValue> {
    let ctor: Function =
        Reflect::get(&js_sys::global(), &JsValue::from_str("AbortController")).ok()?.dyn_into().ok()?;
    Reflect::construct(&ctor, &Array::new()).ok()
}

fn js_stream(
    iterable: JsValue,
    controller: Option<JsValue>,
) -> futures_util::stream::BoxStream<'static, Result<serde_json::Value, rumble::Error>> {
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
        arg_descriptions: field.arg_descriptions,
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

    /// Limits a relation to the related rows `filter` matches.
    #[wasm_bindgen(js_name = filterRelation)]
    pub fn filter_relation(&self, model: &str, relation: &str, filter: Filter) -> Result<(), JsValue> {
        with(self, |b| {
            let id = b.model(model)?;
            b.filter_relation(id, relation, filter.expr)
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
                Rule::Static(Grant { filter: filter.map(|f| f.expr), columns, limit: limit.map(|l| l as i64) }),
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
                Arc::new(move |ctx: rumble::Ctx, rows: rumble::FilterRows| {
                    let f = f.clone();
                    boxed(async move {
                        let entities = json_to_js(&serde_json::Value::Array(rows.json())).map_err(js_error)?;
                        let keep = call_js(&f, &Array::of2(&ctx_js(&ctx), &entities)).await.map_err(js_error)?;
                        let keep: Vec<usize> =
                            Array::from(&keep).iter().filter_map(|v| v.as_f64().map(|n| n as usize)).collect();
                        Ok(keep)
                    })
                }),
            );
            Ok(())
        })
    }

    /// A scalar; `parse` and `serialize` check and normalize values (throw to reject).
    pub fn scalar(
        &self,
        name: String,
        description: Option<String>,
        parse: JsValue,
        serialize: JsValue,
    ) -> Result<(), JsValue> {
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
    pub fn input_type(
        &self,
        name: String,
        description: Option<String>,
        fields: Array,
        validate: JsValue,
    ) -> Result<(), JsValue> {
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
    /// and query subscription windows. Also lets query subscriptions share runs.
    pub fn timers(&self, sleep: Function) -> Result<(), JsValue> {
        let sleep = Arc::new(SendWrapper::new(sleep));
        with(self, |b| {
            b.sleep = Some(Arc::new(move |d: std::time::Duration| {
                let sleep = sleep.clone();
                Box::pin(SendWrapper::new(async move {
                    if let Ok(p) = sleep.call1(&JsValue::NULL, &JsValue::from_f64(d.as_millis() as f64))
                        && let Ok(p) = p.dyn_into::<Promise>()
                    {
                        let _ = runtime::await_js_idle(p).await;
                    }
                }))
            }));
            // shared query subscriptions run as background tasks of the runtime
            b.spawn = Some(Arc::new(runtime::spawn_detached));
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
            spawn: Arc::new(runtime::spawn_detached),
            sleep: Arc::new(move |d: std::time::Duration| {
                let sleep = sleep.clone();
                Box::pin(SendWrapper::new(async move {
                    if let Ok(p) = sleep.call1(&JsValue::NULL, &JsValue::from_f64(d.as_millis() as f64))
                        && let Ok(p) = p.dyn_into::<Promise>()
                    {
                        let _ = runtime::await_js_idle(p).await;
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
        let fields = fields.iter().map(|f| custom_field(b, &f)).collect::<Result<Vec<_>, _>>()?;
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
            b.schema.queries.push(QueryConfig { model: id, list_name, single_name, list_action, read_action });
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
        let builder = self.inner.borrow_mut().take().ok_or_else(|| err("the engine is already built"))?;
        let rumble = builder.finish().map_err(err)?;
        Ok(Engine { inner: rumble })
    }
}
