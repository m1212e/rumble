//! Where the app keeps the rights on tables made at runtime, and how its rule reads
//! them. If everyone could do so over the API, they would learn what there is or give
//! themselves rights, and a table in the runtime schema is one that people get grants for.
//! So rumble doesn't start when it is open.

use std::marker::PhantomData;

use toasty::Db;
use toasty::schema::Model;
use toasty::stmt::{Expr, List, Query};
use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelSet;

use super::outline::model_of;
use super::read;
use crate::api::Error;
use crate::engine::catalog::FixedModel;
use crate::engine::{Builder, Output};

/// How many connections read them. Every request with a table made at runtime does,
/// so they have their own, and never wait for one that a request holds.
const CONNECTIONS: usize = 4;

/// The app's table of rights, for the rule of a [`RuntimeSchema`](super::RuntimeSchema).
/// It is the third argument of the rule, and reads nothing but this model.
///
/// ```ignore
/// async fn rights(me: Arc<Me>, tables: RuntimeTables, stored: Stored<Right>) -> Result<Vec<TableGrant>, Error> {
///     let of_tables = Right::fields().table_name().in_list(tables.names().to_vec());
///     let own = stored.filter(of_tables.and(Right::fields().user_id().eq(me.user_id))).await?;
///     Ok(own.into_iter().map(Right::grant).collect())
/// }
/// ```
pub struct Stored<M> {
    db: Db,
    model: PhantomData<fn() -> M>,
}

impl<M> Clone for Stored<M> {
    fn clone(&self) -> Self {
        Self { db: self.db.clone(), model: PhantomData }
    }
}

impl<M: Model> Stored<M> {
    pub(super) fn new(db: Db) -> Self {
        Self { db, model: PhantomData }
    }

    /// The rows that match, all of them.
    pub async fn filter(&self, condition: Expr<bool>) -> Result<Vec<M>, Error> {
        Ok(Query::<List<M>>::all().filter(condition).exec(&mut self.db.clone()).await?)
    }
}

/// The table of a [`Stored`].
#[derive(Clone)]
pub(super) struct RightsTable {
    /// As `public.rights`.
    name: String,
    register: fn(&mut ModelSet),
}

impl RightsTable {
    pub fn of<M: Model>() -> Self {
        let mut model = ModelSet::new();
        model.add(M::schema());
        let name = read::fixed(&model).into_iter().map(|model| model.name).next();
        Self { name: name.unwrap_or_default(), register: M::register }
    }

    /// Connects to it. The app's `models` are there as well, as the rights may be related
    /// to some.
    pub async fn connect(&self, models: &ModelSet, driver: impl Driver) -> Result<Db, Error> {
        let mut all = ModelSet::new();
        models.into_iter().cloned().for_each(|model| all.add(model));
        (self.register)(&mut all);
        Ok(Db::builder().models(all).max_pool_size(CONNECTIONS).build(driver).await?)
    }

    /// Refuses one in the runtime schema.
    pub fn check(&self, schema: &str) -> Result<(), Error> {
        if self.name.split_once('.').is_none_or(|(of, _)| of != schema) {
            return Ok(());
        }

        Err(Error::new(format!(
            "\"{}\" has the rights of the runtime schema \"{schema}\" and is in it, where people could get to read it: \
             move it to another schema",
            self.name
        )))
    }

    /// Refuses an API that has it for everyone. One where people manage the rights has it
    /// as well, with abilities that say who may. `fixed` are the models of the app.
    pub fn check_api(&self, builder: &Builder, fixed: &[FixedModel]) -> Result<(), Error> {
        let schema = &builder.schema;
        let fields = schema.objects.iter().flat_map(|object| &object.fields);
        let fields = fields.chain(&schema.query_fields).chain(&schema.mutation_fields).map(|f| (&f.name, &f.output));
        let fields = fields.chain(schema.subscription_fields.iter().map(|field| (&field.name, &field.output)));
        let shown = |(name, output): (&String, &Output)| Some((model_of(output)?, format!("the field `{name}`")));

        let mut all: Vec<_> = fields.filter_map(shown).collect();
        all.extend(schema.queries.iter().map(|query| (query.model, "`implement_query`".to_owned())));
        all.extend(schema.counts.iter().map(|count| (count.model, "a count".to_owned())));
        all.extend(schema.objects.iter().map(|object| (object.model, "`implement_object`".to_owned())));

        let models = fixed.iter().filter(|model| model.name == self.name);
        for model in models.filter(|model| builder.abilities.is_open(model.id)) {
            if let Some((_, by)) = all.iter().find(|(shown, _)| *shown == model.id) {
                return Err(Error::new(format!(
                    "\"{}\" has the rights of the runtime schema. {by} shows it in the API, and one of its abilities \
                     is for everyone: say who may with `when`, or leave it out",
                    self.name
                )));
            }
        }

        Ok(())
    }
}
