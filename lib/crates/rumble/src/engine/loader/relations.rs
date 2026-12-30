//! The relations a GraphQL selection asks for, one query for each.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Value;

use super::{ListArgs, Page, Related, Row, hkey, key_filter};
use crate::engine::Error;
use crate::engine::abilities::Resolved;
use crate::engine::filter;
use crate::engine::meta::RelationMeta;
use crate::engine::plan::{MostEach, Select};
use crate::engine::session::Session;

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
        if let Some(row) = rows.first() {
            let source = self.ability(row.model, &self.shared.read_action).await?;
            self.note_hidden_keys(row.model, relation, &source).await?;
        }

        let related = self.related_keys(relation, rows).await?;
        let limit = ability.limit.for_client(args.limit, self.default_limit());
        let page = if relation.many { Page::new(limit, args.offset) } else { Page::new(Some(1), None) };
        let children = self.related_rows(relation, &related, &args, page, &ability).await?;
        let pages = pages(relation, rows, &related, &children, page);
        let readable = self.readable_rows(relation, children, &pages, &ability, child).await?;
        for (row, page) in rows.iter_mut().zip(pages) {
            let mut page = page.iter().filter_map(|at| readable.get(at).cloned());
            let related = if relation.many { Related::Many(page.collect()) } else { Related::One(page.next()) };
            row.related.insert(response_name(child).to_string(), related);
        }

        Ok(())
    }

    /// Those of `children` that are on one of the `pages`, by their position,
    /// as the caller may read them: filtered, masked and with the relations
    /// `child` asks for.
    async fn readable_rows(
        &self,
        relation: &RelationMeta,
        children: Vec<Row>,
        pages: &[Vec<usize>],
        ability: &Resolved,
        child: &SelectionField<'_>,
    ) -> Result<HashMap<usize, Arc<Row>>, Error> {
        let shown: HashSet<usize> = pages.iter().flatten().copied().collect();
        let children = children.into_iter().enumerate().filter(|(at, _)| shown.contains(at));
        let (positions, children): (Vec<usize>, Vec<Row>) = children.unzip();

        let keep = self.kept(relation.target, &self.shared.read_action, &children).await?;
        let kept = positions.into_iter().zip(children).zip(keep).filter_map(|(row, keep)| keep.then_some(row));
        let (positions, mut children): (Vec<usize>, Vec<Row>) = kept.unzip();

        self.mask(relation.target, ability, &mut children).await?;
        Box::pin(self.attach(relation.target, &mut children, child)).await?;
        Ok(positions.into_iter().zip(children.into_iter().map(Arc::new)).collect())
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
        let pairs = self.select(junction.model, Select { args, ..Default::default() }).await?;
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

    /// The rows of `relation` with one of the `related` keys: for each key at
    /// least those on the `page`, not seen by the application filters yet.
    async fn related_rows(
        &self,
        relation: &RelationMeta,
        related: &HashMap<String, Vec<Keys>>,
        args: &ListArgs,
        page: Page,
        ability: &Resolved,
    ) -> Result<Vec<Row>, Error> {
        let mut seen = HashSet::new();
        let keys: Vec<Keys> = related.values().flatten().filter(|k| seen.insert(hkey(k))).cloned().collect();

        let filter = filter::and(vec![
            key_filter(relation.target, &relation.target_fields, keys),
            relation.rows(),
            ability.filter.clone(),
            ability.exposing_all(&relation.target_fields),
            args.filter.clone().unwrap_or_else(filter::always),
        ]);

        let args = ListArgs { filter: Some(filter), order: args.order.clone(), ..Default::default() };
        let most_each = page.end().map(|most| MostEach { fields: relation.target_fields.clone(), most });
        let mask = ability.mask();
        let select = Select { args, mask, most_each, is_for_answer: true, ..Default::default() };
        self.select(relation.target, select).await
    }
}

/// The positions in `children` of the related rows each of `rows` shows.
fn pages(
    relation: &RelationMeta,
    rows: &[Row],
    related: &HashMap<String, Vec<Keys>>,
    children: &[Row],
    page: Page,
) -> Vec<Vec<usize>> {
    let mut grouped: HashMap<String, Vec<usize>> = HashMap::new();
    for (at, child) in children.iter().enumerate() {
        grouped.entry(child.hkey(&relation.target_fields)).or_default().push(at);
    }

    let page_of = |row: &Row| {
        let keys = related.get(&row.hkey(&relation.source_fields)).filter(|_| shows_relation(row, relation));
        let groups = keys.into_iter().flatten().filter_map(|key| grouped.get(&hkey(key)));
        let mut all: Vec<usize> = groups.flatten().copied().collect();

        // back in the order the database gave them
        all.sort_unstable();
        page.of(all).collect()
    };

    rows.iter().map(page_of).collect()
}

/// The name of a field in the response: its alias, if it has one.
pub(crate) fn response_name<'a>(field: &SelectionField<'a>) -> &'a str {
    field.alias().unwrap_or(field.name())
}

/// Rows hiding the columns a relation joins on must not reveal it.
fn shows_relation(row: &Row, relation: &RelationMeta) -> bool {
    !relation.source_fields.iter().any(|f| row.is_hidden(*f))
}
