//! Writes the SQL of a selection, one level of relations at a time.

use std::collections::HashSet;
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr};

use super::compile::{Compiler, Scope, json_array};
use super::{Child, Layout, Result, unsupported};
use crate::engine::abilities::Resolved;
use crate::engine::loader::response_name;
use crate::engine::meta::{ColumnMeta, ModelMeta, RelationMeta};
use crate::engine::session::Session;
use crate::engine::{Error, filter};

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

    /// The tables an expression may name: those of the levels around this one,
    /// then its own.
    pub scopes: Vec<Scope>,
}

impl Level<'_> {
    /// The table of the level's rows.
    fn scope(&self) -> &Scope {
        self.scopes.last().expect("a level has its own scope")
    }
}

/// The row a level's rows belong to, and the relation leading to them.
pub(super) struct Parent<'a> {
    /// The scopes of the parent's level, its own last.
    scopes: &'a [Scope],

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
        parent: Option<Parent<'_>>,
    ) -> Result<(String, Layout)> {
        let m = c.meta.model(level.model);

        // the row: columns (masked ones only where visible), then relations
        let mask = level.ability.mask();

        let needed = self.needed_columns(m, &level, parent.as_ref().map(|p| p.relation));
        let read: Vec<&ColumnMeta> =
            m.columns.iter().filter(|col| needed.as_ref().is_none_or(|n| n.contains(&col.index))).collect();

        let mut items = read.iter().map(|col| column_item(c, &level, col)).collect::<Result<Vec<_>>>()?;

        let columns = read.iter().map(|col| col.index).collect();
        // whether each mask group matched, to tell hidden from null
        if let Some(mask) = &mask {
            items.extend(c.mask_items(mask, &level.scopes)?);
        }

        let mut relations = Vec::new();
        for child in level.selection.selection_set() {
            let Some(relation) = self.relation(m, child.name()) else { continue };
            self.note_hidden_keys(m.id, relation, &level.ability).await?;
            let parent = Parent { scopes: &level.scopes, relation, ability: &level.ability };
            let (item, child) = self.relation_item(c, child, parent).await?;
            items.push(item);
            relations.push(child);
        }

        let conditions = row_conditions(c, &level, parent)?;
        let sql = rows_sql(c, &level, &items, &conditions)?;
        Ok((sql, Layout { model: level.model, columns, mask, relations }))
    }

    /// The columns a level has to return, `None` for all: the selected ones,
    /// keys, and the columns relations join on. All of them when host code
    /// sees the rows (custom fields, application filters).
    fn needed_columns(
        &self,
        m: &ModelMeta,
        level: &Level<'_>,
        parent: Option<&RelationMeta>,
    ) -> Option<HashSet<usize>> {
        if level.unmasked {
            return None;
        }

        let mut needed: HashSet<usize> = m.primary_key.iter().copied().collect();
        if let Some(r) = parent {
            needed.extend(r.target_fields.iter().copied());
        }

        for field in level.selection.selection_set() {
            let name = field.name();
            if name.starts_with("__") {
                continue;
            }

            if self.shared.is_custom_field(m.id, name) {
                // its resolver gets the whole row
                return None;
            }

            if let Some(c) = m.column(name) {
                needed.insert(c.index);
            } else if let Some(r) = m.relation(name) {
                needed.extend(r.source_fields.iter().copied());
            }
        }

        Some(needed)
    }

    /// The relation the field `name` shows, unless the host's own field of that
    /// name does.
    pub(crate) fn relation<'m>(&self, m: &'m ModelMeta, name: &str) -> Option<&'m RelationMeta> {
        m.relation(name).filter(|_| !self.shared.is_custom_field(m.id, name))
    }

    /// The related rows of one row, as a JSON value in the row.
    async fn relation_item(
        &self,
        c: &mut Compiler<'_>,
        child: SelectionField<'_>,
        parent: Parent<'_>,
    ) -> Result<(String, Child)> {
        let relation = parent.relation;
        let key = response_name(&child).to_string();
        let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
        let args = self.list_args(relation.target, &arguments, None).await?;
        let ability = self.ability(relation.target, &self.shared.read_action).await?;
        let app_filtered = self.shared.filters_reads(relation.target, &self.shared.read_action);
        let connected = match &relation.junction {
            None => filter::always(),
            // reading level by level asks them about these rows only
            Some(junction) if self.shared.filters_reads(junction.model, &self.shared.read_action) => {
                return unsupported("an application filter on the table between");
            }
            Some(junction) => {
                let ability = self.ability(junction.model, &self.shared.read_action).await?;
                self.connected(relation, Some(&ability)).await?
            }
        };

        let limit = ability.limit.for_client(args.limit, self.default_limit());
        // the client's filter comes last, as in `Resolved::narrow`
        let filter = filter::and(vec![
            connected,
            relation.rows(),
            ability.filter.clone(),
            ability.exposing_all(&relation.target_fields),
            args.filter.unwrap_or_else(filter::always),
        ]);

        let (limit, offset) = if relation.many { (limit, args.offset.filter(|o| *o > 0)) } else { (Some(1), None) };

        let child_level = Level {
            model: relation.target,
            filter,
            order: args.order,
            limit,
            offset,
            ability,
            selection: child,
            unmasked: app_filtered,
            scopes: [parent.scopes, &[c.scope(relation.target)]].concat(),
        };

        let (rows_sql, layout) = Box::pin(self.level(c, child_level, Some(parent))).await?;
        let item = if relation.many {
            format!("(SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json) FROM ({rows_sql}) t)")
        } else {
            format!("(SELECT t.r FROM ({rows_sql}) t)")
        };

        Ok((item, Child { key, relation: relation.clone(), layout }))
    }
}

