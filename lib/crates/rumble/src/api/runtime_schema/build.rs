//! Builds one small API: the models of the app, and the few tables it is for.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use toasty_core::schema::app::{FieldId, FieldTy, Model, ModelId, ModelSet};

use super::names::Extent;
use super::outline::{self, Outline};
use super::rights::Rights;
use super::runtime::Runtime;
use super::slices::{Built, Needs};
use super::table::{Table, back_names};
use super::taken::Taken;
use super::{entity_types, hide, lookup, read, watch};
use crate::api::instance::Shared;
use crate::api::{BoxFuture, Error};
use crate::engine::abilities::Registry;
use crate::engine::catalog::Catalog;
use crate::engine::graphql::{is_internal, upper_first};
use crate::engine::meta::ModelHints;
use crate::engine::{
    Builder, Caller, CountConfig, Engine, JointGrants, JointRule, ObjectConfig, QueryConfig, SchemaConfig, overdue,
};

/// What the app set up, for the APIs with tables made at runtime: they have it as
/// well.
pub(super) struct App {
    schema: SchemaConfig,
    abilities: Registry,
    pub outline: Outline,
}

impl App {
    fn of(builder: &Builder) -> Result<Self, Error> {
        let (schema, abilities) = (builder.schema.clone(), builder.abilities.clone());
        Ok(Self { schema, abilities, outline: Outline::of(builder)? })
    }
}

impl Runtime {
    /// The API without tables made at runtime, as the app set it up in `builder`.
    /// Comes before those with some.
    pub fn base(&self, mut builder: Builder, live: &Arc<Shared>) -> Result<Engine, Error> {
        if let Some(table) = &self.schema.rule.table {
            table.check_api(&builder, &self.fixed)?;
        }

        lookup::add(&mut builder, &Arc::downgrade(live));
        let _ = self.app.set(App::of(&builder)?);

        let of = Arc::downgrade(live);
        builder.other_tables = Some(Arc::new(move |schema, table| Self::model_of(&of, schema, table)));
        builder.run_apart = Some(overdue::with_driver(self.reader.clone()));
        let runtime = builder.runtime.clone();
        let engine = builder.finish()?;

        let taken = Taken::of(&engine, &self.fixed)?;
        self.tell(&self.directory.write().unwrap().leave_to_app(taken));
        if let Some(changes) = engine.changes_of_runtime_tables() {
            runtime.spawn(watch::hear(Arc::downgrade(live), changes));
        }

        Ok(engine)
    }

    /// The API that `needs` says.
    pub(super) async fn build(&self, live: &Arc<Shared>, needs: &Needs) -> Result<Built, Error> {
        let names = needs.tables.keys().chain(&needs.behind);
        let (mut tables, problems) = self.read_columns(names.clone().cloned().collect()).await?;
        let left_out: Vec<_> = names.filter(|name| !tables.iter().any(|table| table.name == **name)).cloned().collect();
        if !left_out.is_empty() {
            self.tell(&problems.into_iter().map(|problem| problem.what).collect::<Vec<_>>());
            self.directory.write().unwrap().leave_out(left_out);
            return Err(Error::internal("a table made at runtime has a column that the API can't have"));
        }

        // a document gets null for a column without a grant
        let has_hidden = needs.extent == Extent::Named;
        if !has_hidden {
            hide::hide(&mut tables, &hidden_by(needs));
        }

        let gone = || Error::internal("the API is not built yet");
        let (app, base) = (self.app.get().ok_or_else(gone)?, live.current().ok_or_else(gone)?);
        let mut builder = self.prepared(&tables).await?;
        self.put_beside(&mut builder, &base);
        builder.schema = app.schema.clone();
        builder.schema.has_secrets = has_hidden;
        builder.abilities = app.abilities.clone();

        let readable: Vec<&Table> = tables.iter().filter(|table| needs.tables.contains_key(&table.name)).collect();
        for table in &readable {
            implement(&mut builder, table)?;
        }

        let rights = Arc::new(rights(&builder, &tables, needs)?);
        let models = rights.models().collect();
        builder.abilities.joint(models, "read", self.joint_rule(live, needs, rights.clone()));

        let levels = match needs.extent {
            Extent::Named => Some(0),
            Extent::Related(levels) => Some(levels),
            Extent::Whole => None,
        };

        if let Some(levels) = levels {
            let meta = builder.meta().clone();
            outline::keep(&mut builder.schema, &meta, &rights.models().collect(), &needs.fields, levels);
        }

        if let Some(app) = &self.schema.entities {
            entity_types::implement(&mut builder, &needs.entities, app);
        }

        Ok(Built { engine: builder.finish()?, rights })
    }

    /// A builder that has the models and these tables, and nothing set up.
    pub(super) async fn prepared(&self, tables: &[Table]) -> Result<Builder, Error> {
        let (models, hints) = self.describe(tables)?;
        (self.prepare)(models, hints).await
    }

    /// Puts it next to the `base` of the instance, which does what it takes only one
    /// engine for.
    fn put_beside(&self, builder: &mut Builder, base: &Engine) {
        builder.beside(base);
        builder.run_apart = Some(overdue::with_driver(self.reader.clone()));
        builder.change_feed = None;
        builder.missing_index_warnings = false;
        // the base told of what is wrong with the models
        builder.warn = Arc::new(|message| tracing::debug!("{message}"));
    }

