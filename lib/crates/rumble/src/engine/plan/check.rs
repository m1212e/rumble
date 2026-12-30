//! Refuses, when the schema is built, what no statement can say: columns the
//! engine can't read, and conditions known by then that can't be written as SQL.

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use super::Result;
use super::compile::Compiler;
use crate::engine::Error;
use crate::engine::abilities::refuse_whole_enum;
use crate::engine::shared::Shared;

impl Shared {
    pub(crate) fn check_statements(&self) -> Result<(), Error> {
        for model in self.meta.models() {
            let name = &model.name;
            for column in &model.columns {
                let mut c = Compiler::new(self);
                let scope = c.scope(model.id);
                c.output(&scope, column).map_err(|e| e.in_sql(&format!("reading `{}` of `{name}`", column.name)))?;
            }

            for relation in &model.relations {
                let Some(filter) = &relation.filter else { continue };
                self.check_filter(relation.target, filter, &format!("the filter of `{name}.{}`", relation.name))?;
            }
        }

        for (model, place, filter) in self.abilities.known_filters() {
            refuse_whole_enum(&self.meta, model, filter)?;
            self.check_filter(model, filter, &format!("the ability of `{}` at {place}", self.meta.model(model).name))?;
        }

        Ok(())
    }

    fn check_filter(&self, model: ModelId, filter: &Expr, what: &str) -> Result<(), Error> {
        let mut c = Compiler::new(self);
        let scope = c.scope(model);
        c.filter(filter, &[scope]).map(drop).map_err(|e| e.in_sql(what))
    }
}
