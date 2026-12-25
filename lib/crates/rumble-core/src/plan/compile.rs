//! Compiles Toasty expressions and columns into the SQL of a plan.

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;
use toasty_core::schema::db;
use toasty_core::schema::mapping;
use toasty_core::stmt::{self, BinaryOp, Expr, ExprReference, Type, Value};

use super::{Result, unsupported};
use crate::meta::{ColumnMeta, Meta, RelationMeta};
use crate::{filter, sql_bridge};

/// A table in scope: its model and SQL alias.
#[derive(Clone)]
pub(super) struct Scope {
    pub model: ModelId,
    pub alias: String,
}

/// Builds the SQL text and its parameters.
pub(super) struct Compiler<'a> {
    pub meta: &'a Meta,
    schema: &'a toasty_core::Schema,
    pub params: Vec<TypedValue>,
    aliases: usize,
}

/// A column at the end of a belongs-to path, with the joins to reach it.
struct Path {
    from: String,
    join: String,
    column: String,
    ty: db::Type,
}

impl<'a> Compiler<'a> {
    pub(super) fn new(meta: &'a Meta, schema: &'a toasty_core::Schema) -> Self {
        Self { meta, schema, params: vec![], aliases: 0 }
    }

    /// A table of `model` under a new alias.
    pub(super) fn scope(&mut self, model: ModelId) -> Scope {
        Scope { model, alias: self.alias() }
    }

