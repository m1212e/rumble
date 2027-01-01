//! The tables of the schema while the app runs: finds those a request needs,
//! asks what its caller may read, and has the small API for both.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, OnceLock, RwLock, Weak};

use toasty_core::schema::app::ModelSet;

use super::directory::{self, Directory, Listed};
use super::grants::{self, Granted, Rules};
use super::outline::Outline;
use super::slices::{Built, Needs, Slices};
use super::table::{self, Around, Problem, Table};
use super::taken::Taken;
use super::{RuntimeSchema, Words, read};
use crate::api::instance::Shared;
use crate::api::{BoxFuture, Error, ErrorCode, Rumble};
use crate::engine::meta::ModelHints;
use crate::engine::{Builder, Caller, Engine, Known, catalog::FixedModel};

/// How many tables one request may read.
const MOST_TABLES: usize = 50;

/// How many its words may name. The rule is asked for all of them.
const MOST_NAMED: usize = 1000;

/// Of this many changed tables at most, the columns are looked at right away to
/// tell of those that can't be served. Of more, when they are first asked for.
const CHECKED: usize = 100;

/// Connects to the models, and what the builder has to know of them.
pub(crate) type Prepare = Arc<dyn Fn(ModelSet, ModelHints) -> BoxFuture<Result<Builder, Error>> + Send + Sync>;

pub(crate) type Configure = Arc<dyn Fn(&Rumble) -> Result<(), Error> + Send + Sync>;

pub(crate) struct Runtime {
    pub schema: RuntimeSchema,
    pub(super) rules: Rules,
    pub(super) models: ModelSet,

    /// The same, by their tables.
    pub(super) fixed: Vec<FixedModel>,
    pub(super) prepare: Prepare,
    pub(super) configure: Configure,

    /// What reads the tables.
    pub(super) reader: toasty::Db,
    pub(super) directory: RwLock<Directory>,

    /// Of the API without tables made at runtime, as is what follows.
    pub(super) outline: OnceLock<Outline>,
    taken: OnceLock<Taken>,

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

    /// What the API leaves out, tables or references of them, each with the
    /// reason.
    pub skipped: Vec<String>,
}

impl Runtime {
    pub fn new(
        schema: RuntimeSchema,
        models: ModelSet,
        prepare: Prepare,
        configure: Configure,
        reader: toasty::Db,
    ) -> Result<Self, Error> {
        let rules = schema.rules.clone().ok_or_else(|| {
            Error::new("a `runtime_schema` needs `rules`, which say who may read its tables; without, nobody could")
        })?;

        Ok(Self {
            rules,
            fixed: read::fixed(&models),
            models,
            prepare,
            configure,
            reader,
            directory: RwLock::new(Directory::new(&schema.name)),
            outline: OnceLock::new(),
            taken: OnceLock::new(),
            refreshing: Default::default(),
            slices: Slices::new(schema.keep),
            schema,
        })
    }

    /// The API without tables made at runtime. Comes before everything else.
    pub async fn base(&self, live: &Arc<Shared>) -> Result<Engine, Error> {
        let engine = self.build(live, &Needs::default()).await?.engine;
        let _ = self.taken.set(Taken::of(&engine, &self.fixed)?);
        Ok(engine)
    }

    /// Looks for changes of the tables with these `names`, or of all, and forgets
    /// what was built of those that changed.
    pub async fn refresh(&self, names: Option<&[String]>) -> Result<SchemaRefresh, Error> {
        let taken = self.taken.get().ok_or_else(|| Error::internal("the API is not built yet"))?;
        let _turn = self.refreshing.lock().await;
        let read = directory::read(&self.reader, &self.schema.name, self.schema.comments, names).await?;
        let changes = self.directory.write().unwrap().update(read, names, taken);
        self.slices.forget(&changes.tables);

        let mut skipped = changes.skipped;
        if (1..=CHECKED).contains(&changes.tables.len()) {
            skipped.extend(self.problems(&changes.tables).await?);
        }

        skipped.iter().for_each(|problem| tracing::warn!("runtime schema: {problem}"));
        Ok(SchemaRefresh { changed: !changes.tables.is_empty(), skipped })
    }

    /// What is wrong with the columns of these tables, and with where they lead.
    async fn problems(&self, tables: &HashSet<String>) -> Result<Vec<String>, Error> {
        let names: BTreeSet<String> = {
            let directory = self.directory.read().unwrap();
            let targets = tables.iter().flat_map(|table| directory.targets(table));
            targets.chain(tables).cloned().collect()
        };

        let problems = self.read_columns(names.into_iter().collect()).await?.1;
        Ok(problems.into_iter().filter(|problem| tables.contains(&problem.table)).map(|problem| problem.what).collect())
    }

