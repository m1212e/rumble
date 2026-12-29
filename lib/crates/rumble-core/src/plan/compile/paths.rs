//! Columns at the end of a path, and rows related through one.

use toasty_core::schema::app::{ModelId, VariantId};
use toasty_core::schema::{db, mapping};
use toasty_core::stmt::{self, Expr};

use super::types::is_json;
use super::{Compiler, Operand, Scope};
use crate::filter::FieldPath;
use crate::heavy::Exists;
use crate::plan::{Result, unsupported};

/// A column at the end of a path.
struct ColumnPath {
    /// The tables of the belongs-to relations it follows, joined to the row the
    /// path starts from.
    related: Option<Joined>,

    /// The column in SQL, with the alias of its table.
    column: String,

    /// The type it is stored as.
    ty: db::Type,
}

/// Tables, and the condition that joins them to a row.
struct Joined {
    from: String,
    on: String,
}

/// What to know about a field that may be embedded.
#[derive(Clone, Copy)]
pub(crate) enum Part {
    /// Its value, which takes one that is a single column.
    Value,

    /// Whether it is there: the column that is null when it is not.
    Presence,
}

impl<'a> Compiler<'a> {
    /// The database column at `steps`: a field of `model`, and from there the
    /// way into an embedded struct.
    pub(super) fn column(&self, model: ModelId, steps: &[usize], part: Part) -> Result<&'a db::Column> {
        let [index, inside @ ..] = steps else { return unsupported("a path that ends on a relation") };
        match column_in(&self.schema.mapping_for(model).fields[*index], inside, part) {
            Some(column) => Ok(self.schema.db.column(column)),
            None => unsupported("a field that is not one column"),
        }
    }

    /// A column of a row in scope, or one reached through single relations:
    /// `post.author.name`.
    pub(super) fn field(&mut self, nesting: usize, steps: &[usize], part: Part, scopes: &[Scope]) -> Result<Operand> {
        let path = self.path(nesting, steps, part, scopes)?;
        let sql = match &path.related {
            Some(Joined { from, on }) => format!("(SELECT {} FROM {from} WHERE {on} LIMIT 1)", path.column),
            None => path.column,
        };

        Ok(Operand { sql, ty: Some(path.ty) })
    }

    /// `post.author.name = $1` as `EXISTS (...)`: Postgres turns it into a
    /// semi-join, where the scalar subquery runs once per row.
    pub(super) fn path_compare(
        &mut self,
        path: &Expr,
        part: Part,
        op: &str,
        value: &Expr,
        scopes: &[Scope],
    ) -> Result<String> {
        let Some(FieldPath { nesting, steps }) = FieldPath::to_value(path) else {
            return unsupported("a projection of something else than a field");
        };

        let mut path = self.path(nesting, &steps, part, scopes)?;
        if is_json(&path.ty) {
            path.column.push_str("::jsonb");
            path.ty = db::Type::Custom("jsonb".into());
        }

        let v = self.operand(value, scopes, Some(&path.ty))?.sql;
        let condition = format!("{} {op} {v}", path.column);

        Ok(match path.related {
            Some(Joined { from, on }) => format!("EXISTS (SELECT 1 FROM {from} WHERE {on} AND {condition})"),
            None => format!("({condition})"),
        })
    }

    /// The enum at the end of a path has a variant.
    pub(super) fn is_variant(&mut self, path: &Expr, variant: VariantId, scopes: &[Scope]) -> Result<String> {
        let variants = &self.schema.app.model(variant.model).as_embedded_enum_unwrap().variants;
        let stored = Expr::Value(variants[variant.index].discriminant.clone());
        self.path_compare(path, Part::Presence, "=", &stored, scopes)
    }

    fn path(&mut self, nesting: usize, steps: &[usize], part: Part, scopes: &[Scope]) -> Result<ColumnPath> {
        let mut current = scope_at(scopes, nesting)?.clone();
        let mut from = Vec::new();
        let mut first_join = String::new();
        let (relations, column) = self.meta.split_path(current.model, steps);
        if relations.iter().any(|r| r.many) {
            return unsupported("a path through a has-many relation");
        }

        for r in relations {
            let next = self.scope(r.target);
            let join = self.join(r, &current, &next)?;
            if from.is_empty() {
                from.push(self.from(&next));
                first_join = join;
            } else {
                from.push(format!("JOIN {} ON {join}", self.from(&next)));
            }

            current = next;
        }

        if !from.is_empty() {
            self.subquery(|_| Ok(()))?;
        }

        let column = self.column(current.model, column, part)?;

        Ok(ColumnPath {
            related: (!from.is_empty()).then(|| Joined { from: from.join(" "), on: first_join }),
            column: self.named(&current, column),
            ty: column.storage_ty.clone(),
        })
    }

    /// `EXISTS` for "a related row matches": the relation field of the
    /// current table in a subquery of the related model.
    pub(super) fn related_exists(&mut self, field: &Expr, query: &stmt::Query, scopes: &[Scope]) -> Result<String> {
        // a relation of the row, or one reached through single relations
        // first (`committee.conference.members`)
        let Some(FieldPath { nesting, steps }) = FieldPath::of(field) else {
            return unsupported("IN with a subquery on something else than a relation");
        };

        let mut current = scope_at(scopes, nesting)?.clone();
        let (relations, []) = self.meta.split_path(current.model, &steps) else {
            return unsupported("IN with a subquery on a column");
        };

        let (last, before) = relations.split_last().expect("at least one relation");
        if before.iter().any(|r| r.many) {
            return unsupported("a path through a has-many relation");
        }

        let filter = rows_of(query, last.target)?;

        let tables = relations.iter().map(|r| r.tables()).sum();

        // the single relations on the way, joined in the same subquery
        let mut from = Vec::new();
        let mut joins = Vec::new();
        for r in relations {
            let next = self.scope(r.target);
            joins.push(self.join(r, &current, &next)?);
            from.push(self.from(&next));
            current = next;
        }

        // the subquery's filter sees its row and the query the field is in
        let mut nested = scopes[..scopes.len() - nesting].to_vec();
        nested.push(current);

        let (exists, before) = self.count.enter_exists(tables);
        let filter = filter.map_or(Ok("TRUE".into()), |e| self.expr(e, &nested));
        self.count.leave(before);

        let sql = format!("EXISTS (SELECT 1 FROM {} WHERE {} AND {})", from.join(", "), joins.join(" AND "), filter?);
        Ok(kept_apart(sql, exists))
    }

    /// `EXISTS` for "a row of another table matches", whose condition may name
    /// the rows of the queries around it.
    pub(super) fn exists(&mut self, query: &stmt::Query, scopes: &[Scope]) -> Result<String> {
        let Some(model) = query.body.as_select().and_then(|select| select.source.model_id()) else {
            return unsupported("a subquery of something else than a model");
        };

        let filter = rows_of(query, model)?;
        let nested = [scopes, &[self.scope(model)]].concat();
        let (exists, before) = self.count.enter_exists(1);
        let filter = filter.map_or(Ok("TRUE".into()), |e| self.expr(e, &nested));
        self.count.leave(before);

        let from = self.from(nested.last().expect("the scope just added"));
        Ok(kept_apart(format!("EXISTS (SELECT 1 FROM {from} WHERE {})", filter?), exists))
    }
}