    /// The table of `scope`, for a `FROM`.
    pub(super) fn from(&self, scope: &Scope) -> String {
        format!("{} {}", self.table(scope.model), scope.alias)
    }

    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("r{}", self.aliases)
    }

    fn table(&self, model: ModelId) -> String {
        match sql_bridge::split_table_name(&self.schema.table_for(model).name) {
            (Some(schema), table) => format!("{}.{}", quote(schema), quote(table)),
            (None, table) => quote(table),
        }
    }

    fn column(&self, model: ModelId, index: usize) -> Result<&'a db::Column> {
        match &self.schema.mapping_for(model).fields[index] {
            mapping::Field::Primitive(p) => Ok(self.schema.db.column(p.column)),
            _ => unsupported("a field that is not a column"),
        }
    }

    fn col(&self, scope: &Scope, index: usize) -> Result<String> {
        Ok(format!("{}.{}", scope.alias, quote(&self.column(scope.model, index)?.name)))
    }

    fn param(&mut self, value: Value, ty: Option<&db::Type>) -> String {
        let ty = match ty {
            Some(ty) if !matches!(value, Value::Null) => ty.clone(),
            _ => infer(&value),
        };

        self.params.push(TypedValue { value, ty });
        format!("${}", self.params.len())
    }

    /// The SQL of a column value as the engine reads it.
    pub(super) fn output(&self, scope: &Scope, c: &ColumnMeta) -> Result<String> {
        let sql = self.col(scope, c.index)?;
        if !decodable(&c.ty) {
            return unsupported(format!("column type {:?}", c.ty));
        }

        let or_null = |f: String, x: &str| format!("CASE WHEN {x} IS NULL THEN NULL ELSE {f} END");

        Ok(match &self.column(scope.model, c.index)?.storage_ty {
            db::Type::List(item) => match as_text(item, "x")? {
                Some(f) => {
                    let item = or_null(f, "x");
                    let items =
                        format!("ARRAY(SELECT {item} FROM unnest({sql}) WITH ORDINALITY AS u(x, o) ORDER BY o)");

                    or_null(items, &sql)
                }
                None => sql,
            },
            storage => match as_text(storage, &sql)? {
                Some(f) => or_null(f, &sql),
                None => sql,
            },
        })
    }

    /// `inner` rows of `relation` belonging to the `outer` row.
    pub(super) fn join(&self, relation: &RelationMeta, outer: &Scope, inner: &Scope) -> Result<String> {
        let parts = relation
            .source_fields
            .iter()
            .zip(&relation.target_fields)
            .map(|(s, t)| Ok(format!("{} = {}", self.col(inner, *t)?, self.col(outer, *s)?)))
            .collect::<Result<Vec<_>>>()?;

        Ok(parts.join(" AND "))
    }

    /// A boolean expression. `scopes` ends with the current table; outer
    /// queries come before it.
    pub(super) fn expr(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        Ok(match e {
            Expr::Value(Value::Bool(true)) => "TRUE".into(),
            Expr::Value(Value::Bool(false)) => "FALSE".into(),
            Expr::And(and) => self.joined(&and.operands, " AND ", "TRUE", scopes)?,
            Expr::Or(or) => self.or(&or.operands, scopes)?,
            Expr::Not(not) => format!("(NOT {})", self.expr(&not.expr, scopes)?),
            Expr::IsNull(n) => {
                let (sql, _) = self.operand(&n.expr, scopes, None)?;
                format!("({sql} IS {}NULL)", if n.negated { "NOT " } else { "" })
            }
            Expr::BinaryOp(b) => self.binary_op(b, scopes)?,
            Expr::InList(i) => self.in_list(i, scopes)?,
            Expr::Like(l) => self.like(l, scopes)?,
            Expr::StartsWith(s) => self.starts_with(s, scopes)?,
            Expr::IsSuperset(s) => {
                let (lhs, rhs) = self.pair(&s.lhs, &s.rhs, scopes)?;
                format!("({lhs} @> {rhs})")
            }
            Expr::Intersects(s) => {
                let (lhs, rhs) = self.pair(&s.lhs, &s.rhs, scopes)?;
                format!("({lhs} && {rhs})")
            }
            Expr::InSubquery(sub) => {
                let sql = self.related_exists(&sub.expr, &sub.query, scopes)?;
                if sub.negated { format!("(NOT {sql})") } else { sql }
            }
            other => return unsupported(format!("expression {}", kind(other))),
        })
    }

    fn or(&mut self, operands: &[Expr], scopes: &[Scope]) -> Result<String> {
        // the summed search distance, in ORDER BY
        if !operands.is_empty() && operands.iter().all(is_distance) {
            let parts = operands.iter().map(|o| self.expr(o, scopes)).collect::<Result<Vec<_>>>()?;
            return Ok(format!("({})", parts.join(" + ")));
        }

        self.joined(operands, " OR ", "FALSE", scopes)
    }

    fn binary_op(&mut self, b: &stmt::ExprBinaryOp, scopes: &[Scope]) -> Result<String> {
        let op = match b.op {
            BinaryOp::Eq => "=",
            BinaryOp::Ne => "<>",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            other => return unsupported(format!("operator {other:?}")),
        };

        match (b.lhs.as_ref(), b.rhs.as_ref()) {
            (Expr::Project(p), v @ Expr::Value(value)) if !value.is_null() => {
                return self.projected_compare(p, op, v, scopes);
            }
            (v @ Expr::Value(value), Expr::Project(p)) if !value.is_null() && matches!(op, "=" | "<>") => {
                return self.projected_compare(p, op, v, scopes);
            }
            _ => {}
        }

        let (lhs, rhs) = self.pair(&b.lhs, &b.rhs, scopes)?;
        Ok(format!("({lhs} {op} {rhs})"))
    }

    fn in_list(&mut self, i: &stmt::ExprInList, scopes: &[Scope]) -> Result<String> {
        let (lhs, ty) = self.operand(&i.expr, scopes, None)?;
        let items: Vec<Value> = match i.list.as_ref() {
            Expr::Value(Value::List(items)) => items.clone(),
            Expr::List(list) => list
                .items
                .iter()
                .map(|e| match e {
                    Expr::Value(v) => Ok(v.clone()),
                    _ => unsupported("an IN list of expressions"),
                })
                .collect::<Result<_>>()?,
            _ => return unsupported("IN with a non-list"),
        };

        if items.is_empty() {
            return Ok("FALSE".into());
        }

        if items.iter().any(|v| matches!(v, Value::Record(_) | Value::List(_))) {
            return unsupported("IN with records");
        }

        let params: Vec<String> = items.into_iter().map(|v| self.param(v, ty.as_ref())).collect();
        Ok(format!("({lhs} IN ({}))", params.join(", ")))
    }

    /// LIKE, or a fuzzy search match (`%`) when the pattern is the marker.
    fn like(&mut self, l: &stmt::ExprLike, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = text(&l.pattern).and_then(sql_bridge::match_term) {
            let (lhs, _) = self.operand(&l.expr, scopes, None)?;
            let p = self.param(Value::String(term.to_string()), Some(&db::Type::Text));
            return Ok(format!("({lhs} % {p})"));
        }

        let (lhs, ty) = self.operand(&l.expr, scopes, None)?;
        let (pattern, _) = self.operand(&l.pattern, scopes, ty.as_ref())?;
        let op = if l.case_insensitive { "ILIKE" } else { "LIKE" };

        Ok(match l.escape {
            None => format!("({lhs} {op} {pattern})"),
            Some(c) => format!("({lhs} {op} {pattern} ESCAPE '{}')", c.to_string().replace('\'', "''")),
        })
    }

    /// starts_with, or a search distance (`<->`) when the prefix is the marker.
    fn starts_with(&mut self, s: &stmt::ExprStartsWith, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = text(&s.prefix).and_then(sql_bridge::distance_term) {
            let (lhs, _) = self.operand(&s.expr, scopes, None)?;
            let p = self.param(Value::String(term.to_string()), Some(&db::Type::Text));
            return Ok(format!("COALESCE({lhs}::text <-> {p}, 1)"));
        }

        let (lhs, ty) = self.operand(&s.expr, scopes, None)?;
        let (prefix, _) = self.operand(&s.prefix, scopes, ty.as_ref())?;
        Ok(format!("starts_with({lhs}, {prefix})"))
    }

    fn joined(&mut self, operands: &[Expr], sep: &str, empty: &str, scopes: &[Scope]) -> Result<String> {
        if operands.is_empty() {
            return Ok(empty.into());
        }

        let parts = operands.iter().map(|o| self.expr(o, scopes)).collect::<Result<Vec<_>>>()?;
        Ok(format!("({})", parts.join(sep)))
    }

    /// Two operands, values typed like the column on the other side.
    fn pair(&mut self, lhs: &Expr, rhs: &Expr, scopes: &[Scope]) -> Result<(String, String)> {
        if matches!(lhs, Expr::Value(_)) {
            let (r, ty) = self.operand(rhs, scopes, None)?;
            let (l, _) = self.operand(lhs, scopes, ty.as_ref())?;
            Ok((l, r))
        } else {
            let (l, ty) = self.operand(lhs, scopes, None)?;
            let (r, _) = self.operand(rhs, scopes, ty.as_ref())?;
            Ok((l, r))
        }
    }

    /// A value: a parameter (typed `hint`), a column or a value reached
    /// through belongs-to relations. Returns the storage type for the other
    /// side of a comparison.
    pub(super) fn operand(
        &mut self,
        e: &Expr,
        scopes: &[Scope],
        hint: Option<&db::Type>,
    ) -> Result<(String, Option<db::Type>)> {
        match e {
            Expr::Value(v) => {
                let hint = match (v, hint) {
                    // an element compared with an array column
                    (Value::List(_), Some(t)) if !matches!(t, db::Type::List(_)) => {
                        Some(db::Type::List(Box::new(t.clone())))
                    }
                    (v, Some(db::Type::List(inner))) if !matches!(v, Value::List(_)) => Some(inner.as_ref().clone()),
                    (_, h) => h.cloned(),
                };

                Ok((self.param(v.clone(), hint.as_ref()), None))
            }
            Expr::Reference(ExprReference::Field { nesting, index }) => {
                let scope = scope_at(scopes, *nesting)?;
                let column = self.column(scope.model, *index)?;
                Ok((format!("{}.{}", scope.alias, quote(&column.name)), Some(column.storage_ty.clone())))
            }
            Expr::Project(p) => self.projected(p, scopes),
            Expr::Length(l) => {
                let (sql, _) = self.operand(&l.expr, scopes, None)?;
                Ok((format!("cardinality({sql})"), Some(db::Type::Integer(8))))
            }
            other => {
                // a boolean expression used as a value
                let sql = self.expr(other, scopes)?;
                Ok((sql, None))
            }
        }
    }

    /// A column reached through single relations: `post.author.name`.
    fn projected(&mut self, p: &stmt::ExprProject, scopes: &[Scope]) -> Result<(String, Option<db::Type>)> {
        let path = self.path(p, scopes)?;
        let sql = format!("(SELECT {} FROM {} WHERE {} LIMIT 1)", path.column, path.from, path.join);
        Ok((sql, Some(path.ty)))
    }

    /// `post.author.name = $1` as `EXISTS (...)`: Postgres turns it into a
    /// semi-join, where the scalar subquery runs once per row.
    fn projected_compare(&mut self, p: &stmt::ExprProject, op: &str, value: &Expr, scopes: &[Scope]) -> Result<String> {
        let path = self.path(p, scopes)?;
        let (v, _) = self.operand(value, scopes, Some(&path.ty))?;
        Ok(format!("EXISTS (SELECT 1 FROM {} WHERE {} AND {} {op} {v})", path.from, path.join, path.column))
    }

    fn path(&mut self, p: &stmt::ExprProject, scopes: &[Scope]) -> Result<Path> {
        let Some((nesting, steps)) = filter::projected_steps(p) else {
            return unsupported("a projection of something else than a field");
        };

        let (last, steps) = steps.split_last().expect("at least the base");
        let mut current = scope_at(scopes, nesting)?.clone();
        let mut from = Vec::new();
        let mut first_join = String::new();
        let Some(relations) = self.follow(current.model, steps) else {
            return unsupported("a path through a column");
        };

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

        Ok(Path {
            from: from.join(" "),
            join: first_join,
            column: self.col(&current, *last)?,
            ty: self.column(current.model, *last)?.storage_ty.clone(),
        })
    }

    /// The relations `steps` lead through from `model` on; `None` when one of
    /// them is a column.
    fn follow(&self, mut model: ModelId, steps: &[usize]) -> Option<Vec<&'a RelationMeta>> {
        let mut relations = Vec::with_capacity(steps.len());
        for step in steps {
            let r = self.meta.model(model).relation_by_index(*step)?;
            model = r.target;
            relations.push(r);
        }

        Some(relations)
    }

    /// `EXISTS` for "a related row matches": the relation field of the
    /// current table in a subquery of the related model.
    fn related_exists(&mut self, field: &Expr, query: &stmt::Query, scopes: &[Scope]) -> Result<String> {
        // a relation of the row, or one reached through single relations
        // first (`committee.conference.members`)
        let Some((nesting, steps)) = filter::steps(field) else {
            return unsupported("IN with a subquery on something else than a relation");
        };

        let mut current = scope_at(scopes, nesting)?.clone();
        let Some(relations) = self.follow(current.model, &steps) else {
            return unsupported("IN with a subquery on a column");
        };

        let (last, before) = relations.split_last().expect("at least one relation");
        if before.iter().any(|r| r.many) {
            return unsupported("a path through a has-many relation");
        }

        let filter = rows_of(query, last.target)?;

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

        let filter = match filter {
            Some(e) => self.expr(e, &nested)?,
            None => "TRUE".into(),
        };

        Ok(format!("EXISTS (SELECT 1 FROM {} WHERE {} AND {filter})", from.join(", "), joins.join(" AND ")))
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

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The SQL reading `x`, a value of a type JSON has no form of its own for, as
/// text. `None` for types that go into JSON as they are.
fn as_text(storage: &db::Type, x: &str) -> Result<Option<String>> {
    let name = match storage {
        db::Type::Custom(name) => name.as_str(),
        db::Type::Numeric(_) | db::Type::Json | db::Type::Jsonb | db::Type::Document { .. } => "",
        _ => return Ok(None),
    };

    Ok(Some(match name {
        "timestamp" => iso(x),
        "timestamptz" => iso(&format!("({x} AT TIME ZONE 'UTC')")),
        // as pg-types reads them
        "point" => format!("jsonb_build_object('x', ({x})[0], 'y', ({x})[1])::text"),
        "circle" => {
            format!("jsonb_build_object('x', (center({x}))[0], 'y', (center({x}))[1], 'radius', radius({x}))::text")
        }
        "bytea" => return unsupported("column type bytea"),
        // json, dates, times, enums, inet...: their text as the wire protocol
        // sends it (`::text` differs, e.g. for inet)
        _ => format!("format('%s', {x})"),
    }))
}

/// The SQL of a timestamp (without time zone) as ISO 8601 text, like the JS
/// driver reads it: years outside 1 to 9999 with a sign and six digits, and
/// `infinity` as it is. Microseconds only when there are some.
fn iso(x: &str) -> String {
    let rest = r#"-MM-DD"T"HH24:MI:SS.US"Z""#;
    format!(
        "CASE WHEN {x} >= '0001-01-01' AND {x} < '10000-01-01' \
         THEN replace(to_char({x}, 'YYYY{rest}'), '000Z', 'Z') \
         WHEN isfinite({x}) THEN to_char(extract(year FROM {x}) + ({x} < '0001-01-01')::int, 'FMSG000000') \
         || replace(to_char({x}, '{rest}'), '000Z', 'Z') ELSE {x}::text END"
    )
}

fn text(e: &Expr) -> Option<&str> {
    match e {
        Expr::Value(Value::String(s)) => Some(s),
        _ => None,
    }
}

/// Whether this is a search distance (see `sql_bridge`), a number.
fn is_distance(e: &Expr) -> bool {
    matches!(e, Expr::StartsWith(s) if text(&s.prefix).and_then(sql_bridge::distance_term).is_some())
}

fn kind(e: &Expr) -> String {
    let debug = format!("{e:?}");
    debug.split(['(', ' ', '{']).next().unwrap_or("?").to_string()
}

fn infer(value: &Value) -> db::Type {
    match value {
        Value::Bool(_) => db::Type::Boolean,
        Value::I8(_) | Value::I16(_) => db::Type::Integer(2),
        Value::I32(_) => db::Type::Integer(4),
        Value::I64(_) => db::Type::Integer(8),
        Value::U8(_) | Value::U16(_) => db::Type::Integer(4),
        Value::U32(_) | Value::U64(_) => db::Type::Integer(8),
        Value::F32(_) => db::Type::Float(4),
        Value::F64(_) => db::Type::Float(8),
        Value::List(items) => db::Type::List(Box::new(items.first().map(infer).unwrap_or(db::Type::Text))),
        _ => db::Type::Text,
    }
}

/// Column types read back from JSON exactly.
fn decodable(ty: &Type) -> bool {
    match ty {
        Type::List(inner) => decodable(inner),
        Type::String
        | Type::Bool
        | Type::I8
        | Type::I16
        | Type::I32
        | Type::I64
        | Type::U8
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::F32
        | Type::F64 => true,
        _ => false,
    }
}

/// `json_build_array` takes at most 100 arguments: longer rows are built
/// from pieces.
pub(super) fn json_array(items: &[String]) -> String {
    if items.is_empty() {
        return "'[]'::json".into();
    }

    // json, not jsonb: Postgres builds json as text, several times faster
    if items.len() <= 90 {
        return format!("json_build_array({})", items.join(", "));
    }

    let parts =
        items.chunks(90).map(|c| format!("jsonb_build_array({})", c.join(", "))).collect::<Vec<_>>().join(" || ");

    format!("({parts})::json")
}
