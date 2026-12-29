//! The relations a GraphQL selection asks for, one query for each.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Value;

use super::{ListArgs, Page, Related, Row, hkey, key_filter, resolve_limit};
use crate::Error;
use crate::abilities::Resolved;
use crate::filter;
use crate::meta::RelationMeta;
use crate::plan::Select;
use crate::session::Session;

/// The values of the fields that a relation joins on.
type Keys = Vec<Value>;

impl Session {
    /// Loads the relations `selection` asks for onto `rows`.
    pub(super) async fn attach(
        &self,
        model: ModelId,
        rows: &mut [Row],
        selection: &SelectionField<'_>,
    ) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }

        let meta = self.shared.meta.clone();
        let m = meta.model(model);
        for child in selection.selection_set() {
            let Some(relation) = self.relation(m, child.name()) else {
                continue;
            };

            self.load_relation(relation, rows, &child).await?;
        }

        Ok(())
    }

    /// Loads the rows of `relation` that `child` asks for onto all of `rows`,
    /// under the name `child` has in the response.
    pub(crate) async fn load_relation(
        &self,
        relation: &RelationMeta,
        rows: &mut [Row],
        child: &SelectionField<'_>,
    ) -> Result<(), Error> {
        let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
        let args = self.list_args(relation.target, &arguments, None).await?;
        let ability = self.ability(relation.target, &self.shared.read_action).await?;
        let related = self.related_keys(relation, rows).await?;
        let mut children = self.related_rows(relation, &related, &args, &ability).await?;
        Box::pin(self.attach(relation.target, &mut children, child)).await?;

        let mut grouped: HashMap<String, Vec<Arc<Row>>> = HashMap::new();
        for c in children {
            grouped.entry(c.hkey(&relation.target_fields)).or_default().push(Arc::new(c));
        }

        let limit = resolve_limit(ability.limit, args.limit, self.shared.default_limit);
        let page = Page::new(limit, args.offset);
        for row in rows.iter_mut() {
            let keys = related.get(&row.hkey(&relation.source_fields)).filter(|_| shows_relation(row, relation));
            let keys = keys.into_iter().flatten().map(|key| hkey(key));
            let mut group = keys.filter_map(|key| grouped.get(&key)).flatten().cloned();

            let related =
                if relation.many { Related::Many(page.of(group).collect()) } else { Related::One(group.next()) };

            row.related.insert(response_name(child).to_string(), related);
        }

        Ok(())
    }

    /// The values of the target fields that the relation leads to, by those of
    /// the source fields of `rows`.
    async fn related_keys(&self, relation: &RelationMeta, rows: &[Row]) -> Result<HashMap<String, Vec<Keys>>, Error> {
        let sources = rows.iter().filter(|r| shows_relation(r, relation)).map(|r| r.key(&relation.source_fields));
        let sources: HashMap<String, Keys> =
            sources.filter(|k| !k.iter().any(Value::is_null)).map(|k| (hkey(&k), k)).collect();

        let Some(junction) = &relation.junction else {
            return Ok(sources.into_iter().map(|(text, key)| (text, vec![key])).collect());
        };

        let action = &self.shared.read_action;
        let ability = self.ability(junction.model, action).await?;
        let these = key_filter(junction.model, &junction.source_fields, sources.into_values().collect());
        let filter = filter::and(vec![these, junction.connecting(&ability)]);
        let args = ListArgs { filter: Some(filter), ..Default::default() };
        let pairs = self.select(junction.model, Select { args, mask: None, lock: false }).await?;
        let pairs = self.app_filter_unmasked(junction.model, action, pairs).await?;
        let mut related: HashMap<String, Vec<Keys>> = HashMap::new();
        for pair in pairs {
            let target = pair.key(&junction.target_fields);
            let targets = related.entry(pair.hkey(&junction.source_fields)).or_default();
            if !target.iter().any(Value::is_null) && !targets.contains(&target) {
                targets.push(target);
            }
        }

        Ok(related)
    }

    /// The rows of `relation` with one of the `related` keys, not paged yet.
    async fn related_rows(
        &self,
        relation: &RelationMeta,
        related: &HashMap<String, Vec<Keys>>,
        args: &ListArgs,
        ability: &Resolved,
    ) -> Result<Vec<Row>, Error> {
        let mut seen = HashSet::new();
        let keys: Vec<Keys> = related.values().flatten().filter(|k| seen.insert(hkey(k))).cloned().collect();

        let filter = filter::and(vec![
            key_filter(relation.target, &relation.target_fields, keys),
            args.filter.clone().unwrap_or_else(filter::always),
            ability.filter.clone(),
            ability.exposing_all(&relation.target_fields),
            relation.rows(),
        ]);

        let args = ListArgs { filter: Some(filter), order: args.order.clone(), ..Default::default() };
        let children = self.select(relation.target, Select { args, mask: ability.mask(), lock: false }).await?;
        let mut children = self.app_filter_unmasked(relation.target, &self.shared.read_action, children).await?;
        self.mask(relation.target, ability, &mut children).await?;
        Ok(children)
    }
}

/// The name of a field in the response: its alias, if it has one.
pub(crate) fn response_name<'a>(field: &SelectionField<'a>) -> &'a str {
    field.alias().unwrap_or(field.name())
}

/// Rows hiding the columns a relation joins on must not reveal it.
fn shows_relation(row: &Row, relation: &RelationMeta) -> bool {
    !relation.source_fields.iter().any(|f| row.is_hidden(*f))
}
