//! Application filters: code of the host that judges the rows a statement
//! found.

use std::collections::HashSet;

use toasty_core::schema::app::ModelId;
use tracing::Instrument;

use super::Row;
use crate::engine::Error;
use crate::engine::abilities::FilterRows;
use crate::engine::session::Session;

impl Session {
    /// Runs the application filters of `model`, judging the rows before their
    /// columns are masked (as the level by level read does).
    pub(crate) async fn app_filter_unmasked(
        &self,
        model: ModelId,
        action: &str,
        rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        let keep = self.kept(model, action, &rows).await?;
        Ok(rows.into_iter().zip(keep).filter_map(|(r, k)| k.then_some(r)).collect())
    }

    /// Which of `rows` all application filters of `model` keep.
    pub(crate) async fn kept(&self, model: ModelId, action: &str, rows: &[Row]) -> Result<Vec<bool>, Error> {
        if !self.shared.filters_reads(model, action) {
            return Ok(vec![true; rows.len()]);
        }

        self.mark_context_dependent();

        let actions = self.shared.read_actions(action);
        let span = crate::engine::telemetry::span!(
            "rumble.filters.apply",
            rumble.table = self.meta().model(model).name.as_str(),
            rumble.action = actions[0],
            rumble.filters.total = rows.len(),
            rumble.filters.allowed = tracing::field::Empty,
        );

        let registered = |action: &&str| self.shared.abilities.app_filters.get(&(model, (*action).to_owned()));
        let filters = actions.iter().filter_map(registered).flatten();
        let unmasked = rows.iter().map(|row| Row { hidden: None, ..row.clone() });
        let input = FilterRows { rows: unmasked.collect(), meta: self.shared.meta.clone() };
        let asked = futures_util::future::join_all(filters.map(|filter| filter(self.caller(), input.clone())));

        let mut keep = vec![true; rows.len()];
        for answer in asked.instrument(span.clone()).await {
            let kept = answer.inspect_err(|e| crate::engine::telemetry::fail(&span, e.message()))?;
            let kept: HashSet<usize> = kept.into_iter().collect();
            for (i, keep) in keep.iter_mut().enumerate() {
                *keep &= kept.contains(&i);
            }
        }

        span.record("rumble.filters.allowed", keep.iter().filter(|k| **k).count());
        Ok(keep)
    }
}
