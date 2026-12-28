//! Setup: models, abilities, types and fields from JS.

mod codecs;
mod fields;
mod held;
mod results;
mod scalars;
mod subscriptions;

use std::cell::{OnceCell, RefCell, RefMut};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function, Promise, Reflect};
use rumble_core::meta::Meta;
use rumble_core::types::{EnumType, InputType, ObjectType};
use rumble_core::{Builder, CountConfig, ObjectConfig, QueryConfig, SearchColumns, graphql};
use serde::de::DeserializeOwned;
use toasty_core::schema::app::ModelId;
use wasm_bindgen::prelude::*;

use crate::abilities::TableAbilities;
use crate::call::{boxed, call_js};
use crate::catalog::Catalog;
use crate::columns::Columns;
use crate::driver::{Client, JsDriver};
use crate::engine::Engine;
use crate::errors::{err, js_error, rumble_err, setup_error};
use crate::filters::{self, Filter};
use crate::js::{self, Js};
use crate::options::{self, CountOptions, JsOptions, Kept, ObjectOptions, QueryOptions, known};
use crate::{abilities, config, runtime, scope, tracing_js, where_object};
use results::Results;
pub(crate) use scalars::Scalars;

/// Everything the app configures before the first request: tables, abilities,
/// types and fields. `build` turns it into the [`Engine`].
#[wasm_bindgen]
#[derive(Clone)]
pub struct Setup {
    pub(crate) shared: Rc<Shared>,
    options: Kept,
}

/// What the setup shares with the sessions of the built engine.
pub(crate) struct Shared {
    pub(crate) tables: Tables,
    fields: Rc<filters::FieldCache>,
    scalars: Scalars,

    /// Known once the engine is built.
    results: OnceCell<Results>,

    /// The tables of `filter()`s whose `by` was not called yet.
    pub(crate) unfinished_filters: RefCell<Vec<Rc<String>>>,
}

impl Shared {
    /// Reads a `where`: a filter, one of Drizzle's filter objects, or a function
    /// of the fields returning either; nothing when it has no condition.
    pub(crate) fn read_filter(&self, table: &str, value: JsValue) -> Result<Option<Filter>, JsValue> {
        let value = match value.dyn_into::<Function>() {
            Ok(function) => function.call1(&JsValue::UNDEFINED, &self.fields_of(table))?,
            Err(value) => value,
        };

        where_object::read(self.tables.schema(&*self.tables.meta()?), table, &value)
    }

    /// The fields of a table to write filters with.
    fn fields_of(&self, table: &str) -> JsValue {
        filters::fields(&self.tables, &self.fields, table)
    }
}

/// The tables, known before and after the build.
#[derive(Clone)]
pub(crate) struct Tables {
    builder: Rc<RefCell<Option<Builder>>>,

    /// The tables of the built engine; dynamic rules read their answers with
    /// them.
    pub(crate) built: Rc<OnceCell<Arc<Meta>>>,

    pub(crate) columns: Rc<Columns>,
}

/// The tables with their columns, to read filters with.
#[derive(Clone, Copy)]
pub(crate) struct Schema<'a> {
    pub(crate) meta: &'a Meta,
    pub(crate) columns: &'a Columns,
}

impl Tables {
    pub(crate) fn schema<'a>(&'a self, meta: &'a Meta) -> Schema<'a> {
        Schema { meta, columns: &self.columns }
    }

    pub(crate) fn meta(&self) -> Result<Arc<Meta>, JsValue> {
        let builder = self.builder.borrow();
        builder.as_ref().map(Builder::meta).or(self.built.get()).cloned().ok_or_else(|| err("the build failed"))
    }
}

