//! Updates of many rows in one statement, which tells how many there were and
//! checks them itself.

use serde_json::Value as Json;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Value};

use super::compile::json_array;
use super::{Layout, PlanError, Result, decode, unsupported};
use crate::engine::Error;
use crate::engine::filter::models_read;
use crate::engine::session::Session;

/// The rows to update, and what to set.
pub(crate) struct MassUpdate<'a> {
    pub model: ModelId,

    /// The rows to update, those the caller may.
    pub rows: Expr,

    /// What the rows still have to match afterwards.
    pub rule: &'a Expr,

    /// The new values by field index.
    pub set: &'a [(usize, Expr)],
}

/// What a [`MassUpdate`] did.
pub(crate) struct MassUpdated {
    pub rows: u64,

    /// The key of a row that does not match the rule any more.
    pub lost: Option<Vec<Value>>,
}

impl Session {
    pub(crate) async fn update_at_once(&self, update: MassUpdate<'_>) -> Result<MassUpdated> {
        let MassUpdate { model, rows, rule, set } = update;
        let m = self.meta().model(model);

        // subqueries of a statement see the tables as they were before it
        let mut read = Default::default();
        models_read(self.meta(), model, rule, &mut read);
        if read.contains(&model) {
            return unsupported("a rule that reads the updated table again");
        }

        let mut c = self.compiler();
        let scope = c.scope(model);
        let table = c.from(&scope);
        let set = set.iter().map(|(index, value)| c.assignment(model, *index, value)).collect::<Result<Vec<_>>>()?;
        let key = m.columns.iter().filter(|column| m.primary_key.contains(&column.index));
        let key = key.map(|column| Ok((column.index, c.output(&scope, column)?))).collect::<Result<Vec<_>>>()?;
        let (columns, key): (Vec<_>, Vec<_>) = key.into_iter().unzip();

        let scopes = [scope];
        let condition = c.filter(&rows, &scopes)?;
        let still = c.unjoinable(|c| c.expr(rule, &scopes))?;
        let sql = format!(
            "WITH changed AS (UPDATE {table} SET {} WHERE {condition} RETURNING ({still}) IS TRUE AS ok, {} AS key) \
             SELECT json_build_array(count(*), (SELECT key FROM changed WHERE NOT ok LIMIT 1))::text FROM changed",
            set.join(", "),
            json_array(&key)
        );

        let (statement, params) = c.finish(sql)?;
        let text = self.one(statement, params).await?;
        let (rows, lost): (u64, Option<Json>) =
            serde_json::from_str(&text).map_err(|e| PlanError::Failed(Error::internal(e.to_string())))?;

        let layout = Layout { model, columns, mask: None, relations: vec![] };
        let lost = lost.map(|row| decode::decode_row(self.meta(), &layout, &row.to_string())).transpose()?;
        Ok(MassUpdated { rows, lost: lost.map(|row| row.key(&m.primary_key)) })
    }
}
