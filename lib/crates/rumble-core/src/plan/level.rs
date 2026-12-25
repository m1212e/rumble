//! Writes the SQL of a selection, one level of relations at a time.

use std::collections::HashSet;
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr};

use super::compile::{Compiler, Scope, json_array};
use super::{Child, Layout, Page, Result};
use crate::abilities::{ColumnAccess, Resolved};
use crate::loader::resolve_limit;
use crate::meta::{ColumnMeta, ModelMeta, RelationMeta};
use crate::session::Session;
use crate::{Error, filter, where_input};

/// One level of a read: what to select and how.
pub(super) struct Level<'s> {
    pub model: ModelId,
    pub filter: Expr,
    pub order: Vec<(Expr, Direction)>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub ability: Arc<Resolved>,
    pub selection: SelectionField<'s>,

    /// Application filters see the rows before masking: read hidden
    /// columns too (they are hidden after the filters ran).
    pub unmasked: bool,
}

/// The row a level's rows belong to, and the relation leading to them.
pub(super) struct Parent<'a> {
    scope: &'a Scope,
    relation: &'a RelationMeta,
    ability: &'a Resolved,
}

impl Session {
    /// The SQL of one level's rows: `SELECT <row> AS r, <position> AS o
    /// FROM ...`, correlated to `parent` for relations.
    pub(super) async fn level(
        &self,
        c: &mut Compiler<'_>,
        level: Level<'_>,
        scope: &Scope,
        outer: &[Scope],
        parent: Option<Parent<'_>>,
    ) -> Result<(String, Layout)> {
        let m = c.meta.model(level.model);
        let mut scopes = outer.to_vec();
        scopes.push(scope.clone());

        // the row: columns (masked ones only where visible), then relations
        let mask = match &level.ability.columns {
            ColumnAccess::Masked(mask) => Some(mask.clone()),
            ColumnAccess::All => None,
        };

        let needed = needed_columns(m, &level, parent.as_ref().map(|p| p.relation));
        let read: Vec<&ColumnMeta> =
            m.columns.iter().filter(|col| needed.as_ref().is_none_or(|n| n.contains(&col.index))).collect();

        let mut items =
            read.iter().map(|col| column_item(c, &level, col, scope, &scopes)).collect::<Result<Vec<_>>>()?;

        let columns = read.iter().map(|col| col.index).collect();
        // whether each mask group matched, to tell hidden from null
        if let Some(mask) = &mask {
            for (group, _) in &mask.groups {
                items.push(format!("coalesce({}, FALSE)", c.expr(group, &scopes)?));
            }
        }

        let mut relations = Vec::new();
        for child in level.selection.selection_set() {
            let Some(relation) = m.relation(child.name()) else { continue };
            let parent = Parent { scope, relation, ability: &level.ability };
            let (item, child) = self.relation_item(c, child, parent, &scopes).await?;
            items.push(item);
            relations.push(child);
        }

        let conditions = row_conditions(c, &level, scope, &scopes, parent)?;
        let sql = rows_sql(c, &level, scope, &scopes, &items, &conditions)?;
        Ok((sql, Layout { model: level.model, columns, mask, relations }))
    }

    /// The related rows of one row, as a JSON value in the row.
    async fn relation_item(
        &self,
        c: &mut Compiler<'_>,
        child: SelectionField<'_>,
        parent: Parent<'_>,
        scopes: &[Scope],
    ) -> Result<(String, Child)> {
        let relation = parent.relation;
        let key = child.alias().unwrap_or(child.name()).to_string();
        let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
        let args = self.list_args(relation.target, &arguments, None).await?;
        let ability = self.ability(relation.target, &self.inner.read_action).await?;
        let app_filtered = self.inner.abilities.has_app_filter(relation.target, &self.inner.read_action);
        let limit = resolve_limit(ability.limit, args.limit, self.inner.default_limit);
        let offset = args.offset.filter(|o| *o > 0);
        let filter = filter::and(vec![
            args.filter.unwrap_or_else(filter::always),
            ability.filter.clone(),
            where_input::visible_all(&ability, &relation.target_fields),
            relation.rows(),
        ]);

        let (sql_limit, sql_offset, page) = match (relation.many, app_filtered) {
            (false, _) => (Some(1), None, None),
            (true, false) => (limit, offset, None),
            (true, true) => {
                let offset = offset.unwrap_or(0) as usize;
                let limit = limit.map_or(usize::MAX, |l| l.max(0) as usize);
                (None, None, Some(Page { offset, limit }))
            }
        };

        let child_scope = c.scope(relation.target);
        let child_level = Level {
            model: relation.target,
            filter,
            order: args.order,
            limit: sql_limit,
            offset: sql_offset,
            ability,
            selection: child,
            unmasked: app_filtered,
        };

        let (rows_sql, layout) = Box::pin(self.level(c, child_level, &child_scope, scopes, Some(parent))).await?;
        let item = if relation.many {
            format!("(SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json) FROM ({rows_sql}) t)")
        } else {
            format!("(SELECT t.r FROM ({rows_sql}) t)")
        };

        Ok((item, Child { key, relation: relation.clone(), layout, page }))
    }
}

