//! Tables that come and go while the app runs (feature `runtime-schema`), read
//! from a Postgres schema. PROTOTYPE.
//!
//! The derived models stay as they are, and the API for them is built once. The
//! tables of one Postgres schema come on top, of which there may be a hundred
//! thousand: too many for one API. So rumble only keeps a [`directory`] of them,
//! and answers a request that names some with a small API of the models and
//! these tables, one of the [`slices`]. Who may do what with these tables is
//! data as well: one rule answers for all of them, at every request.

mod access;
mod directory;
mod lookup;
mod outline;
mod pool;
mod read;
mod slices;
mod watch;
mod words;

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use toasty_core::schema::app::{FieldTy, ModelId, ModelSet};

pub use self::access::Access;
use self::directory::Directory;
use self::outline::Outline;
pub(crate) use self::pool::Pooled;
use self::read::Table;
use self::slices::{Needs, Slices};
pub(crate) use self::watch::watch;
pub(crate) use self::words::{Words, in_http, in_operation};
use super::instance::Shared;
use crate::api::{BoxFuture, Ctx, Error, ErrorCode, Grant, Outcome, Rumble, context};
use crate::engine::catalog::Catalog;
use crate::engine::graphql::camel_case;
use crate::engine::meta::ModelHints;
use crate::engine::{Builder, Caller, CountConfig, Engine, ObjectConfig, QueryConfig, Rule, overdue, sql_bridge};

/// How many tables one request may need.
const MOST_TABLES: usize = 50;

/// Of this many changed tables at most, the columns are looked at right away to
/// tell of those that can't be served. Of more, when they are first asked for.
const CHECKED: usize = 100;

/// The actions the rule is asked for.
const ACTIONS: [&str; 4] = ["read", "create", "update", "delete"];

type Rules = Arc<dyn Fn(Ctx, Access) -> BoxFuture<Result<Vec<Grant>, Error>> + Send + Sync>;

/// The Postgres schema whose tables the API has besides its models, for
/// [`Setup::runtime_schema`](crate::Setup::runtime_schema).
#[derive(Clone)]
pub struct RuntimeSchema {
    name: String,
    every: Option<Duration>,
    listen: Option<String>,
    rules: Option<Rules>,
    keep: usize,
}

impl RuntimeSchema {
    /// The tables of the Postgres schema `name`. It is looked at every minute.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), every: Some(Duration::from_secs(60)), listen: None, rules: None, keep: 200 }
    }

    /// Looks for changes this often, or only on
    /// [`Rumble::refresh_schema`] and notifications with `None`.
    pub fn every(mut self, every: impl Into<Option<Duration>>) -> Self {
        self.every = every.into();
        self
    }

    /// How many of the small APIs are kept, each for the tables that some request
    /// needed together (default 200).
    pub fn keep(mut self, most: usize) -> Self {
        self.keep = most.max(1);
        self
    }

    /// Listens on `url` for `NOTIFY rumble_schema, 'a_table'`, which an app sends
    /// in the transaction that changes the table. Without a name, all are looked
    /// at.
    pub fn listen(mut self, url: impl Into<String>) -> Self {
        self.listen = Some(url.into());
        self
    }

    /// Answers who may do what, for every table and at every request: what the
    /// grants allow adds up, and without one nothing is allowed.
    pub fn rules<C, F, Fut>(mut self, rules: F) -> Self
    where
        C: Send + Sync + 'static,
        F: Fn(Arc<C>, Access) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Grant>, Error>> + Send + 'static,
    {
        let rules = Arc::new(rules);
        self.rules = Some(Arc::new(move |ctx, access| {
            let rules = rules.clone();
            Box::pin(async move { rules(context::downcast::<C>(ctx)?, access).await })
        }));

        self
    }

    /// Registers what the API has of a table.
    fn implement(&self, b: &mut Builder, table: &Table) -> Result<(), Error> {
        let model = b.model(&table.model)?;
        b.schema.objects.push(ObjectConfig::new(model, crate::engine::graphql::upper_first(&table.model)));
        b.schema.queries.push(QueryConfig {
            // the English plural of a name someone typed is rarely a word
            list_name: Some(table.model.clone()),
            single_name: Some(format!("{}ByKey", table.model)),
            ..QueryConfig::new(model)
        });

        b.schema.counts.push(CountConfig { name: Some(format!("{}Count", table.model)), ..CountConfig::new(model) });

        for action in ACTIONS {
            let Some(rules) = self.rules.clone() else { continue };
            let access = Access::new(&table.name, model, action, b.meta().clone());
            let id = b.abilities.allow(model, vec![action.to_owned()]);
            let rule = move |Caller { ctx, is_ai }| -> BoxFuture<Result<Outcome, Error>> {
                let answer = rules(ctx, access.clone().with_ai(is_ai));
                Box::pin(async move { Ok(Outcome::Grants(answer.await?)) })
            };

            b.abilities.set(id, Rule::Dynamic(Arc::new(rule)));
            b.abilities.place(id, &format!("the rules of the schema \"{}\"", self.name));
        }

        Ok(())
    }
}