    /// Asks the rule of the app for the tables of an API, again for every result
    /// of a subscription.
    fn joint_rule(&self, live: &Arc<Shared>, needs: &Needs, rights: Arc<Rights>) -> JointRule {
        // the instance has the API that has this
        let (live, needs) = (Arc::downgrade(live), Arc::new(needs.clone()));
        let ask = move |caller: Caller| -> BoxFuture<Result<Arc<JointGrants>, Error>> {
            let (live, needs, rights) = (live.clone(), needs.clone(), rights.clone());
            Box::pin(async move { Ok(Arc::new(granted(&live, &needs, &rights, &caller).await?)) })
        };

        JointRule { place: format!("the rule of the schema \"{}\"", self.schema.name).into(), ask: Arc::new(ask) }
    }

    fn describe(&self, tables: &[Table]) -> Result<(ModelSet, ModelHints), Error> {
        let catalog = Catalog {
            models: tables.iter().map(|table| table.described(&self.schema.name)).collect(),
            scalars: Default::default(),
            fixed: self.fixed.clone(),
            native_types: true,
        };

        let (described, mut hints) = catalog.build()?;
        let mut all: Vec<_> = (&self.models).into_iter().cloned().chain(described).collect();
        add_back_relations(&mut all, &self.models, &mut hints);

        let mut models = ModelSet::new();
        all.into_iter().for_each(|model| models.add(model));
        Ok((models, hints))
    }
}

/// What the rule grants by now. One that looks at a table which this API lacks
/// can't be enforced here.
async fn granted(live: &Weak<Shared>, needs: &Needs, rights: &Rights, caller: &Caller) -> Result<JointGrants, Error> {
    let gone = || Error::internal("the instance is gone");
    let live = live.upgrade().ok_or_else(gone)?;
    let runtime = live.runtime()?;
    let granted = runtime.ask(caller, rights.tables()).await?;
    let has = |table: &String| needs.behind.contains(table) || needs.tables.contains_key(table);
    if !runtime.behind(&granted).iter().all(has) {
        return Err(Error::schema_changed());
    }

    Ok(rights.of(&granted))
}

/// The columns an open API shows, of the tables that don't show all.
fn hidden_by(needs: &Needs) -> HashMap<String, std::collections::BTreeSet<String>> {
    let some = needs.tables.iter().filter_map(|(table, shown)| Some((table.clone(), shown.clone()?)));
    some.chain(needs.behind.iter().map(|table| (table.clone(), Default::default()))).collect()
}

/// Registers what the API has of a table.
fn implement(b: &mut Builder, table: &Table) -> Result<(), Error> {
    let model = b.model(&table.model)?;
    b.schema.objects.push(ObjectConfig::new(model, upper_first(&table.model)));
    b.schema.queries.push(QueryConfig {
        // the English plural of a name someone typed is rarely a word
        list_name: Some(table.model.clone()),
        single_name: Some(format!("{}ByKey", table.model)),
        ..QueryConfig::new(model)
    });

    b.schema.counts.push(CountConfig { name: Some(format!("{}Count", table.model)), ..CountConfig::new(model) });
    Ok(())
}

fn rights(b: &Builder, tables: &[Table], needs: &Needs) -> Result<Rights, Error> {
    let models = tables.iter().map(|table| Ok((b.model(&table.model)?, table.name.clone())));
    let models = models.collect::<Result<_, Error>>()?;
    Ok(Rights::new(b.meta().clone(), b.app_schema(), models, |table| needs.tables.contains_key(table)))
}

/// Lets a derived model lead to the rows of described ones that reference it.
fn add_back_relations(models: &mut [Model], fixed: &ModelSet, hints: &mut ModelHints) {
    for (target, pair, name) in references(models, fixed) {
        let source = hints.names.get(&pair.model).cloned().unwrap_or_default();
        let Some(model) = models.iter_mut().find(|model| model.id() == target) else { continue };
        let root = model.as_root_mut_unwrap();
        let taken: HashSet<&str> = root.fields.iter().filter_map(|field| field.name.app.as_deref()).collect();

        // a hidden reference takes its name as any other
        let shown = name.trim_start_matches("__");
        let free = |name: &String| {
            ![name.clone(), format!("__{name}")].iter().any(|name| taken.contains(&**name))
                && !taken.iter().any(|taken| crate::engine::graphql::camel_case(taken) == *name)
        };
        let Some(back) = back_names(&source, shown).into_iter().find(free) else { continue };
        let back = if is_internal(&name) { format!("__{back}") } else { back };

        let id = root.id.field(root.fields.len());
        hints.kept_names.insert(id);
        root.fields.push(read::back_relation(id, pair, &back));
        for model in models.iter_mut().filter(|model| model.id() == pair.model) {
            if let FieldTy::BelongsTo(relation) = &mut model.as_root_mut_unwrap().fields[pair.index].ty {
                relation.pair = Some(id);
            }
        }
    }
}

/// The references from described models to derived ones: where they lead, and the
/// field and its name.
fn references(models: &[Model], fixed: &ModelSet) -> Vec<(ModelId, FieldId, String)> {
    let described = models.iter().filter(|model| !fixed.contains(model.id())).filter_map(|model| model.as_root());
    let fields = described.flat_map(|root| &root.fields);
    let references = fields.filter_map(|field| match &field.ty {
        FieldTy::BelongsTo(relation) if fixed.contains(relation.target) => {
            Some((relation.target, field.id, field.name.app.clone()?))
        }
        _ => None,
    });

    references.collect()
}
