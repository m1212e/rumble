//! The tables of the schema while the app runs: finds those a request needs,
//! asks what its caller may read, and has the small API for both.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelSet;

use super::build::App;
use super::directory::{self, Directory, Listed};
use super::grants::{self, Granted, TableGrant};
use super::lookup::SEARCH;
use super::names::Extent;
use super::slices::{Built, Needs, Slices};
use super::table::{self, Around, Problem, Table};
use super::taken::Taken;
use super::{Names, RuntimeSchema, read};
use crate::api::instance::Shared;
use crate::api::{BoxFuture, Error, ErrorCode};
use crate::engine::meta::ModelHints;
use crate::engine::sql_bridge::Bridge;
use crate::engine::{Builder, Caller, Engine, Known, catalog::FixedModel};

/// How many tables one request may read.
pub(super) const MOST_TABLES: usize = 50;

/// Of this many changed tables at most, the columns are looked at right away to
/// tell of those that can't be served. Of more, when they are first asked for.
const CHECKED: usize = 100;

/// Connects to the models, and what the builder has to know of them.
pub(crate) type Prepare = Arc<dyn Fn(ModelSet, ModelHints) -> BoxFuture<Result<Builder, Error>> + Send + Sync>;

pub(crate) struct Runtime {
    pub schema: RuntimeSchema,
    pub(super) models: ModelSet,

    /// The same, by their tables.
    pub(super) fixed: Vec<FixedModel>,
    pub(super) prepare: Prepare,

    /// What reads the tables.
    pub(super) reader: toasty::Db,

    /// What reads the rights, if the rule has them from a table.
    stored: Option<toasty::Db>,
    pub(super) directory: RwLock<Directory>,

    /// There once the API without tables made at runtime is built.
    pub(super) app: OnceLock<App>,

    /// Held while the directory is brought up to date, so that an older look at
    /// the tables never takes the place of a newer one.
    refreshing: tokio::sync::Mutex<()>,

    /// What the log has of the tables that are left out, as every look finds them.
    told: Mutex<HashSet<String>>,
    slices: Slices,
}

/// What [`Rumble::refresh_tables`](crate::Rumble::refresh_tables) found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaRefresh {
    /// Some tables came, went or changed.
    pub changed: bool,

    /// What the API leaves out, tables or references of them, each with the
    /// reason. Which names your own API needs is known from the first request or
    /// [`build`](crate::Rumble::build) on.
    pub skipped: Vec<String>,
}

impl Runtime {
    /// Connects to the tables with `driver`, besides what `prepare` does for the API.
    pub async fn connect(
        schema: RuntimeSchema,
        models: ModelSet,
        prepare: Prepare,
        driver: impl Driver + Clone,
    ) -> Result<Self, Error> {
        let stored = match &schema.rule.table {
            Some(table) => {
                table.check(&schema.name)?;
                Some(table.connect(&models, driver.clone()).await?)
            }
            None => None,
        };

        let mut reader = toasty::Db::builder();
        let reader = reader.models(ModelSet::new()).max_pool_size(2).build(Bridge(driver)).await?;
        let fixed = read::fixed(&models);
        Ok(Self {
            directory: RwLock::new(Directory::new(&schema.name, Taken::by_models(&fixed))),
            fixed,
            models,
            prepare,
            reader,
            stored,
            app: OnceLock::new(),
            refreshing: Default::default(),
            told: Default::default(),
            slices: Slices::new(schema.keep),
            schema,
        })
    }

    /// Finds the tables. What it returns is for the app to set its API up.
    pub async fn start(&self) -> Result<Builder, Error> {
        let builder = self.prepared(&[]).await?;
        self.refresh(None).await?;
        Ok(builder)
    }

    /// Looks for changes of the tables with these `names`, or of all, and forgets
    /// what was built of those that changed.
    pub async fn refresh(&self, names: Option<&[String]>) -> Result<SchemaRefresh, Error> {
        let _turn = self.refreshing.lock().await;
        let read = directory::read(&self.reader, &self.schema.name, names).await?;
        let changes = self.directory.write().unwrap().update(read, names);
        self.slices.forget(&changes.tables);

        let mut skipped = changes.skipped;
        if (1..=CHECKED).contains(&changes.tables.len()) {
            skipped.extend(self.problems(&changes.tables).await?);
        }

        self.tell(&skipped);
        if names.is_none() {
            // what comes back after it was gone is news
            self.told.lock().unwrap().retain(|problem| skipped.contains(problem));
        }

        Ok(SchemaRefresh { changed: !changes.tables.is_empty(), skipped })
    }