/// Connects to the models, and what the builder has to know of them.
pub(crate) type Prepare = Arc<dyn Fn(ModelSet, ModelHints) -> BoxFuture<Result<Builder, Error>> + Send + Sync>;

pub(crate) type Configure = Arc<dyn Fn(&Rumble) -> Result<(), Error> + Send + Sync>;

/// The tables of the schema, and the APIs made of them.
pub(crate) struct Runtime {
    pub schema: RuntimeSchema,
    models: ModelSet,
    prepare: Prepare,
    configure: Configure,

    /// What reads the tables.
    reader: toasty::Db,

    /// The names in the API that the models of the app have.
    taken: HashSet<String>,
    directory: RwLock<Directory>,

    /// Of the API with the models alone.
    outline: OnceLock<Outline>,

    /// Held while the directory is brought up to date, so that an older look at
    /// the tables never takes the place of a newer one.
    refreshing: tokio::sync::Mutex<()>,
    slices: Slices,
}

/// What [`Rumble::refresh_schema`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaRefresh {
    /// Some tables came, went or changed.
    pub changed: bool,

    /// The tables left out, each with the reason.
    pub skipped: Vec<String>,
}

impl Runtime {
    pub fn new(
        schema: RuntimeSchema,
        models: ModelSet,
        prepare: Prepare,
        configure: Configure,
        reader: toasty::Db,
    ) -> Self {
        let roots = (&models).into_iter().filter_map(|model| model.as_root());
        let tables =
            roots.map(|root| camel_case(&sql_bridge::unescaped(sql_bridge::split_table_name(&root.table_name).1)));
        let slices = Slices::new(schema.keep);

        Self {
            taken: tables.collect(),
            schema,
            models,
            prepare,
            configure,
            reader,
            directory: RwLock::default(),
            outline: OnceLock::new(),
            refreshing: Default::default(),
            slices,
        }
    }

    /// Looks for changes of the tables with these `names`, or of all, and forgets
    /// what was built of those that changed.
    pub async fn refresh(&self, names: Option<&[String]>) -> Result<SchemaRefresh, Error> {
        let _turn = self.refreshing.lock().await;
        let read = directory::read(&self.reader, &self.schema.name, names).await?;
        let changes = self.directory.write().unwrap().update(read, names, &self.taken);
        self.slices.forget(&changes.tables);

        let mut skipped = changes.skipped;
        if (1..=CHECKED).contains(&changes.tables.len()) {
            skipped.extend(self.read_columns(changes.tables.iter()).await?.1);
        }

        skipped.iter().for_each(|problem| tracing::warn!("runtime schema: {problem}"));
        Ok(SchemaRefresh { changed: !changes.tables.is_empty(), skipped })
    }

    /// The API with the tables that a request with these `words` needs; `None`
    /// when it only needs the models.
    pub async fn engine(&self, live: &Arc<Shared>, words: &Words) -> Result<Option<Engine>, Error> {
        let (tables, leads) = self.directory.read().unwrap().named(&self.schema.name, &words.all);
        if tables.is_empty() {
            return Ok(None);
        }

        if tables.len() > MOST_TABLES {
            let message =
                format!("a request can use {MOST_TABLES} tables made at runtime, this one names {}", tables.len());
            return Err(Error::new(message).with_code(ErrorCode::BadRequest));
        }

        let mut fields = self.outline.get().and_then(|outline| outline.named(words));
        if let Some(fields) = &mut fields {
            fields.extend(leads);
        }

        let needs = Needs { tables, fields };
        let build = || async {
            let (tables, _) = self.read_columns(needs.tables.iter()).await?;
            self.build(live, &tables, needs.fields.as_ref()).await
        };

        self.slices.get(&needs, build).await.map(Some)
    }

    /// The tables with these names in the API, and why some can't be served.
    async fn read_columns(&self, names: impl Iterator<Item = &String>) -> Result<(Vec<Table>, Vec<String>), Error> {
        let names: Vec<String> = {
            let directory = self.directory.read().unwrap();
            names.filter_map(|name| Some(directory.get(name)?.name.clone())).collect()
        };

        let found = read::read(&self.reader, &self.schema.name, &names).await?;
        Ok(read::tables(found, &self.schema.name, &self.fixed_tables()))
    }

    /// The API with the models of the app alone.
    pub async fn base(&self, live: &Arc<Shared>) -> Result<Engine, Error> {
        self.build(live, &[], None).await
    }

