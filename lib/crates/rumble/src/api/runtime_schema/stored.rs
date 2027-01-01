//! Where the app keeps the rights on tables made at runtime. Whoever could read them
//! over the API would learn what there is, and a table in the runtime schema is one
//! that people get grants for. So rumble doesn't start when one of them is open.

use toasty::schema::Model;
use toasty_core::schema::app::ModelSet;

use super::outline::model_of;
use super::read;
use crate::api::Error;
use crate::engine::catalog::FixedModel;
use crate::engine::{Builder, Output};

/// The tables with the rights, as `public.rights`.
#[derive(Clone, Default)]
pub(super) struct Stored {
    /// `None` until the app says it; empty when they are only in its code.
    tables: Option<Vec<String>>,
}

impl Stored {
    pub fn in_code(&mut self) {
        self.tables.get_or_insert_default();
    }

    pub fn add<M: Model>(&mut self) {
        let mut model = ModelSet::new();
        model.add(M::schema());
        let tables = read::fixed(&model).into_iter().map(|model| model.name);
        self.tables.get_or_insert_default().extend(tables);
    }

    /// Refuses a runtime schema that has them, or an app that doesn't say where they
    /// are.
    pub fn check(&self, schema: &str) -> Result<(), Error> {
        let Some(tables) = &self.tables else {
            return Err(Error::new(format!(
                "say where the rights of the runtime schema \"{schema}\" are kept, so that rumble can check that the API \
                 doesn't show them: `.rights_in::<Right>()` with the model of their table, or `.rights_in_code()`"
            )));
        };

        let is_inside = |table: &&String| table.split_once('.').is_some_and(|(of, _)| of == schema);
        match tables.iter().find(is_inside) {
            Some(table) => Err(Error::new(format!(
                "\"{table}\" has the rights of the runtime schema \"{schema}\" and is in it, where people could get to \
                 read it: move it to another schema"
            ))),
            None => Ok(()),
        }
    }

    /// Refuses an API that has them. `fixed` are the models of the app.
    pub fn check_api(&self, builder: &Builder, fixed: &[FixedModel]) -> Result<(), Error> {
        let schema = &builder.schema;
        let fields = schema.objects.iter().flat_map(|object| &object.fields);
        let fields = fields.chain(&schema.query_fields).chain(&schema.mutation_fields).map(|f| (&f.name, &f.output));
        let fields = fields.chain(schema.subscription_fields.iter().map(|field| (&field.name, &field.output)));
        let shown = |(name, output): (&String, &Output)| Some((model_of(output)?, format!("the field `{name}`")));

        let mut all: Vec<_> = fields.filter_map(shown).collect();
        all.extend(schema.objects.iter().map(|object| (object.model, "`implement_object`".to_owned())));
        all.extend(schema.queries.iter().map(|query| (query.model, "`implement_query`".to_owned())));
        all.extend(schema.counts.iter().map(|count| (count.model, "a count".to_owned())));

        for table in self.tables.iter().flatten() {
            let models = fixed.iter().filter(|model| model.name == *table);
            for model in models {
                if let Some((_, by)) = all.iter().find(|(shown, _)| *shown == model.id) {
                    return Err(Error::new(format!(
                        "\"{table}\" has the rights of the runtime schema, and {by} shows it in the API: leave it out"
                    )));
                }
            }
        }

        Ok(())
    }
}
