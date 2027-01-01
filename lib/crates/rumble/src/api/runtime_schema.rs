//! Tables that come and go while the app runs (feature `runtime-schema`), read
//! from a Postgres schema. PROTOTYPE.
//!
//! The derived models stay as they are. Next to them, every table of one
//! Postgres schema becomes a model, and the API is built again whenever that
//! schema changes. Who may do what with these tables is data as well: one rule
//! answers for all of them, at every request.

mod access;
mod read;

use std::sync::{Arc, Weak};
use std::time::Duration;

use toasty_core::schema::app::{FieldTy, ModelId, ModelSet};

pub use self::access::Access;
use self::read::Table;
use super::instance::Shared;
use crate::api::{BoxFuture, Ctx, Error, Grant, Outcome, PubSubBackend, Rumble, context};
use crate::engine::catalog::Catalog;
use crate::engine::meta::ModelHints;
use crate::engine::{Builder, Caller, CountConfig, Engine, ObjectConfig, QueryConfig, Rule, sql_bridge, text_rows};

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
}

impl RuntimeSchema {
    /// The tables of the Postgres schema `name`. It is looked at every five
    /// seconds.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), every: Some(Duration::from_secs(5)), listen: None, rules: None }
    }

    /// Looks for changes this often, or only on
    /// [`Rumble::refresh_schema`] and notifications with `None`.
    pub fn every(mut self, every: impl Into<Option<Duration>>) -> Self {
        self.every = every.into();
        self
    }

    /// Listens on `url` for `NOTIFY rumble_schema`, which an app sends in the
    /// transaction that changes the tables.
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

/// Builds the API again when the tables change.
pub(crate) struct Rebuild {
    pub schema: RuntimeSchema,
    pub models: ModelSet,
    pub prepare: Prepare,
    pub configure: Configure,

    /// What reads the tables, over a connection that outlives every build.
    pub reader: toasty::Db,

    /// The tables of the last build, as Postgres described them. Held while
    /// building, so that one build follows the other.
    pub last: tokio::sync::Mutex<Option<String>>,
}

/// What [`Rumble::refresh_schema`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaRefresh {
    /// The API was built again.
    pub changed: bool,

    /// The tables left out, each with the reason.
    pub skipped: Vec<String>,
}

impl Rebuild {
    /// Reads the tables and, if they changed, puts a new engine in place of the
    /// old one. After an error the old one goes on.
    pub async fn refresh(&self, live: &Arc<Shared>) -> Result<SchemaRefresh, Error> {
        let mut last = self.last.lock().await;
        let text = text_rows::one_for(&mut self.reader.clone(), read::TABLES, &self.schema.name).await?;
        if last.as_ref() == Some(&text) {
            return Ok(SchemaRefresh::default());
        }

        // what can't be built now can't be built until the tables change again
        *last = Some(text.clone());

        let (tables, skipped) = read::tables(&text, &self.fixed_tables())?;
        skipped.iter().for_each(|problem| tracing::warn!("runtime schema: {problem}"));

        let current = live.current();
        let engine = self.build(live, &tables, current.as_ref()).await?;
        live.replace(engine);
        if let Some(old) = current {
            old.retire();
        }

        Ok(SchemaRefresh { changed: true, skipped })
    }

    async fn build(&self, live: &Arc<Shared>, tables: &[Table], current: Option<&Engine>) -> Result<Engine, Error> {
        let fixed = read::fixed(&self.models);
        let catalog = Catalog {
            models: tables.iter().map(|table| table.described(&self.schema.name)).collect(),
            scalars: Default::default(),
            fixed,
            native_types: true,
        };

        let (described, hints) = catalog.build()?;
        let mut models = ModelSet::new();
        for model in &self.models {
            models.add(model.clone());
        }

        let mut all: Vec<_> = models.into_iter().chain(described).collect();
        add_back_relations(&mut all, &self.models);

        let mut models = ModelSet::new();
        all.into_iter().for_each(|model| models.add(model));

        let mut builder = (self.prepare)(models, hints).await?;
        if let Some(current) = current {
            builder.continues(current);
        }

        for table in tables {
            self.schema.implement(&mut builder, table)?;
        }

        let r = Rumble::staged(builder, live.clone());
        (self.configure)(&r)?;
        r.finish_staged()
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

/// Looks for changes until the instance is gone.
pub(crate) async fn watch(rebuild: Arc<Rebuild>, live: Weak<Shared>) {
    let changed = Arc::new(tokio::sync::Notify::new());
    if let Some(url) = rebuild.schema.listen.clone() {
        tokio::spawn(listen(url, changed.clone(), live.clone()));
    }

    loop {
        let wait = async {
            match rebuild.schema.every {
                Some(every) => tokio::time::sleep(every).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            () = wait => {}
            () = changed.notified() => {}
        }

        let Some(live) = live.upgrade() else { return };
        if let Err(e) = rebuild.refresh(&live).await {
            tracing::error!(error = %e, "the API could not be built for the changed tables, so it stays as it was");
        }
    }
}

async fn listen(url: String, changed: Arc<tokio::sync::Notify>, live: Weak<Shared>) {
    while live.strong_count() > 0 {
        let heard = changed.clone();
        let listening = async {
            let postgres = crate::pubsub::PostgresPubSub::connect(&url).await?.channel("rumble_schema");
            postgres.subscribe(Arc::new(move |_| heard.notify_one())).await?.await
        };

        if let Err(e) = listening.await {
            tracing::error!(error = %e, "listening for changed tables failed");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        // some may have changed meanwhile
        changed.notify_one();
    }
}