    /// The API with these `tables`, and of the models and fields of the app those
    /// with the names in `fields`, or all.
    async fn build(
        &self,
        live: &Arc<Shared>,
        tables: &[Table],
        fields: Option<&BTreeSet<String>>,
    ) -> Result<Engine, Error> {
        let (models, hints) = self.describe(tables)?;
        let mut builder = (self.prepare)(models, hints).await?;
        builder.run_apart = Some(overdue::with_driver(self.reader.clone()));
        if let Some(base) = live.current() {
            builder.beside(&base);
            builder.change_feed = None;
            builder.missing_index_warnings = false;
            // the first one told of what is wrong with the models
            builder.warn = Arc::new(|message| tracing::debug!("{message}"));
        } else {
            let live = Arc::downgrade(live);
            builder.other_tables = Some(Arc::new(move |schema, table| Self::model_of(&live, schema, table)));
        }

        for table in tables {
            self.schema.implement(&mut builder, table)?;
        }

        let r = Rumble::staged(builder, live.clone());
        (self.configure)(&r)?;
        lookup::add(&r, &Arc::downgrade(live));
        r.configure("runtime_schema()", |builder| self.cut(builder, tables, fields))?;
        r.finish_staged()
    }

    /// Leaves out what is not in `fields`.
    fn cut(&self, builder: &mut Builder, tables: &[Table], fields: Option<&BTreeSet<String>>) -> Result<(), Error> {
        if self.outline.get().is_none() {
            let _ = self.outline.set(Outline::of(builder)?);
        }

        if let Some(fields) = fields {
            let tables = tables.iter().map(|table| builder.model(&table.model)).collect::<Result<_, _>>()?;
            let meta = builder.meta().clone();
            outline::keep(&mut builder.schema, &meta, &tables, fields);
        }

        Ok(())
    }

    fn describe(&self, tables: &[Table]) -> Result<(ModelSet, ModelHints), Error> {
        let catalog = Catalog {
            models: tables.iter().map(|table| table.described(&self.schema.name)).collect(),
            scalars: Default::default(),
            fixed: read::fixed(&self.models),
            native_types: true,
        };

        let (described, hints) = catalog.build()?;
        let mut all: Vec<_> = (&self.models).into_iter().cloned().chain(described).collect();
        add_back_relations(&mut all, &self.models);

        let mut models = ModelSet::new();
        all.into_iter().for_each(|model| models.add(model));
        Ok((models, hints))
    }

    /// The name in the API of a table that changed, if it is one of these.
    fn model_of(live: &Weak<Shared>, schema: &str, table: &str) -> Option<String> {
        let live = live.upgrade()?;
        let runtime = live.runtime()?;
        (schema == runtime.schema.name).then(|| runtime.name_of(table)).flatten()
    }

    /// The name in the API of a table.
    pub fn name_of(&self, table: &str) -> Option<String> {
        let name = camel_case(table);
        let directory = self.directory.read().unwrap();
        directory.get(&name).is_some_and(|listed| listed.name == table).then_some(name)
    }

    /// How many tables it knows, and how many APIs it has made of them.
    pub fn sizes(&self) -> (usize, usize) {
        (self.directory.read().unwrap().len(), self.slices.len())
    }

    fn fixed_tables(&self) -> Vec<String> {
        read::fixed(&self.models).into_iter().map(|model| model.name).collect()
    }
}

/// Lets a derived model lead to the rows of described ones that reference it.
fn add_back_relations(models: &mut [toasty_core::schema::app::Model], fixed: &ModelSet) {
    let references: Vec<(ModelId, toasty_core::schema::app::FieldId, String)> = models
        .iter()
        .filter(|model| !fixed.contains(model.id()))
        .filter_map(|model| model.as_root())
        .flat_map(|root| {
            root.fields.iter().filter_map(|field| match &field.ty {
                FieldTy::BelongsTo(relation) if fixed.contains(relation.target) => {
                    Some((relation.target, field.id, root.table_name.clone()))
                }
                _ => None,
            })
        })
        .collect();

    for (target, pair, table) in references {
        let name = sql_bridge::unescaped(sql_bridge::split_table_name(&table).1);
        let Some(model) = models.iter_mut().find(|model| model.id() == target) else { continue };
        let root = model.as_root_mut_unwrap();

        // two references of a table, or a field of the struct: the first keeps the name
        if root.fields.iter().any(|field| field.name.app.as_deref() == Some(&*name)) {
            tracing::warn!("runtime schema: \"{}\" has no way back to \"{name}\", the name is taken", root.table_name);
            continue;
        }

        let index = root.fields.len();
        root.fields.push(read::back_relation(root.id.field(index), pair, &name));
        for model in models.iter_mut().filter(|model| model.id() == pair.model) {
            if let FieldTy::BelongsTo(relation) = &mut model.as_root_mut_unwrap().fields[pair.index].ty {
                relation.pair = Some(target.field(index));
            }
        }
    }
}