    /// Logs what the API leaves out, once.
    pub(super) fn tell(&self, skipped: &[String]) {
        let mut told = self.told.lock().unwrap();
        let new = skipped.iter().filter(|problem| told.insert((*problem).clone()));
        new.for_each(|problem| tracing::warn!("runtime schema: {problem}"));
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

    /// Whether a request with these names has another answer than that of the app's own
    /// API.
    #[cfg(feature = "tower")]
    pub fn concerns(&self, names: &Names) -> bool {
        names.searches > 1
            || !self.directory.read().unwrap().named(&names.all).tables.is_empty()
            || !self.may_be_entities(names, &Granted::new()).is_empty()
    }

    /// The API with the tables that a request with these `names` needs and its
    /// caller may read; `None` when there are none, as if they did not exist.
    pub async fn engine(&self, live: &Arc<Shared>, names: &Names, caller: &Caller) -> Result<Option<Engine>, Error> {
        if names.searches > 1 {
            // each may have the rule look at thousands
            return Err(Error::bad_request(format!("`{SEARCH}` can be asked once in a request")));
        }

        let named = self.directory.read().unwrap().named(&names.all);
        let granted = self.ask_around(caller, named.tables, names.extent).await?;
        let entities = self.described(names, &granted, caller).await?;
        if granted.is_empty() && entities.is_empty() {
            return Ok(None);
        }

        refuse_more(MOST_TABLES, granted.len())?;
        let mut fields = named.fields;
        fields.extend(self.app.get().into_iter().flat_map(|app| app.outline.named(names)));
        if names.extent == Extent::Whole {
            // it has them all
            fields.clear();
        }

        let needs = Needs { entities, extent: names.extent, fields, ..Needs::default() };
        self.engine_for(live, granted, needs, caller).await
    }

    /// The API for a caller with these rights, which are those of the next request, and
    /// what it `needs` besides the tables; `None` when it has neither tables nor entities.
    pub(super) async fn engine_for(
        &self,
        live: &Arc<Shared>,
        mut granted: Granted,
        mut needs: Needs,
        caller: &Caller,
    ) -> Result<Option<Engine>, Error> {
        for is_last in [false, true] {
            let shown = |grants| (needs.extent != Extent::Named).then(|| grants::shown(grants)).flatten();
            needs.tables = granted.iter().map(|(table, grants)| (table.clone(), shown(grants))).collect();
            needs.behind = self.behind(&granted);
            if granted.is_empty() && needs.entities.is_empty() {
                break;
            }

            let Built { mut engine, rights } = match self.slices.get(&needs, || self.build(live, &needs)).await {
                Ok(built) => built,
                Err(e) if is_last => return Err(e),
                Err(_) => {
                    // it may just have found out that it can't have some of them
                    granted.retain(|table, _| self.is_usable(table));
                    continue;
                }
            };

            let granted = Arc::new(rights.of(&granted));
            engine.known = Some(Known { ctx: caller.ctx.clone(), is_ai: caller.is_ai, granted });
            return Ok(Some(engine));
        }

        Ok(None)
    }

    fn is_usable(&self, table: &str) -> bool {
        self.name_of(table).is_some_and(|name| self.directory.read().unwrap().table(&name).is_some())
    }

    /// What is wrong with a grant, for an app that is about to store it.
    pub async fn check(&self, live: &Arc<Shared>, grant: TableGrant) -> Result<(), Error> {
        let unknown = || Error::bad_request(format!("there is no table \"{}\"", grant.table));
        if !self.is_usable(&grant.table) {
            return Err(unknown());
        }

        let granted = Granted::from([(grant.table.clone(), vec![grant.clone()])]);
        let tables = BTreeMap::from([(grant.table.clone(), None)]);
        let needs = Needs { tables, behind: self.behind(&granted), ..Default::default() };
        let built = self.slices.get(&needs, || self.build(live, &needs)).await?;
        let wrong = built.rights.problem(&grant);
        wrong.map_or(Ok(()), |e| Err(Error::bad_request(format!("the grant {}", e.message()))))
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

        let needs = Needs { tables, extent: Extent::Whole, ..Default::default() };
        Ok(self.slices.get(&needs, || self.build(live, &needs)).await?.engine)
    }

    /// What the caller may read of these tables.
    pub(super) async fn ask(&self, caller: &Caller, tables: Vec<String>) -> Result<Granted, Error> {
        grants::ask(&self.schema.rule, self.stored.as_ref(), caller, tables).await
    }

    /// What the caller may read of these tables, and of those that their rows show.
    async fn ask_around(&self, caller: &Caller, tables: BTreeSet<String>, extent: Extent) -> Result<Granted, Error> {
        let Extent::Related(levels) = extent else {
            return self.ask(caller, tables.into_iter().collect()).await;
        };

        let around = |tables| self.directory.read().unwrap().with_targets(tables, levels, MOST_TABLES);
        let asked = around(tables.clone());
        let mut granted = self.ask(caller, asked.into_iter().collect()).await?;

        // one without a grant must not show by where it leads
        let readable = around(tables.into_iter().filter(|table| granted.contains_key(table)).collect());
        granted.retain(|table, _| readable.contains(table));
        Ok(granted)
    }

    /// The tables that only these grants look at.
    pub(super) fn behind(&self, granted: &Granted) -> BTreeSet<String> {
        let mut behind = self.directory.read().unwrap().behind(granted);
        behind.retain(|table| !granted.contains_key(table));
        behind
    }

    /// The tables with these names, and what is wrong with some.
    pub(super) async fn read_columns(&self, names: Vec<String>) -> Result<(Vec<Table>, Vec<Problem>), Error> {
        let found = read::read(&self.reader, &self.schema.name, &names).await?;
        let directory = self.directory.read().unwrap();
        let name_of = |table: &str| directory.get(table).map(|listed: &Listed| listed.name.clone());
        Ok(table::tables(found, &Around { schema: &self.schema.name, fixed: &self.fixed, name_of: &name_of }))
    }

    /// The name in the API of a table that changed, if it is one of these.
    pub(super) fn model_of(live: &Weak<Shared>, schema: &str, table: &str) -> Option<String> {
        let live = live.upgrade()?;
        let runtime = live.runtime().ok()?;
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

pub(super) fn refuse_more(most: usize, tables: usize) -> Result<(), Error> {
    if tables <= most {
        return Ok(());
    }

    let message = format!("a request can use {MOST_TABLES} types made at runtime, this one names more");
    Err(Error::new(message).with_code(ErrorCode::BadRequest))
}