impl Setup {
    /// The builder, as long as the API is not built. `call` is what the user
    /// wrote, e.g. `queryField("me")`.
    pub(crate) fn open(&self, call: impl FnOnce() -> String) -> Result<RefMut<'_, Builder>, JsValue> {
        RefMut::filter_map(self.shared.tables.builder.borrow_mut(), Option::as_mut).map_err(|_| {
            setup_error(format!("{} must be called before the first request, the api has already been built", call()))
        })
    }

    pub(crate) fn meta(&self) -> Result<Arc<Meta>, JsValue> {
        self.shared.tables.meta()
    }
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
        let mut catalog = Catalog::from_json(&js::json_text(&catalog)).map_err(rumble_err)?;
        // one object, read as its data and as its callbacks
        let data = options::read_data(&options)?;
        let mut options: JsOptions = serde_wasm_bindgen::from_value(options)?;
        let columns = std::mem::take(&mut options.columns);
        let scalars = Scalars::default();
        for column in columns.values().flatten() {
            column.scalar.as_ref().map_or(Ok(None), |scalar| scalars.read(scalar))?;
        }

        for field in catalog.models.iter().flat_map(|model| &model.fields) {
            if let (Some(scalar), Some(ty)) = (&field.scalar, &field.ty) {
                scalars.describe_by_column(scalar, ty);
            }
        }

        catalog.scalars = scalars.types();
        let client = Client::new(db)?;
        // writes run in transactions when one can have a connection of its own
        let atomic = client.has_transactions();
        let callers = scope::callers(client.is_host());
        let mut builder = catalog.connect(JsDriver::new(client), runtime::js_runtime()).await.map_err(rumble_err)?;

        builder.atomic_writes = atomic;
        builder.callers = callers;
        if let Some(scalar) = builder.schema.types.scalars.get_mut("BigInt") {
            scalar.parse = Some(Arc::new(codecs::parse_js_big_int));
        }

        let options = options.apply(data, &mut builder);
        let columns = Rc::new(Columns::new(builder.meta(), &catalog, columns));
        let tables = Tables { builder: Rc::new(RefCell::new(Some(builder))), built: Rc::default(), columns };
        Ok(Setup {
            shared: Rc::new(Shared {
                tables,
                fields: Rc::default(),
                scalars,
                results: OnceCell::new(),
                unfinished_filters: RefCell::default(),
            }),
            options,
        }
        .into())
    })
}

