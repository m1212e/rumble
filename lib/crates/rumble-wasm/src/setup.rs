//! Setup: models, abilities, types and fields from JS.

use super::*;

/// Everything the app configures before the first request: tables, abilities,
/// types and fields. `build` turns it into the [`Engine`].
#[wasm_bindgen]
#[derive(Clone)]
pub struct Setup {
    pub(crate) tables: Tables,
    fields: Rc<filters::FieldCache>,
    pubsub: Option<Arc<pubsub::JsPubSub>>,
}

/// The tables, known before and after the build.
#[derive(Clone)]
pub(crate) struct Tables {
    builder: Rc<RefCell<Option<Builder>>>,

    /// The tables of the built engine; dynamic rules read their answers with
    /// them.
    pub(crate) built: Rc<OnceCell<Arc<Meta>>>,
}

impl Tables {
    pub(crate) fn meta(&self) -> Result<Arc<Meta>, JsValue> {
        let builder = self.builder.borrow();
        builder.as_ref().map(Builder::meta).or(self.built.get()).cloned().ok_or_else(|| err("the build failed"))
    }
}

impl Setup {
    /// The builder, as long as the API is not built. `call` is what the user
    /// wrote, e.g. `queryField("me")`.
    pub(crate) fn open(&self, call: impl FnOnce() -> String) -> Result<RefMut<'_, Builder>, JsValue> {
        RefMut::filter_map(self.tables.builder.borrow_mut(), Option::as_mut).map_err(|_| {
            config::refused(format!(
                "{} must be called before the first request, the api has already been built",
                call()
            ))
        })
    }

    pub(crate) fn meta(&self) -> Result<Arc<Meta>, JsValue> {
        self.tables.meta()
    }
}

/// A custom field: `{ type, nullable, args, description, resolve }`, where
/// `type` is a GraphQL type or what `implementObject` returned.
fn custom_field(b: &Builder, name: String, config: &JsValue) -> Result<CustomField, JsValue> {
    let ty = config::get(config, "type")?;
    let item = config::list_item(&ty);
    let table = config::text(item.as_ref().unwrap_or(&ty), "table")?;
    let output = match table {
        Some(table) => Output::Model {
            model: b.model(&table).map_err(err)?,
            list: item.is_some(),
            nullable: config::get(config, "nullable")?.is_truthy(),
        },
        None => Output::Type(config::graphql_type(config, &format!("field \"{name}\""))?),
    };

    let args = config::typed_names(&config::get(config, "args")?, &format!("argument of field \"{name}\":"))?;
    // subscription fields have none
    let resolve: Option<Function> = config::get(config, "resolve")?.dyn_into().ok();
    let resolve = SendWrapper::new(resolve);
    let resolver: rumble::Resolver = Arc::new(move |params: ResolveParams| {
        let resolve = resolve.clone();

        boxed(async move {
            let Some(resolve) = &*resolve else {
                return Ok(serde_json::Value::Null);
            };

            let parent = match &params.parent {
                Some(p) => json_to_js(p).map_err(js_error)?,
                None => JsValue::NULL,
            };

            let args = json_to_js(&params.args).map_err(js_error)?;
            let session = JsValue::from(Session { inner: params.session.clone() });
            let ctx = ctx_js(&params.session.ctx());
            let result = call_js(resolve, &Array::of4(&parent, &args, &ctx, &session)).await.map_err(js_error)?;
            js_to_json(&result).map_err(js_error)
        })
    });

    Ok(CustomField {
        name,
        output,
        args,
        arg_descriptions: vec![],
        description: config::text(config, "description")?,
        resolve: resolver,
        mcp: mcp_tool(config::get(config, "mcp")?)?,
    })
}

