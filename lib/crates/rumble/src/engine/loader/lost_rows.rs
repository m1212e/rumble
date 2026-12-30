//! Updates that take a row out of the rule that allowed them, like publishing a
//! post that its author may change only as a draft. They fail, and the log says
//! which rule and condition it was.

use std::collections::BTreeSet;

use toasty_core::stmt::{Expr, Value};

use super::write::{Allowed, NewValues, keys_of};
use super::{key_chunks, key_filter};
use crate::engine::Error;
use crate::engine::abilities::Placed;
use crate::engine::filter::{self, fields_read};
use crate::engine::meta::ModelMeta;
use crate::engine::session::Session;

/// A row an update took out of the rules, as it was before the update was taken
/// back.
pub(super) struct Lost {
    /// `None` when it was a filter of the app that dropped the row.
    key: Option<Vec<Value>>,

    /// The columns the update set, for the message.
    columns: String,

    /// The rules the row didn't match any more.
    rules: Vec<Placed<Failing>>,
}

struct Failing {
    filter: Expr,

    /// The fields its failing conditions are about.
    fields: BTreeSet<String>,
}

impl Session {
    /// The error of an update after which one of the rows with these `keys` is
    /// none the caller may update. Keeps what the log should say about it.
    pub(super) async fn refuse_lost(&self, write: &Allowed, values: &NewValues, keys: &[Vec<Value>]) -> Error {
        let (m, action) = (&write.model, &write.action);
        let set = values.assignments.iter().filter_map(|(index, _)| m.column_by_index(*index));
        let columns = listed(set.map(|column| column.name.clone()).collect());

        if self.shared.warnings.is_new(format!("lost {action} {} {columns}", m.name)) {
            match self.failing_rules(write, keys, columns).await {
                Ok(lost) => *write.lost.lock().unwrap() = Some(lost),
                Err(e) => tracing::debug!(error = %e, "the rule a row no longer matches can't be found"),
            }
        }

        Error::forbidden(format!("Not allowed to {action} this `{}` like that", m.name))
    }

    async fn failing_rules(&self, write: &Allowed, keys: &[Vec<Value>], columns: String) -> Result<Lost, Error> {
        let mut rules = Vec::new();
        let key = self.unmatched(write, keys).await?;
        for Placed { place, of: grant } in write.ability.grants.iter() {
            let (Some(key), Some(filter)) = (&key, &grant.filter) else { continue };
            let mut fields = BTreeSet::new();
            for condition in conditions(filter) {
                if !self.matches(&write.model, key, condition).await? {
                    fields.extend(fields_read(self.meta(), write.model.id, condition));
                }
            }

            rules.push(Placed { place: place.clone(), of: Failing { filter: filter.clone(), fields } });
        }

        Ok(Lost { key, columns, rules })
    }

    /// The first of the rows with these keys that the rules don't grant.
    async fn unmatched(&self, write: &Allowed, keys: &[Vec<Value>]) -> Result<Option<Vec<Value>>, Error> {
        let m = &write.model;
        for keys in key_chunks(keys.to_vec()) {
            let granted = write.ability.narrow(Some(key_filter(m.id, &m.primary_key, keys.clone())));
            let granted = keys_of(&self.select_all(m.id, granted).await?, &m.primary_key);
            if let Some(key) = keys.into_iter().find(|key| !granted.contains(key)) {
                return Ok(Some(key));
            }
        }

        Ok(None)
    }

    /// Tells the log of an update that was refused, after it was taken back:
    /// the row shows again which of the rules allowed the update.
    pub(super) async fn tell_lost(&self, write: &Allowed) {
        let Some(lost) = write.lost.lock().unwrap().take() else { return };
        let mut reasons = Vec::new();
        for Placed { place, of: rule } in &lost.rules {
            let key = lost.key.as_deref().unwrap_or_default();
            if self.matches(&write.model, key, &rule.filter).await.unwrap_or(false) {
                let fields = listed(rule.fields.clone());
                reasons.push(format!("the ability at {place}, because of its condition on {fields}"));
            }
        }

        let (table, action) = (&write.model.name, &write.action);
        let reason = match (&lost.key, reasons.is_empty()) {
            (None, _) => format!("the `filter(\"{action}\")` of the table dropped a row"),
            (Some(_), true) => format!("a row matched no ability for \"{action}\""),
            (Some(_), false) => format!("a row no longer matched {}", reasons.join(", nor ")),
        };

        self.shared.warnings.say(&format!(
            "`{action}` on `{table}` set {} and was rolled back: {reason}. \
             What allows an update has to hold before and after it.",
            lost.columns
        ));
    }

    /// Whether the row with this key matches `condition`.
    async fn matches(&self, m: &ModelMeta, key: &[Value], condition: &Expr) -> Result<bool, Error> {
        let row = key_filter(m.id, &m.primary_key, vec![key.to_vec()]);
        Ok(self.count_matching(m.id, filter::and(vec![row, condition.clone()])).await? > 0)
    }
}

/// The conditions that all have to hold for `filter`.
fn conditions(filter: &Expr) -> Vec<&Expr> {
    match filter {
        Expr::And(and) => and.operands.iter().flat_map(conditions).collect(),
        condition => vec![condition],
    }
}

/// Names as `` `a`, `b` ``.
fn listed(names: BTreeSet<String>) -> String {
    let names: Vec<_> = names.iter().map(|name| format!("`{name}`")).collect();
    names.join(", ")
}