#[wasm_bindgen]
impl Setup {
    /// What `r.fields` is: the fields of every table to write filters with.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn fields(&self) -> Result<JsValue, JsValue> {
        self.by_table(|table| self.shared.fields_of(table))
    }

    /// What `r.abilities` is: the rules of every table.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn abilities(&self) -> Result<JsValue, JsValue> {
        self.by_table(|table| {
            TableAbilities { setup: self.clone(), table: table.into(), fields: self.shared.fields_of(table) }.into()
        })
    }

    /// Hands the `where` of Drizzle's relations, e.g. of `publishedPosts`, to the
    /// engine, which applies it wherever the relation is read or filtered by.
    #[wasm_bindgen(js_name = filterRelations)]
    pub fn filter_relations(&self, relations: &JsValue) -> Result<(), JsValue> {
        for (table, entry) in js::entries(relations) {
            // views are not exposed
            let Ok(id) = self.meta()?.by_name(&table).map(|m| m.id) else { continue };

            for (name, relation) in js::entries(&js::get(&entry, "relations")?) {
                let target = js::text(&relation, "targetTableName")?.unwrap_or_default();
                if self.meta()?.by_name(&target).is_err() {
                    continue;
                }

                let filter = self.shared.read_filter(&target, js::get(&relation, "where")?)?;

                if let Some(filter) = filter {
                    self.open(|| "filterRelations()".into())?.filter_relation(id, &name, filter.expr).map_err(err)?;
                }
            }
        }

        // fields looked up before lead over the relations without their filters
        self.shared.fields.borrow_mut().clear();
        Ok(())
    }

    /// An input object type; `validate(value)` returns the value to use.
    #[wasm_bindgen(js_name = inputType)]
    pub fn input_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("inputType(\"{name}\")"))?;
        known::check_names(config, &format!("inputType(\"{name}\")"), &["fields", "description", "validate"])?;
        let place = format!("input type \"{name}\"");
        let input = InputType {
            name: name.clone(),
            description: js::text(config, "description")?,
            fields: config::typed_names(&js::get(config, "fields")?, &format!("{place} field"), &self.shared.scalars)?,
            validate: config::optional_function(config, "validate", &place)?.map(codecs::holding),
        };

        define(&mut b.schema.types.inputs, &name, input)?;
        Ok(name)
    }

    /// An object type read from the JSON resolvers return.
    #[wasm_bindgen(js_name = objectType)]
    pub fn object_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("objectType(\"{name}\")"))?;
        known::check_names(config, &format!("objectType(\"{name}\")"), &["fields", "description"])?;
        let object = ObjectType {
            name: name.clone(),
            description: js::text(config, "description")?,
            fields: config::typed_names(
                &js::get(config, "fields")?,
                &format!("object type \"{name}\" field"),
                &self.shared.scalars,
            )?,
        };

        define(&mut b.schema.types.objects, &name, object)?;
        Ok(name)
    }

    /// An enum type; resolvers and arguments see its values as strings.
    #[wasm_bindgen(js_name = enumType)]
    pub fn enum_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("enumType(\"{name}\")"))?;
        known::check_names(config, &format!("enumType(\"{name}\")"), &["values", "description"])?;
        let e = EnumType {
            name: name.clone(),
            description: js::text(config, "description")?,
            values: config::strings(config, "values", &format!("enum \"{name}\""))?,
        };

        define(&mut b.schema.types.enums, &name, e)?;
        Ok(name)
    }

    /// Exposes a table as an object type. Returns the name of the type.
    pub fn object(
        &self,
        #[wasm_bindgen(unchecked_param_type = "ObjectOptions")] options: JsValue,
    ) -> Result<String, JsValue> {
        let options: ObjectOptions = table_options("implementObject", options)?;
        let (mut b, id) = self.table_call("implementObject", &options.table)?;
        let default_name = || graphql::upper_first(&graphql::singular(&b.meta().model(id).name));
        let name = options.ref_name.unwrap_or_else(default_name);

        let fields = options.fields.iter().flat_map(|fields| js::entries(fields));
        let fields = fields
            .map(|(name, field)| fields::custom_field(&b, &self.shared, name, &field, false))
            .collect::<Result<Vec<_>, _>>()?;

        let search =
            search_columns(options.search.as_deref(), &format!("the `search` of table \"{}\"", options.table))?;

        let object = ObjectConfig { search, fields, ..ObjectConfig::new(id, name.clone()) };
        add(&mut b.schema.objects, object, &format!("implementObject({{ table: \"{}\" }})", options.table), |a, b| {
            a.model == b.model
        })?;
        Ok(name)
    }

    /// The list and by-id queries of a table.
    pub fn query(
        &self,
        #[wasm_bindgen(unchecked_param_type = "QueryOptions")] options: JsValue,
    ) -> Result<(), JsValue> {
        let options: QueryOptions = table_options("implementQuery", options)?;
        let (mut b, model) = self.table_call("implementQuery", &options.table)?;
        let QueryOptions { list_name, single_name, list_action, read_action, .. } = options;

        let query = QueryConfig { model, list_name, single_name, list_action, read_action };
        add(&mut b.schema.queries, query, &format!("implementQuery({{ table: \"{}\" }})", options.table), |a, b| {
            a.model == b.model
        })
    }

    /// The count query of a table.
    pub fn count(
        &self,
        #[wasm_bindgen(unchecked_param_type = "CountOptions")] options: JsValue,
    ) -> Result<(), JsValue> {
        let options: CountOptions = table_options("implementCount", options)?;
        let (mut b, model) = self.table_call("implementCount", &options.table)?;
        let CountOptions { name, list_action, is_allowed, .. } = options;
        let is_allowed = is_allowed.map(count_guard);

        let count = CountConfig { model, name, is_allowed, list_action };
        add(&mut b.schema.counts, count, &format!("implementCount({{ table: \"{}\" }})", options.table), |a, b| {
            a.model == b.model && a.name == b.name
        })
    }

    #[wasm_bindgen(js_name = queryField)]
    pub fn query_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("queryField(\"{name}\")"))?;
        let field = fields::custom_field(&b, &self.shared, name, config, false)?;
        let call = format!("queryField(\"{}\")", field.name);
        add(&mut b.schema.query_fields, field, &call, |a, b| a.name == b.name)
    }

    /// A subscription field: `config.subscribe(args, ctx, session, signal)`
    /// returns an async iterable of events, each read like a field's result.
    #[wasm_bindgen(js_name = subscriptionField)]
    pub fn subscription_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("subscriptionField(\"{name}\")"))?;
        let field = subscriptions::subscription_field(&b, &self.shared, name, config)?;
        let call = format!("subscriptionField(\"{}\")", field.name);
        add(&mut b.schema.subscription_fields, field, &call, |a, b| a.name == b.name)
    }

    #[wasm_bindgen(js_name = mutationField)]
    pub fn mutation_field(&self, name: String, config: &JsValue) -> Result<(), JsValue> {
        let mut b = self.open(|| format!("mutationField(\"{name}\")"))?;
        let field = fields::custom_field(&b, &self.shared, name, config, true)?;
        let call = format!("mutationField(\"{}\")", field.name);
        add(&mut b.schema.mutation_fields, field, &call, |a, b| a.name == b.name)
    }

    pub fn build(&self) -> Result<Engine, JsValue> {
        if let Some(table) = self.shared.unfinished_filters.borrow().first() {
            return Err(setup_error(format!(
                "abilities.{table}.filter() filters nothing until `by` gets its function"
            )));
        }

        let mut builder =
            self.shared.tables.builder.borrow_mut().take().ok_or_else(|| err("the engine is already built"))?;
        let _ = self.shared.tables.built.set(builder.meta().clone());

        builder.schema.types.scalars.extend(self.shared.scalars.types_of_fields());
        let _ = self.shared.results.set(Results::new(&builder.schema.types, self.shared.scalars.clone()));

        // the pubsub runs as tasks of the runtime
        let rumble = runtime::enter(|| builder.finish()).map_err(err)?;
        if let Some(sink) = &self.options.sink {
            tracing_js::register(rumble.instance(), sink.clone());
        }

        Ok(Engine { inner: rumble, pubsub: self.options.pubsub.clone(), shared: self.shared.clone() })
    }
}

