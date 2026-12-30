//! Which rows of the table between may connect the two of a relation: those
//! the caller may read, with the columns the relation joins on.

use toasty_core::stmt::{Expr, ExprReference, Path, Query};

use crate::engine::Error;
use crate::engine::abilities::Resolved;
use crate::engine::filter;
use crate::engine::loader::key_filter;
use crate::engine::meta::{Junction, RelationMeta};
use crate::engine::session::Session;

impl Junction {
    /// The rows of the junction that connect for a caller with this `ability`.
    pub(crate) fn connecting(&self, ability: &Resolved) -> Expr {
        let fields = [&self.source_fields[..], &self.target_fields].concat();
        ability.narrow(Some(ability.exposing_all(&fields)))
    }
}

impl RelationMeta {
    /// The condition on a related row that one of the `connecting` rows of
    /// `junction` leads to it. The query around has the row it belongs to.
    fn is_connected(&self, junction: &Junction, connecting: Expr) -> Expr {
        // every pair of the two is in the junction already
        if filter::is_always(&connecting) || filter::is_never(&connecting) {
            return connecting;
        }

        let equal = |fields: &[usize], others: &[usize], nesting: usize| {
            let pairs = fields.iter().zip(others);
            let equal = pairs.map(|(field, other)| {
                let other = Expr::Reference(ExprReference::Field { nesting, index: *other });
                Expr::eq(Path::field(junction.model, *field).into_stmt(), other)
            });

            filter::and(equal.collect())
        };

        let mut rows = Query::new_select(
            junction.model,
            filter::and(vec![
                equal(&junction.target_fields, &self.target_fields, 1),
                equal(&junction.source_fields, &self.source_fields, 2),
                connecting,
            ]),
        );

        rows.single = false;
        Expr::exists(rows)
    }
}

impl Session {
    /// The condition that a related row is connected by a row the caller may
    /// read; `None` for a relation without a junction. `ability` is that of the
    /// junction.
    pub(crate) async fn connected(&self, relation: &RelationMeta, ability: Option<&Resolved>) -> Result<Expr, Error> {
        let Some(junction) = &relation.junction else { return Ok(filter::always()) };
        let Some(ability) = ability else { return Ok(filter::never()) };
        let mut connecting = junction.connecting(ability);

        // the application's filters can't be asked in a statement
        let action = &self.shared.read_action;
        if self.shared.filters_reads(junction.model, action) {
            let key = &self.meta().model(junction.model).primary_key;
            connecting = key_filter(junction.model, key, self.kept_keys(junction.model, connecting, action).await?);
        }

        Ok(relation.is_connected(junction, connecting))
    }
}
