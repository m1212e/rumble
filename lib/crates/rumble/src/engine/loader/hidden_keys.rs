//! Tells of relations that lack rows because a rule hides a column they join on.
//! They have to: the related row would reveal the value. But they look as if
//! there was none, and nothing else tells why.

use std::collections::BTreeSet;

use toasty_core::schema::app::ModelId;

use crate::engine::Error;
use crate::engine::abilities::Resolved;
use crate::engine::meta::RelationMeta;
use crate::engine::session::Session;

impl Session {
    /// Warns, once for each, of the columns hidden from the caller that the
    /// `relation` of `source` joins on. `ability` is that for the rows of
    /// `source`.
    pub(crate) async fn note_hidden_keys(
        &self,
        source: ModelId,
        relation: &RelationMeta,
        ability: &Resolved,
    ) -> Result<(), Error> {
        // what is hidden from AI is hidden on purpose
        if self.is_ai() {
            return Ok(());
        }

        let name = format!("{}.{}", self.meta().model(source).name, relation.name);
        self.note_hidden(&name, source, &relation.source_fields, ability);

        let action = &self.shared.read_action;
        let target = self.ability(relation.target, action).await?;
        self.note_hidden(&name, relation.target, &relation.target_fields, &target);

        if let Some(junction) = &relation.junction {
            let ability = self.ability(junction.model, action).await?;
            let fields = [&junction.source_fields[..], &junction.target_fields].concat();
            self.note_hidden(&name, junction.model, &fields, &ability);
        }

        Ok(())
    }

    fn note_hidden(&self, relation: &str, model: ModelId, fields: &[usize], ability: &Resolved) {
        let m = self.meta().model(model);
        let hidden = fields.iter().filter(|field| ability.hides(**field)).filter_map(|field| m.column_by_index(*field));
        for column in hidden {
            let (table, column) = (&m.name, &column.name);
            if !self.shared.warnings.is_new(format!("hidden key {relation} {table}.{column}")) {
                continue;
            }

            let lacking = ability
                .grants
                .iter()
                .filter(|grant| grant.of.columns.as_ref().is_some_and(|columns| !columns.contains(column)));

            let places: BTreeSet<&str> = lacking.map(|grant| &*grant.place).collect();
            let places = places.into_iter().collect::<Vec<_>>().join(" or ");
            self.shared.warnings.say(&format!(
                "`{relation}` stays empty where the caller may not read `{column}` of `{table}`, as it joins on that \
                 column. Add `{column}` to the `columns` of the ability at {places}, or ignore this if you mean it."
            ));
        }
    }
}