    /// Whether these words name any table.
    #[cfg(feature = "tower")]
    pub fn names_tables(&self, words: &Words) -> bool {
        !self.directory.read().unwrap().named(&words.all).tables.is_empty()
    }

    /// The API with the tables that a request with these `words` needs and its
    /// caller may read; `None` when there are none, as if they did not exist.
    pub async fn engine(&self, live: &Arc<Shared>, words: &Words, caller: &Caller) -> Result<Option<Engine>, Error> {
        let named = self.directory.read().unwrap().named(&words.all);
        refuse_more(MOST_NAMED, named.tables.len())?;

        let granted = self.ask(caller, named.tables.into_iter().collect()).await?;
        if granted.is_empty() {
            return Ok(None);
        }

        refuse_more(MOST_TABLES, granted.len())?;
        let fields = self.outline.get().and_then(|outline| outline.named(words)).map(|mut fields| {
            fields.extend(named.fields);
            fields
        });

        self.engine_for(live, &granted, fields, words.is_open, caller).await.map(Some)
    }

    /// The API for a caller with these rights, which are those of the next request.
    pub(super) async fn engine_for(
        &self,
        live: &Arc<Shared>,
        granted: &Granted,
        fields: Option<BTreeSet<String>>,
        is_open: bool,
        caller: &Caller,
    ) -> Result<Engine, Error> {
        let shown = |grants| is_open.then(|| grants::shown(grants)).flatten();
        let needs = Needs {
            tables: granted.iter().map(|(table, grants)| (table.clone(), shown(grants))).collect(),
            behind: self.behind(granted),
            is_open,
            fields,
        };

        let Built { mut engine, rights } = self.slices.get(&needs, || self.build(live, &needs)).await?;
        let granted = Arc::new(rights.of(granted));
        engine.known = Some(Known { ctx: caller.ctx.clone(), is_ai: caller.is_ai, granted });
        Ok(engine)
    }

    /// The API with these tables, by their names in it, whoever may read them.
    pub async fn engine_with(&self, live: &Arc<Shared>, names: &HashSet<String>) -> Result<Engine, Error> {
        let tables: BTreeMap<_, _> = {
            let directory = self.directory.read().unwrap();
            let table = |name: &String| {
                let unknown = || Error::new(format!("there is no table `{name}` in \"{}\"", self.schema.name));
                Ok((directory.table(name).ok_or_else(unknown)?.clone(), None))
            };
            names.iter().map(table).collect::<Result<_, Error>>()?
        };

        let needs = Needs { tables, ..Default::default() };
        Ok(self.slices.get(&needs, || self.build(live, &needs)).await?.engine)
    }

    /// What the caller may read of these tables.
    pub(super) async fn ask(&self, caller: &Caller, tables: Vec<String>) -> Result<Granted, Error> {
        grants::ask(&self.rules, caller, tables).await
    }

    /// The tables that only these grants look at.
    pub(super) fn behind(&self, granted: &Granted) -> BTreeSet<String> {
        let mut behind = self.directory.read().unwrap().behind(granted);
        behind.retain(|table| !granted.contains_key(table));
        behind
    }

    /// The tables with these names, and what is wrong with some.
    pub(super) async fn read_columns(&self, names: Vec<String>) -> Result<(Vec<Table>, Vec<Problem>), Error> {
        let found = read::read(&self.reader, &self.schema.name, self.schema.comments, &names).await?;
        let directory = self.directory.read().unwrap();
        let name_of = |table: &str| directory.get(table).map(|listed: &Listed| listed.name.clone());
        Ok(table::tables(found, &Around { schema: &self.schema.name, fixed: &self.fixed, name_of: &name_of }))
    }

    /// The name in the API of a table that changed, if it is one of these.
    pub(super) fn model_of(live: &Weak<Shared>, schema: &str, table: &str) -> Option<String> {
        let live = live.upgrade()?;
        let runtime = live.runtime()?;
        (schema == runtime.schema.name).then(|| runtime.name_of(table)).flatten()
    }

    /// The name in the API of a table.
    pub fn name_of(&self, table: &str) -> Option<String> {
        self.directory.read().unwrap().get(table).map(|listed| listed.name.clone())
    }

    /// How many tables it knows, and how many APIs it has made of them.
    pub fn sizes(&self) -> (usize, usize) {
        (self.directory.read().unwrap().len(), self.slices.len())
    }
}

fn refuse_more(most: usize, tables: usize) -> Result<(), Error> {
    if tables <= most {
        return Ok(());
    }

    let message = format!("a request can use {MOST_TABLES} tables made at runtime, this one names more");
    Err(Error::new(message).with_code(ErrorCode::BadRequest))
}
