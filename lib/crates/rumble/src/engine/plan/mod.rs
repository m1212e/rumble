//! Reads a whole GraphQL selection with one SQL statement.
//!
//! The root resolver of a query walks its selection and compiles it into a
//! single Postgres query: every relation becomes a correlated subquery that
//! aggregates its rows with `json_agg`, so rows, relations and relations of
//! relations come back as one JSON document, in one round trip. Abilities
//! stay in the database: the ability filter of each level is part of its
//! `WHERE`, columns only some rows may show come back as `NULL` on the other
//! rows, and limits, offsets and order apply per parent inside the
//! subqueries.
//!
//! What one statement can't do (an application filter on the table between two
//! others) makes the plan [`Unsupported`]; the caller then reads level by level
//! instead (see `loader/read.rs`), with the same result. A condition that can't
//! be written as SQL is an error there, or when the schema is built.
//!
//! [`Unsupported`]: PlanError::Unsupported

mod check;
mod children;
mod compile;
mod decode;
mod flat;
mod level;
mod mass_update;
mod related;

use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;

use self::compile::Scope;
pub(crate) use self::compile::{Part, column_in};
pub(crate) use self::flat::{MostEach, Select};
use self::level::{Level, json_list};
pub(crate) use self::mass_update::MassUpdate;
use crate::engine::abilities::Mask;
use crate::engine::batch::Read;
use crate::engine::heavy::Text;
use crate::engine::loader::{ListArgs, Row};
use crate::engine::meta::RelationMeta;
use crate::engine::session::{Session, Transport};
use crate::engine::{Error, filter};

/// Why a selection was not read with one statement.
#[derive(Debug)]
pub(crate) enum PlanError {
    /// This is not one statement: read it level by level.
    Unsupported(String),

    Failed(Error),
}

impl PlanError {
    /// The error of a statement that nothing else can run. `what` can't be
    /// written as SQL.
    pub(crate) fn in_sql(self, what: &str) -> Error {
        match self {
            Self::Unsupported(why) => Error::new(format!("{what} can't be written as SQL: {why}")),
            Self::Failed(e) => e,
        }
    }
}

impl From<Error> for PlanError {
    fn from(e: Error) -> Self {
        PlanError::Failed(e)
    }
}

fn unsupported<T>(what: impl Into<String>) -> Result<T, PlanError> {
    Err(PlanError::Unsupported(what.into()))
}

type Result<T, E = PlanError> = std::result::Result<T, E>;

/// How one level's rows are laid out in its JSON arrays.
struct Layout {
    model: ModelId,

    /// Field index of each column, in array order.
    columns: Vec<usize>,

    /// The column mask, when some columns show on some rows only.
    mask: Option<Arc<Mask>>,

    relations: Vec<Child>,
}

struct Child {
    /// Where the rows have the related ones, see [`Row::related`].
    key: String,

    relation: RelationMeta,
    layout: Layout,
}

impl Session {
    /// The caller's `action` ability on `model` as a SQL condition, for the
    /// host's own queries: the row's columns read `<table>."column"`, values
    /// are `$1`, `$2`, ... parameters. Column masks and application
    /// filters are not part of it.
    pub async fn ability_sql(
        &self,
        model: ModelId,
        action: &str,
        table: &str,
    ) -> Result<(String, Vec<TypedValue>), Error> {
        self.keep_current().await?;
        self.note_reads([model]);

        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(("FALSE".into(), vec![]));
        }

        let mut c = self.compiler();
        let scope = Scope { model, alias: table.to_string() };
        let sql = c.expr(&ability.filter, &[scope]).map_err(|e| e.in_sql("this ability"))?;

        Ok((sql, c.params))
    }

    /// Reads `model` with the relations `selection` asks for in one
    /// statement. See the module docs.
    pub(crate) async fn read_planned(
        &self,
        model: ModelId,
        args: &ListArgs,
        selection: &SelectionField<'_>,
        action: &str,
    ) -> Result<Vec<Row>> {
        let ability = self.ability(model, action).await?;
        let filter = ability.narrow(args.filter.clone());
        if filter::is_never(&filter) || args.limit == Some(0) {
            return Ok(vec![]);
        }

        let mut c = self.compiler();
        let level = Level {
            model,
            filter,
            order: args.order.clone(),
            limit: args.limit,
            offset: args.offset,
            ability,
            selection: *selection,
            unmasked: self.shared.filters_reads(model, action),
            scopes: vec![c.scope(model)],
        };

        let (rows_sql, layout) = Box::pin(self.level(&mut c, level, None)).await?;
        let (statement, params) = c.finish(self.answer.bound(json_list(&rows_sql)))?;

        let text = self.one(statement, params).await?;
        self.answer.count_bound(&text)?;
        let rows = decode::decode(&self.shared.meta, &layout, &text)?;
        let rows = self.app_filter_unmasked(model, action, rows).await?;
        Ok(Box::pin(self.filter_children(&layout, rows)).await?)
    }

    /// Runs a statement returning one row with one text column. Outside
    /// transactions, equal ones at the same moment share one round trip (see
    /// [`crate::engine::batch`]).
    async fn one(&self, statement: Text, params: Vec<TypedValue>) -> std::result::Result<String, Error> {
        match &self.shared.batcher {
            Some(batcher) if self.tx.is_none() => {
                let read = Read { statement, items: None };
                batcher.read(&self.shared, read, params, self.transport == Transport::Shared).await
            }
            _ => crate::engine::text_rows::only(self.texts(&statement, params).await?),
        }
    }
}