/// `mcp` of a mutation field: whether it is an MCP tool.
fn mcp_tool(value: JsValue) -> Result<bool, JsValue> {
    if value.is_undefined() || value.is_null() {
        return Ok(false);
    }

    value.as_bool().ok_or_else(|| JsValue::from_str("rumble: `mcp` of a field is true or false"))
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
fn subscription_def(b: &Builder, name: String, config: &JsValue) -> Result<rumble::SubscriptionDef, JsValue> {
    let field = custom_field(b, name, config)?;
    let subscribe: Function = config::get(config, "subscribe")?.dyn_into()?;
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

/// The setup of an API for the models of `catalog`, read and written through
/// `db`: a drizzle instance, a node-postgres pool or connection, or a `Driver`.
#[wasm_bindgen(js_name = createSetup, unchecked_return_type = "Promise<Setup>")]
pub fn create_setup(
    #[wasm_bindgen(unchecked_param_type = "Catalog")] catalog: JsValue,
    db: JsValue,
    #[wasm_bindgen(unchecked_param_type = "Options & JsOptions")] options: JsValue,
) -> Promise {
    console_error_panic_hook::set_once();

    runtime::spawn(async move {
        let catalog = Catalog::from_json(&config::json_text(&catalog)).map_err(rumble_err)?;
        // one object, read as its data and as its callbacks
        let data = options::data(&options)?;
        let options: JsOptions = serde_wasm_bindgen::from_value(options)?;
        let client = driver::Client::new(db)?;
        // writes run in transactions when one can have a connection of its own
        let atomic = client.has_transactions();
        let driver = driver::JsDriver::new(client);
        let mut builder = Builder::from_catalog(&catalog, driver).await.map_err(rumble_err)?;
        builder.atomic_writes = atomic;
        let pubsub = options.apply(data, &mut builder);
        let tables = Tables { builder: Rc::new(RefCell::new(Some(builder))), built: Rc::default() };
        Ok(Setup { tables, fields: Rc::default(), pubsub }.into())
    })
}

#[wasm_bindgen]
impl Setup {
    /// What `r.fields` is: the fields of every table to write filters with.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn fields(&self) -> Result<JsValue, JsValue> {
        self.by_table(|table| self.fields_of(table))
    }

    /// What `r.abilities` is: the rules of every table.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn abilities(&self) -> Result<JsValue, JsValue> {
        self.by_table(|table| {
            TableAbilities { setup: self.clone(), table: table.into(), fields: self.fields_of(table) }.into()
        })
    }

    /// Reads a `where`: a filter, one of Drizzle's filter objects, or a function
    /// of the fields returning either; nothing when it has no condition.
    #[wasm_bindgen(js_name = readFilter)]
    pub fn read_filter(&self, table: &str, value: JsValue) -> Result<Option<Filter>, JsValue> {
        let value = match value.dyn_into::<Function>() {
            Ok(function) => function.call1(&JsValue::UNDEFINED, &self.fields_of(table))?,
            Err(value) => value,
        };

        where_object::read(&*self.meta()?, table, &value)
    }

    /// Hands the `where` of Drizzle's relations, e.g. of `publishedPosts`, to the
    /// engine, which applies it wherever the relation is read or filtered by.
    #[wasm_bindgen(js_name = filterRelations)]
    pub fn filter_relations(&self, relations: &JsValue) -> Result<(), JsValue> {
        for (table, entry) in config::entries(relations) {
            // views are not exposed
            let Ok(id) = self.meta()?.by_name(&table).map(|m| m.id) else { continue };

            for (name, relation) in config::entries(&config::get(&entry, "relations")?) {
                let target = config::text(&relation, "targetTableName")?.unwrap_or_default();
                let filter = self.read_filter(&target, config::get(&relation, "where")?)?;

                if let Some(filter) = filter {
                    self.open(|| "filterRelations()".into())?.filter_relation(id, &name, filter.expr).map_err(err)?;
                }
            }
        }

        // fields looked up before lead over the relations without their filters
        self.fields.borrow_mut().clear();
        Ok(())
    }

    /// A scalar; `parse` and `serialize` check and normalize values (throw to reject).
    pub fn scalar(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("scalar(\"{name}\")"))?;
        let parse = codec(config::get(config, "parse")?).ok_or_else(|| {
            config::refused(format!(
                "scalar \"{name}\" needs a `parse` function: it checks input values and gives the scalar its type"
            ))
        })?;

        let scalar = rumble::types::ScalarType {
            name: name.clone(),
            description: config::text(config, "description")?,
            parse: Some(parse),
            serialize: codec(config::get(config, "serialize")?),
        };

        b.schema.types.scalars.insert(name.clone(), scalar);
        Ok(name)
    }

    /// An input object type; `validate(value)` returns the value to use.
    #[wasm_bindgen(js_name = inputType)]
    pub fn input_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("inputType(\"{name}\")"))?;
        let input = rumble::types::InputType {
            name: name.clone(),
            description: config::text(config, "description")?,
            fields: config::typed_names(&config::get(config, "fields")?, &format!("input type \"{name}\" field"))?,
            validate: codec(config::get(config, "validate")?),
        };

        b.schema.types.inputs.insert(name.clone(), input);
        Ok(name)
    }

    /// An object type read from the JSON resolvers return.
    #[wasm_bindgen(js_name = objectType)]
    pub fn object_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("objectType(\"{name}\")"))?;
        let object = rumble::types::ObjectType {
            name: name.clone(),
            description: config::text(config, "description")?,
            fields: config::typed_names(&config::get(config, "fields")?, &format!("object type \"{name}\" field"))?,
        };

        b.schema.types.objects.insert(name.clone(), object);
        Ok(name)
    }

    /// An enum type; resolvers and arguments see its values as strings.
    #[wasm_bindgen(js_name = enumType)]
    pub fn enum_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("enumType(\"{name}\")"))?;
        let values: Array = config::get(config, "values")?
            .dyn_into()
            .map_err(|_| config::refused(format!("enum \"{name}\" needs a list of `values`")))?;

        let e = rumble::types::EnumType {
            name: name.clone(),
            description: config::text(config, "description")?,
            values: values.iter().filter_map(|v| v.as_string()).collect(),
        };

        b.schema.types.enums.insert(name.clone(), e);
        Ok(name)
    }

    /// Exposes a table as an object type: `{ table, refName, fields, search }`,
    /// with the extra `fields` by name. Returns the name of the type, by
    /// default the singular of the table's (`Person` for `people`).
    pub fn object(&self, config: &JsValue) -> Result<String, JsValue> {
        let (mut b, id) = self.table_call("implementObject", config)?;
        let name = config::text(config, "refName")?.unwrap_or_else(|| {
            use rumble::graphql::{singular, upper_first};
            upper_first(&singular(&b.meta().model(id).name))
        });

        let fields = config::entries(&config::get(config, "fields")?)
            .into_iter()
            .map(|(name, field)| custom_field(&b, name, &field))
            .collect::<Result<Vec<_>, _>>()?;

        let search = config::get(config, "search")?;
        let search = if search.is_falsy() && !search.is_undefined() {
            rumble::SearchColumns::Off
        } else if let Ok(columns) = config::get(&search, "columns")?.dyn_into::<Array>() {
            rumble::SearchColumns::Only(columns.iter().filter_map(|c| c.as_string()).collect())
        } else {
            rumble::SearchColumns::Text
        };

        b.schema.objects.retain(|o| o.model != id);
        b.schema.objects.push(ObjectConfig { search, fields, ..ObjectConfig::new(id, name.clone()) });
        Ok(name)
    }

    /// The list and by-id queries of a table:
    /// `{ table, listName, singleName, listAction, readAction }`.
    pub fn query(&self, config: &JsValue) -> Result<(), JsValue> {
        let (mut b, model) = self.table_call("implementQuery", config)?;
        let query = QueryConfig {
            model,
            list_name: config::text(config, "listName")?,
            single_name: config::text(config, "singleName")?,
            list_action: config::text(config, "listAction")?,
            read_action: config::text(config, "readAction")?,
        };

        b.schema.queries.retain(|q| q.model != model);
        b.schema.queries.push(query);
        Ok(())
    }

    /// The count query of a table: `{ table, name, isAllowed, listAction }`.
    pub fn count(&self, config: &JsValue) -> Result<(), JsValue> {
        let (mut b, model) = self.table_call("implementCount", config)?;
        let name = config::text(config, "name")?;
        let count = CountConfig {
            model,
            name: name.clone(),
            is_allowed: config::get(config, "isAllowed")?.dyn_into().ok().map(count_guard),
            list_action: config::text(config, "listAction")?,
        };

        b.schema.counts.retain(|c| !(c.model == model && c.name == name));
        b.schema.counts.push(count);
        Ok(())
    }

    #[wasm_bindgen(js_name = queryField)]
    pub fn query_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("queryField(\"{name}\")"))?;
        let field = custom_field(&b, name, config)?;
        b.schema.query_fields.retain(|f| f.name != field.name);
        b.schema.query_fields.push(field);
        Ok(())
    }

    /// A subscription field: `config.subscribe(args, ctx, session, signal)`
    /// returns an async iterable of events, each read like a field's result.
    #[wasm_bindgen(js_name = subscriptionField)]
    pub fn subscription_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("subscriptionField(\"{name}\")"))?;
        let field = subscription_def(&b, name, config)?;
        b.schema.subscription_fields.retain(|f| f.name != field.name);
        b.schema.subscription_fields.push(field);
        Ok(())
    }

    #[wasm_bindgen(js_name = mutationField)]
    pub fn mutation_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("mutationField(\"{name}\")"))?;
        let field = custom_field(&b, name, config)?;
        b.schema.mutation_fields.retain(|f| f.name != field.name);
        b.schema.mutation_fields.push(field);
        Ok(())
    }

    pub fn build(&self) -> Result<Engine, JsValue> {
        let builder = self.tables.builder.borrow_mut().take().ok_or_else(|| err("the engine is already built"))?;
        let _ = self.tables.built.set(builder.meta().clone());

        // the pubsub runs as tasks of the runtime
        let rumble = runtime::enter(|| builder.finish()).map_err(err)?;
        Ok(Engine { inner: rumble, pubsub: self.pubsub.clone() })
    }
}

