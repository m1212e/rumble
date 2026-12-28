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
//! What the compiler cannot express (an expression shape it does not know, a
//! column type it cannot decode) makes the plan [`Unsupported`]; the caller
//! then reads level by level instead (see `loader/read.rs`), with the same result.
//!
//! [`Unsupported`]: PlanError::Unsupported

mod children;
mod compile;
mod decode;
mod level;

use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use self::compile::{Compiler, Scope};
pub(crate) use self::compile::{Part, column_in};
use self::level::Level;
use crate::abilities::Mask;
use crate::loader::{ListArgs, Stretch};
use crate::meta::RelationMeta;
use crate::session::{Session, Transport};
use crate::{Error, filter};

/// Why a selection was not read with one statement.
#[derive(Debug)]
pub(crate) enum PlanError {
    /// The planner cannot express this read; read it level by level.
    Unsupported(String),

    Failed(Error),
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
    key: String,
    relation: RelationMeta,
    layout: Layout,

    /// Paging done after the application filters ran, because they can drop
    /// rows the database already counted.
    page: Option<Page>,
}

struct Page {
    offset: usize,
    limit: usize,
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
        self.note_reads([model]);

        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(("FALSE".into(), vec![]));
        }

        let schema = self.shared.db.schema().clone();
        let mut c = Compiler::new(&self.shared.meta, &schema);
        let scope = Scope { model, alias: table.to_string() };
        let sql = c.expr(&ability.filter, &[scope]).map_err(|e| match e {
            PlanError::Unsupported(what) => Error::new(format!("this ability can't be written as SQL: {what}")),
            PlanError::Failed(e) => e,
        })?;

        Ok((sql, c.params))
    }

    /// Deletes the rows of `model` matching `filter`, and no others; `None` for
    /// a filter the compiler can't express.
    pub(crate) fn delete_statement(
        &self,
        model: ModelId,
        filter: &Expr,
    ) -> Result<Option<toasty::sql::Statement>, Error> {
        let schema = self.shared.db.schema().clone();
        let mut c = Compiler::new(&self.shared.meta, &schema);
        let scope = c.scope(model);
        let from = c.from(&scope);

        let condition = match c.expr(filter, &[scope]) {
            Ok(condition) => condition,
            Err(PlanError::Unsupported(_)) => return Ok(None),
            Err(PlanError::Failed(e)) => return Err(e),
        };

        let statement = toasty::sql::statement(format!("DELETE FROM {from} WHERE {condition}"));
        Ok(Some(c.params.into_iter().fold(statement, |s, p| s.bind_typed(p.value, p.ty))))
    }

    /// Reads `model` with the relations `selection` asks for in one
    /// statement. See the module docs. The limit and offset count the rows
    /// before the application filters.
    pub(crate) async fn read_planned(
        &self,
        model: ModelId,
        args: &ListArgs,
        selection: &SelectionField<'_>,
        action: &str,
    ) -> Result<Stretch> {
        let ability = self.ability(model, action).await?;
        let filter = ability.narrow(args.filter.clone());
        if filter::is_never(&filter) || args.limit == Some(0) {
            return Ok(Stretch { rows: vec![], found: 0 });
        }

        let schema = self.shared.db.schema().clone();
        let mut c = Compiler::new(&self.shared.meta, &schema);
        let level = Level {
            model,
            filter,
            order: args.order.clone(),
            limit: args.limit,
            offset: args.offset,
            ability,
            selection: *selection,
            unmasked: self.shared.abilities.has_app_filter(model, action),
            scopes: vec![c.scope(model)],
        };

        let (rows_sql, layout) = Box::pin(self.level(&mut c, level, None)).await?;
        let sql = format!("SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json)::text FROM ({rows_sql}) t");
        let params = c.params;

        // outside transactions, equal statements at the same moment share
        // one round trip (see `batch`)
        let text = match &self.tx {
            None => {
                let window = (self.transport == Transport::Shared)
                    .then_some((&self.shared.runtime, crate::batch::SUBSCRIPTION_WINDOW));

                self.shared.batcher.read(&self.shared.db, sql, params, window).await?
            }
            Some(_) => crate::batch::one(&mut self.db(), &sql, params).await?,
        };

        let rows = decode::decode(&self.shared.meta, &layout, &text)?;
        let found = rows.len();
        let rows = self.app_filter_unmasked(model, action, rows).await?;
        let rows = Box::pin(self.filter_children(&layout, rows)).await?;
        Ok(Stretch { rows, found })
    }
}