impl Setup {
    /// An object with what `make` returns for each table, which throws for
    /// names that are no table.
    fn by_table(&self, make: impl Fn(&str) -> JsValue) -> Result<JsValue, JsValue> {
        let unknown = |target: JsValue, name: JsValue, _object: JsValue| -> Result<JsValue, JsValue> {
            match name.as_string() {
                // `then` is what `await` looks for
                Some(table) if table != "then" && !Reflect::has(&target, &name)? => {
                    Err(setup_error(format!("unknown table \"{table}\"")))
                }
                _ => Reflect::get(&target, &name),
            }
        };

        let object = js::object_with_fallback(unknown);
        for model in self.meta()?.models() {
            Reflect::set(&object, &JsValue::from_str(&model.name), &make(&model.name))?;
        }

        Ok(object)
    }

    /// The builder and the model of `table`, for `r.<call>({ table })`.
    fn table_call(&self, call: &str, table: &str) -> Result<(RefMut<'_, Builder>, ModelId), JsValue> {
        let b = self.open(|| format!("{call}({{ table: \"{table}\" }})"))?;
        let id = b.model(table).map_err(err)?;
        Ok((b, id))
    }
}

/// Reads the options of `r.<call>(options)`.
fn table_options<T: DeserializeOwned>(call: &str, options: JsValue) -> Result<T, JsValue> {
    known::check::<T>(&options, call, &[])?;
    serde_wasm_bindgen::from_value(options).map_err(|e| setup_error(format!("{call}: {e}")))
}

/// Adds the `item` that `call` makes, unless there is one that is the `same`:
/// that may restrict more, and must not go unnoticed.
fn add<T>(list: &mut Vec<T>, item: T, call: &str, same: impl Fn(&T, &T) -> bool) -> Result<(), JsValue> {
    if list.iter().any(|old| same(old, &item)) {
        return Err(setup_error(format!("{call} was called twice, put both together")));
    }

    list.push(item);
    Ok(())
}

fn define<T>(types: &mut HashMap<String, T>, name: &str, ty: T) -> Result<(), JsValue> {
    if types.contains_key(name) {
        return Err(setup_error(format!("two types are called \"{name}\", rename one of them")));
    }

    types.insert(name.into(), ty);
    Ok(())
}

/// The columns fuzzy search looks at: `false`, `{ columns }` or nothing.
fn search_columns(search: Option<&JsValue>, place: &str) -> Result<SearchColumns, JsValue> {
    let Some(search) = search else { return Ok(SearchColumns::Text) };
    if search.is_falsy() {
        return Ok(SearchColumns::Off);
    }

    known::check_names(search, place, &["columns"])?;
    if js::get(search, "columns")?.is_undefined() {
        return Ok(SearchColumns::Text);
    }

    config::strings(search, "columns", place).map(SearchColumns::Only)
}

/// `isAllowed({ context, isAI })` of a count query.
fn count_guard(is_allowed: Js<Function>) -> graphql::Guard {
    Arc::new(move |caller: rumble_core::Caller| {
        let is_allowed = is_allowed.clone();

        boxed(async move {
            let allowed = call_js(&is_allowed, &Array::of1(&abilities::params(&caller, []))).await.map_err(js_error)?;
            Ok(allowed.is_truthy())
        })
    })
}