impl Setup {
    /// The fields of a table to write filters with.
    fn fields_of(&self, table: &str) -> JsValue {
        filters::fields(&self.tables, &self.fields, table)
    }

    /// An object with what `make` returns for each table, which throws for
    /// names that are no table.
    fn by_table(&self, make: impl Fn(&str) -> JsValue) -> Result<JsValue, JsValue> {
        let unknown = |target: JsValue, name: JsValue, _object: JsValue| -> Result<JsValue, JsValue> {
            match name.as_string() {
                // `then` is what `await` looks for
                Some(table) if table != "then" && !Reflect::has(&target, &name)? => {
                    Err(config::refused(format!("unknown table \"{table}\"")))
                }
                _ => Reflect::get(&target, &name),
            }
        };

        let object = config::object_with_fallback(unknown);
        for model in self.meta()?.models() {
            Reflect::set(&object, &JsValue::from_str(&model.name), &make(&model.name))?;
        }

        Ok(object)
    }

    /// The builder and the `table` of a config, for `r.<call>({ table })`.
    fn table_call(&self, call: &str, config: &JsValue) -> Result<(RefMut<'_, Builder>, ModelId), JsValue> {
        let table = config::text(config, "table")?.unwrap_or_default();
        let b = self.open(|| format!("{call}({{ table: \"{table}\" }})"))?;
        let id = b.model(&table).map_err(err)?;
        Ok((b, id))
    }
}

/// `isAllowed(ctx)` of a count query.
fn count_guard(is_allowed: Function) -> rumble::graphql::Guard {
    let is_allowed = SendWrapper::new(is_allowed);

    Arc::new(move |ctx: rumble::Ctx| {
        let is_allowed = is_allowed.clone();

        boxed(async move {
            let allowed = call_js(&is_allowed, &Array::of1(&ctx_js(&ctx))).await.map_err(js_error)?;
            Ok(allowed.is_truthy())
        })
    })
}