/// One column of the row; masked columns are `NULL` where hidden. Keys
/// identify rows, so they are always read (and hidden in the output).
fn column_item(c: &mut Compiler<'_>, level: &Level<'_>, col: &ColumnMeta) -> Result<String> {
    let value = c.output(level.scope(), col)?;
    if level.unmasked || c.meta.model(level.model).primary_key.contains(&col.index) {
        return Ok(value);
    }

    let visible = level.ability.exposing(col.index);
    if filter::is_always(&visible) {
        return Ok(value);
    }

    if filter::is_never(&visible) {
        return Ok("NULL".into());
    }

    Ok(format!("CASE WHEN {} THEN {value} END", c.unjoinable(|c| c.expr(&visible, &level.scopes))?))
}

/// The level's filter and, for relations, the join to the parent row.
fn row_conditions(c: &mut Compiler<'_>, level: &Level<'_>, parent: Option<Parent<'_>>) -> Result<Vec<String>> {
    let mut conditions = vec![c.filter(&level.filter, &level.scopes)?];
    if let Some(parent) = parent {
        let parent_scope = parent.scopes.last().expect("a level has its own scope");
        conditions.push(c.join(parent.relation, parent_scope, level.scope())?);

        // a row hiding the columns a relation joins on must not reveal it
        for f in &parent.relation.source_fields {
            let visible = parent.ability.exposing(*f);
            if !filter::is_always(&visible) {
                conditions.push(c.filter(&visible, parent.scopes)?);
            }
        }
    }

    Ok(conditions)
}

fn rows_sql(c: &mut Compiler<'_>, level: &Level<'_>, items: &[String], conditions: &[String]) -> Result<String> {
    let order = order_by(c, &level.order, &level.scopes)?;
    let page = Page { condition: conditions.join(" AND "), order, limit: level.limit, offset: level.offset };
    Ok(format!("SELECT {} AS r, {} AS o FROM {}", json_array(items), page.position(), page.cut_first(c, level.scope())))
}

/// One text with the list of the rows `r` that `rows` selects, in the order of
/// their positions `o`.
pub(super) fn json_list(rows: &str) -> String {
    format!("SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json)::text FROM ({rows}) t")
}

/// Which rows of a table a statement returns.
pub(super) struct Page {
    pub condition: String,

    /// The keys of an `ORDER BY`; empty without any.
    pub order: String,

    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl Page {
    /// What reads them from the table of `scope`, after a `FROM`.
    pub fn of_table(&self, c: &Compiler<'_>, scope: &Scope) -> String {
        format!("{} WHERE {}{}{}", c.from(scope), self.condition, self.order_by(), page(self.limit, self.offset))
    }

    /// [`of_table`](Self::of_table) for rows that become JSON, with their
    /// relations perhaps.
    ///
    /// The page is cut in a subquery before that. So Postgres only keeps the
    /// first rows while it sorts, and doesn't read the relations of those before
    /// the offset. Otherwise it would sort all rows with everything the JSON
    /// needs, on the disk if there are many.
    pub fn cut_first(&self, c: &Compiler<'_>, scope: &Scope) -> String {
        let is_sorted = !self.order.is_empty();
        if self.offset.is_none() && !(is_sorted && self.limit.is_some()) {
            return self.of_table(c, scope);
        }

        let alias = &scope.alias;
        format!("(SELECT {alias}.* FROM {}) {alias}{}", self.of_table(c, scope), self.order_by())
    }

    /// The position of a row among them. Without an order there is nothing to
    /// keep, so Postgres is spared the window.
    pub fn position(&self) -> String {
        if self.order.is_empty() { "0".into() } else { format!("row_number() OVER (ORDER BY {})", self.order) }
    }

    /// Its `ORDER BY`, with a space before it.
    pub fn order_by(&self) -> String {
        if self.order.is_empty() { String::new() } else { format!(" ORDER BY {}", self.order) }
    }
}

/// The keys of an `ORDER BY`; empty without any.
pub(super) fn order_by(c: &mut Compiler<'_>, order: &[(Expr, Direction)], scopes: &[Scope]) -> Result<String> {
    let keys = order.iter().map(|(e, direction)| {
        let sql = c.unjoinable(|c| c.compared(e, scopes, None))?.sql;
        Ok(format!("{sql} {}", if *direction == Direction::Desc { "DESC" } else { "ASC" }))
    });

    Ok(keys.collect::<Result<Vec<_>>>()?.join(", "))
}

/// `LIMIT` and `OFFSET`. A negative number counts as 0.
fn page(limit: Option<i64>, offset: Option<i64>) -> String {
    let limit = limit.map(|limit| format!(" LIMIT {}", limit.max(0)));
    let offset = offset.map(|offset| format!(" OFFSET {}", offset.max(0)));
    limit.unwrap_or_default() + &offset.unwrap_or_default()
}