/// One column of the row; masked columns are `NULL` where hidden. Keys
/// identify rows, so they are always read (and hidden in the output).
fn column_item(
    c: &mut Compiler<'_>,
    level: &Level<'_>,
    col: &ColumnMeta,
    scope: &Scope,
    scopes: &[Scope],
) -> Result<String> {
    let value = c.output(scope, col)?;
    if level.unmasked || c.meta.model(level.model).primary_key.contains(&col.index) {
        return Ok(value);
    }

    let visible = where_input::visible(&level.ability, col.index);
    if filter::is_always(&visible) {
        return Ok(value);
    }

    if filter::is_never(&visible) {
        return Ok("NULL".into());
    }

    Ok(format!("CASE WHEN {} THEN {value} END", c.expr(&visible, scopes)?))
}

/// The level's filter and, for relations, the join to the parent row.
fn row_conditions(
    c: &mut Compiler<'_>,
    level: &Level<'_>,
    scope: &Scope,
    scopes: &[Scope],
    parent: Option<Parent<'_>>,
) -> Result<Vec<String>> {
    let mut conditions = vec![c.expr(&level.filter, scopes)?];
    if let Some(parent) = parent {
        conditions.push(c.join(parent.relation, parent.scope, scope)?);

        // a row hiding the columns a relation joins on must not reveal it
        let parent_scopes = &scopes[..scopes.len() - 1];
        for f in &parent.relation.source_fields {
            let visible = where_input::visible(parent.ability, *f);
            if !filter::is_always(&visible) {
                conditions.push(c.expr(&visible, parent_scopes)?);
            }
        }
    }

    Ok(conditions)
}

fn rows_sql(
    c: &mut Compiler<'_>,
    level: &Level<'_>,
    scope: &Scope,
    scopes: &[Scope],
    items: &[String],
    conditions: &[String],
) -> Result<String> {
    let order = level
        .order
        .iter()
        .map(|(e, d)| {
            let (sql, _) = c.operand(e, scopes, None)?;
            Ok(format!("{sql} {}", if *d == Direction::Desc { "DESC" } else { "ASC" }))
        })
        .collect::<Result<Vec<_>>>()?;

    // without an order there is nothing to keep: skip the window
    let position =
        if order.is_empty() { "0".to_string() } else { format!("row_number() OVER (ORDER BY {})", order.join(", ")) };

    let mut sql = format!(
        "SELECT {} AS r, {position} AS o FROM {} WHERE {}",
        json_array(items),
        c.from(scope),
        conditions.join(" AND ")
    );

    if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }

    if let Some(l) = level.limit {
        sql.push_str(&format!(" LIMIT {}", l.max(0)));
    }

    if let Some(o) = level.offset {
        sql.push_str(&format!(" OFFSET {}", o.max(0)));
    }

    Ok(sql)
}

/// The columns a level has to return, `None` for all: the selected ones,
/// keys, and the columns relations join on. All of them when host code
/// sees the rows (custom fields, application filters).
fn needed_columns(m: &ModelMeta, level: &Level<'_>, parent: Option<&RelationMeta>) -> Option<HashSet<usize>> {
    if level.unmasked {
        return None;
    }

    let mut needed: HashSet<usize> = m.primary_key.iter().copied().collect();
    if let Some(r) = parent {
        needed.extend(r.target_fields.iter().copied());
    }

    for field in level.selection.selection_set() {
        let name = field.name();
        if let Some(c) = m.column(name) {
            needed.insert(c.index);
        } else if let Some(r) = m.relation(name) {
            needed.extend(r.source_fields.iter().copied());
        } else if !name.starts_with("__") {
            // a custom field: its resolver gets the whole row
            return None;
        }
    }

    Some(needed)
}