/// Postgres makes joins of a bare `EXISTS` only.
fn kept_apart(sql: String, exists: Exists) -> String {
    match exists {
        Exists::AsWritten => sql,
        Exists::KeptApart => format!("({sql} IS TRUE)"),
    }
}

/// The column behind `steps` in a field: an enum has one for its variant, and
/// a struct of one field (`struct Email(String)`) is that field.
pub(crate) fn column_in(field: &mapping::Field, steps: &[usize], part: Part) -> Option<db::ColumnId> {
    match (field, steps, part) {
        (mapping::Field::Primitive(p), [], _) => Some(p.column),
        (mapping::Field::Struct(s), [step, inside @ ..], _) => column_in(s.fields.get(*step)?, inside, part),
        (mapping::Field::Struct(s), [], Part::Presence) if s.presence.is_some() => s.presence,
        (mapping::Field::Struct(s), [], _) => match &s.fields[..] {
            [field] => column_in(field, &[], part),
            _ => None,
        },
        (mapping::Field::Enum(e), [0], _) | (mapping::Field::Enum(e), [], Part::Presence) => {
            Some(e.discriminant.column)
        }
        // the data of a variant, see `FieldPath::to_value`
        (mapping::Field::Enum(e), [variant, field, inside @ ..], _) => {
            column_in(e.variants.get(variant.checked_sub(1)?)?.fields.get(*field)?, inside, part)
        }
        (mapping::Field::Enum(e), [], Part::Value) => {
            e.variants.iter().all(|v| v.fields.is_empty()).then_some(e.discriminant.column)
        }
        _ => None,
    }
}

/// The filter of a subquery selecting rows of `model`, and nothing but that.
fn rows_of(query: &stmt::Query, model: ModelId) -> Result<Option<&Expr>> {
    let stmt::ExprSet::Select(select) = &query.body else {
        return unsupported("a subquery that is not a select");
    };

    if query.limit.is_some() || query.order_by.is_some() {
        return unsupported("a subquery with limit or order");
    }

    match &select.source {
        stmt::Source::Model(m) if m.id == model && m.via.is_none() => Ok(select.filter.expr.as_ref()),
        _ => unsupported("a subquery of another model"),
    }
}

fn scope_at(scopes: &[Scope], nesting: usize) -> Result<&Scope> {
    match scopes.len().checked_sub(nesting + 1) {
        Some(i) => Ok(&scopes[i]),
        None => unsupported("a reference to an outer query"),
    }
}
