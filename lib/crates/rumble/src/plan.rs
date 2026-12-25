//! Reads a whole GraphQL selection with one SQL statement.
//!
//! The root resolver of a query walks its selection and compiles it into a
//! single Postgres query: every relation becomes a correlated subquery that
//! aggregates its rows with `json_agg`, so rows, relations and relations of
//! relations come back as one JSON document, in one round trip. Abilities
//! stay in the database: the ability filter of each level is part of its
//! `WHERE`, columns only some rows may show come back as `NULL` on the other
//! rows, and limits, offsets and order apply per parent inside the
//! subqueries.
//!
//! What the compiler cannot express (an expression shape it does not know, a
//! column type it cannot decode) makes the plan [`Unsupported`]; the caller
//! then reads level by level instead (see `loader.rs`), with the same result.
//!
//! [`Unsupported`]: PlanError::Unsupported

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::SelectionField;
use serde_json::Value as Json;
use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;
use toasty_core::schema::db;
use toasty_core::schema::mapping;
use toasty_core::stmt::{self, BinaryOp, Direction, Expr, ExprReference, Type, Value};

use crate::abilities::{ColumnAccess, Resolved};
use crate::loader::{ListArgs, Related, Row, resolve_limit};
use crate::meta::{ColumnMeta, Meta, RelationMeta};
use crate::session::Session;
use crate::{Error, filter, where_input};

/// Why a selection was not read with one statement.
#[derive(Debug)]
pub(crate) enum PlanError {
    /// The planner cannot express this read; read it level by level.
    Unsupported(String),

    Failed(Error),
}

impl From<Error> for PlanError {
    fn from(e: Error) -> Self {
        PlanError::Failed(e)
    }
}

fn unsupported<T>(what: impl Into<String>) -> Result<T, PlanError> {
    Err(PlanError::Unsupported(what.into()))
}

type Result<T, E = PlanError> = std::result::Result<T, E>;

/// A table in scope: its model and SQL alias.
#[derive(Clone)]
struct Scope {
    model: ModelId,
    alias: String,
}

/// How one level's rows are laid out in its JSON arrays.
struct Layout {
    model: ModelId,

    /// Field index of each column, in array order.
    columns: Vec<usize>,

    /// The column mask, when some columns show on some rows only.
    mask: Option<Arc<crate::abilities::Mask>>,

    relations: Vec<Child>,
}

struct Child {
    key: String,
    relation: RelationMeta,
    layout: Layout,

    /// Paging done after the application filters ran, because they can drop
    /// rows the database already counted.
    page: Option<(usize, Option<usize>)>,
}

/// Builds the SQL text and its parameters.
/// A column at the end of a belongs-to path, with the joins to reach it.
struct Path {
    from: String,
    join: String,
    column: String,
    ty: db::Type,
}

struct Compiler<'a> {
    meta: &'a Meta,
    schema: &'a toasty_core::Schema,
    params: Vec<TypedValue>,
    aliases: usize,
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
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

impl<'a> Compiler<'a> {
    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("r{}", self.aliases)
    }

    fn table(&self, model: ModelId) -> String {
        match crate::sql_bridge::split_table_name(&self.schema.table_for(model).name) {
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
    fn output(&self, scope: &Scope, c: &ColumnMeta) -> Result<String> {
        let column = self.column(scope.model, c.index)?;
        let sql = format!("{}.{}", scope.alias, quote(&column.name));
        if !decodable(&c.ty) {
            return unsupported(format!("column type {:?}", c.ty));
        }

        let or_null = |f: String, x: &str| format!("CASE WHEN {x} IS NULL THEN NULL ELSE {f} END");
        let (storage, list) = match &column.storage_ty {
            db::Type::List(inner) => (inner.as_ref(), true),
            other => (other, false),
        };

        let one = |x: &str| -> Result<Option<String>> {
            Ok(match storage {
                db::Type::Custom(name) => match name.as_str() {
                    "timestamp" => Some(iso(x)),
                    "timestamptz" => Some(iso(&format!("({x} AT TIME ZONE 'UTC')"))),
                    // as pg-types reads them
                    "point" => Some(format!("jsonb_build_object('x', ({x})[0], 'y', ({x})[1])::text")),
                    "circle" => Some(format!(
                        "jsonb_build_object('x', (center({x}))[0], 'y', (center({x}))[1], 'radius', radius({x}))::text"
                    )),
                    "bytea" => return unsupported("column type bytea"),
                    // json, dates, times, enums, inet...: their text as the
                    // wire protocol sends it (`::text` differs, e.g. for inet)
                    _ => Some(format!("format('%s', {x})")),
                },
                db::Type::Numeric(_) | db::Type::Json | db::Type::Jsonb | db::Type::Document { .. } => {
                    Some(format!("format('%s', {x})"))
                }
                _ => None,
            })
        };

        Ok(match (one("x")?, list) {
            (None, _) => sql,
            (Some(_), false) => or_null(one(&sql)?.unwrap(), &sql),
            (Some(f), true) => {
                let items = or_null(f, "x");
                let items = format!("ARRAY(SELECT {items} FROM unnest({sql}) WITH ORDINALITY AS u(x, o) ORDER BY o)");
                or_null(items, &sql)
            }
        })
    }

    /// `inner` rows of `relation` belonging to the `outer` row.
    fn join(&self, relation: &RelationMeta, outer: &Scope, inner: &Scope) -> Result<String> {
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
    fn expr(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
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
        if !operands.is_empty() && operands.iter().all(|o| distance(o).is_some()) {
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
        if let Some(term) = marker(&l.pattern, crate::sql_bridge::MATCH) {
            let (lhs, _) = self.operand(&l.expr, scopes, None)?;
            let p = self.param(Value::String(term), Some(&db::Type::Text));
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
        if let Some(term) = marker(&s.prefix, crate::sql_bridge::DISTANCE) {
            let (lhs, _) = self.operand(&s.expr, scopes, None)?;
            let p = self.param(Value::String(term), Some(&db::Type::Text));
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
    fn operand(&mut self, e: &Expr, scopes: &[Scope], hint: Option<&db::Type>) -> Result<(String, Option<db::Type>)> {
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
        let Expr::Reference(ExprReference::Field { nesting, index }) = p.base.as_ref() else {
            return unsupported("a projection of something else than a field");
        };

        let outer = scope_at(scopes, *nesting)?.clone();
        let meta = self.meta;
        let mut steps = vec![*index];
        steps.extend_from_slice(p.projection.as_slice());

        let (last, relations) = steps.split_last().expect("at least the base");
        let mut from = Vec::new();
        let mut current = outer.clone();
        let mut first_join = String::new();
        for (i, step) in relations.iter().enumerate() {
            let Some(r) = meta.model(current.model).relations.iter().find(|r| r.index == *step) else {
                return unsupported("a path through a column");
            };

            if r.many {
                return unsupported("a path through a has-many relation");
            }

            let next = Scope { model: r.target, alias: self.alias() };
            let join = self.join(r, &current, &next)?;
            if i == 0 {
                from.push(format!("{} {}", self.table(r.target), next.alias));
                first_join = join;
            } else {
                from.push(format!("JOIN {} {} ON {join}", self.table(r.target), next.alias));
            }

            current = next;
        }

        let column = self.column(current.model, *last)?;

        Ok(Path {
            from: from.join(" "),
            join: first_join,
            column: format!("{}.{}", current.alias, quote(&column.name)),
            ty: column.storage_ty.clone(),
        })
    }

    /// `EXISTS` for "a related row matches": the relation field of the
    /// current table in a subquery of the related model.
    fn related_exists(&mut self, field: &Expr, query: &stmt::Query, scopes: &[Scope]) -> Result<String> {
        // a relation of the row, or one reached through single relations
        // first (`committee.conference.members`)
        let (nesting, steps) = match field {
            Expr::Reference(ExprReference::Field { nesting, index }) => (*nesting, vec![*index]),
            Expr::Project(p) => match p.base.as_ref() {
                Expr::Reference(ExprReference::Field { nesting, index }) => {
                    let mut steps = vec![*index];
                    steps.extend_from_slice(p.projection.as_slice());
                    (*nesting, steps)
                }
                _ => return unsupported("IN with a subquery on something else than a relation"),
            },
            _ => return unsupported("IN with a subquery on something else than a relation"),
        };

        let outer = scope_at(scopes, nesting)?.clone();
        let mut chain = Vec::new();
        let mut model = outer.model;
        for (i, step) in steps.iter().enumerate() {
            let Some(r) = self.meta.model(model).relations.iter().find(|r| r.index == *step).cloned() else {
                return unsupported("IN with a subquery on a column");
            };

            if r.many && i + 1 < steps.len() {
                return unsupported("a path through a has-many relation");
            }

            model = r.target;
            chain.push(r);
        }

        let r = chain.pop().expect("at least one relation");
        let stmt::ExprSet::Select(select) = &query.body else {
            return unsupported("a subquery that is not a select");
        };

        if query.limit.is_some() || query.order_by.is_some() {
            return unsupported("a subquery with limit or order");
        }

        match &select.source {
            stmt::Source::Model(m) if m.id == r.target && m.via.is_none() => {}
            _ => return unsupported("a subquery of another model"),
        }

        // the single relations on the way, joined in the same subquery
        let mut from = Vec::new();
        let mut joins = Vec::new();
        let mut current = outer;
        for step in &chain {
            let next = Scope { model: step.target, alias: self.alias() };
            joins.push(self.join(step, &current, &next)?);
            from.push(format!("{} {}", self.table(step.target), next.alias));
            current = next;
        }

        let inner = Scope { model: r.target, alias: self.alias() };
        joins.push(self.join(&r, &current, &inner)?);
        from.push(format!("{} {}", self.table(r.target), inner.alias));

        // the subquery's filter sees its row and the query the field is in
        let mut nested = scopes[..scopes.len() - nesting].to_vec();
        nested.push(inner);

        let filter = match &select.filter.expr {
            Some(e) => self.expr(e, &nested)?,
            None => "TRUE".into(),
        };

        Ok(format!("EXISTS (SELECT 1 FROM {} WHERE {} AND {filter})", from.join(", "), joins.join(" AND ")))
    }
}

fn scope_at(scopes: &[Scope], nesting: usize) -> Result<&Scope> {
    match scopes.len().checked_sub(nesting + 1) {
        Some(i) => Ok(&scopes[i]),
        None => unsupported("a reference to an outer query"),
    }
}

/// The search term of a pg_trgm marker (see `sql_bridge`).
fn marker(e: &Expr, prefix: &str) -> Option<String> {
    match e {
        Expr::Value(Value::String(s)) => s.strip_prefix(prefix).map(str::to_string),
        _ => None,
    }
}

fn distance(e: &Expr) -> Option<String> {
    match e {
        Expr::StartsWith(s) => marker(&s.prefix, crate::sql_bridge::DISTANCE),
        _ => None,
    }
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
fn json_array(items: &[String]) -> String {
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

/// One level of a read: what to select and how.
struct Level<'s> {
    model: ModelId,
    filter: Expr,
    order: Vec<(Expr, Direction)>,
    limit: Option<i64>,
    offset: Option<i64>,
    ability: Arc<Resolved>,
    selection: Option<SelectionField<'s>>,

    /// Application filters see the rows before masking: read hidden
    /// columns too (they are hidden after the filters ran).
    unmasked: bool,
}

impl Session {
    /// The caller's `action` ability on `model` as a SQL condition, for the
    /// host's own queries: the row's columns read `<table>."column"`, values
    /// are `$1`, `$2`, ... parameters. Column masks and application
    /// filters are not part of it.
    pub async fn ability_sql(
        &self,
        model: ModelId,
        action: &str,
        table: &str,
    ) -> std::result::Result<(String, Vec<TypedValue>), Error> {
        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(("FALSE".into(), vec![]));
        }

        let schema = self.inner.db.schema().clone();
        let mut c = Compiler { meta: &self.inner.meta, schema: &schema, params: vec![], aliases: 0 };
        let scope = Scope { model, alias: table.to_string() };
        let sql = c.expr(&ability.filter, &[scope]).map_err(|e| match e {
            PlanError::Unsupported(what) => Error::new(format!("this ability can't be written as SQL: {what}")),
            PlanError::Failed(e) => e,
        })?;

        Ok((sql, c.params))
    }

    /// Deletes the rows of `model` matching `filter`, and no others; `None` for
    /// a filter the compiler can't express.
    pub(crate) fn delete_statement(
        &self,
        model: ModelId,
        filter: &Expr,
    ) -> std::result::Result<Option<toasty::sql::Statement>, Error> {
        let schema = self.inner.db.schema().clone();
        let mut c = Compiler { meta: &self.inner.meta, schema: &schema, params: vec![], aliases: 0 };
        let scope = Scope { model, alias: c.alias() };
        let from = format!("{} AS {}", c.table(model), scope.alias);

        let condition = match c.expr(filter, &[scope]) {
            Ok(condition) => condition,
            Err(PlanError::Unsupported(_)) => return Ok(None),
            Err(PlanError::Failed(e)) => return Err(e),
        };

        let statement = toasty::sql::statement(format!("DELETE FROM {from} WHERE {condition}"));
        Ok(Some(c.params.into_iter().fold(statement, |s, p| s.bind_typed(p.value, p.ty))))
    }
}

impl Session {
    /// Reads `model` with the relations `selection` asks for in one
    /// statement. See the module docs.
    pub(crate) async fn read_planned(
        &self,
        model: ModelId,
        args: &ListArgs,
        single: bool,
        selection: &SelectionField<'_>,
        action: &str,
    ) -> Result<Vec<Row>> {
        let ability = self.ability(model, action).await?;
        let filter = filter::and(vec![args.filter.clone().unwrap_or_else(filter::always), ability.filter.clone()]);
        let limit = if single { Some(1) } else { resolve_limit(ability.limit, args.limit, self.inner.default_limit) };
        if matches!(filter, Expr::Value(Value::Bool(false))) || limit == Some(0) {
            return Ok(vec![]);
        }

        let schema = self.inner.db.schema().clone();
        let meta = self.inner.meta.clone();
        let mut c = Compiler { meta: &meta, schema: &schema, params: vec![], aliases: 0 };
        let level = Level {
            model,
            filter,
            order: args.order.clone(),
            limit,
            offset: args.offset,
            ability,
            selection: Some(*selection),
            unmasked: self.inner.abilities.app_filters.contains_key(&(model, action.to_string())),
        };

        let scope = Scope { model, alias: c.alias() };
        let (rows_sql, layout) = Box::pin(self.level(&mut c, level, &scope, &[], None)).await?;
        let sql = format!("SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json)::text FROM ({rows_sql}) t");
        let params = std::mem::take(&mut c.params);
        drop(c);

        // outside transactions, equal statements at the same moment share
        // one round trip (see `batch`)
        let text = match &self.tx {
            None => {
                let window = match (&self.inner.sleep, self.transport) {
                    (Some(sleep), "shared") => Some((sleep, crate::batch::SUBSCRIPTION_WINDOW)),
                    _ => None,
                };

                self.inner.batcher.read(&self.inner.db, sql, params, window).await?
            }
            Some(_) => {
                let mut query = toasty::sql::query(sql).column_types([Type::String]);
                for p in params {
                    query = query.bind_typed(p.value, p.ty);
                }

                let rows = query.exec(&mut self.db()).await.map_err(Error::from)?;
                match rows.into_iter().next() {
                    Some(Value::Record(r)) => match r.fields.into_iter().next() {
                        Some(Value::String(s)) => s,
                        other => {
                            return Err(PlanError::Failed(Error::new(format!("unexpected plan result {other:?}"))));
                        }
                    },
                    other => return Err(PlanError::Failed(Error::new(format!("unexpected plan result {other:?}")))),
                }
            }
        };

        let rows = decode(&self.inner.meta, &layout, &text)?;
        let rows = self.app_filter_unmasked(model, action, rows).await?;
        Box::pin(self.filter_children(&layout, rows)).await.map_err(PlanError::Failed)
    }

    /// The SQL of one level's rows: `SELECT <row> AS r, <position> AS o
    /// FROM ...`, correlated to `parent` for relations.
    async fn level(
        &self,
        c: &mut Compiler<'_>,
        level: Level<'_>,
        scope: &Scope,
        outer: &[Scope],
        parent: Option<(&Scope, &RelationMeta, &Resolved)>,
    ) -> Result<(String, Layout)> {
        let m = c.meta.model(level.model);
        let mut scopes = outer.to_vec();
        scopes.push(scope.clone());

        // the row: columns (masked ones only where visible), then relations
        let mask = match &level.ability.columns {
            ColumnAccess::Masked(mask) => Some(mask.clone()),
            ColumnAccess::All => None,
        };

        let needed = needed_columns(m, &level, parent.map(|(_, r, _)| r));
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
        for child in level.selection.iter().flat_map(|s| s.selection_set()) {
            let Some(relation) = m.relation(child.name()).cloned() else { continue };
            let (item, child) = self.relation_item(c, child, relation, (scope, &scopes), &level.ability).await?;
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
        relation: RelationMeta,
        (scope, scopes): (&Scope, &[Scope]),
        parent_ability: &Resolved,
    ) -> Result<(String, Child)> {
        let key = child.alias().unwrap_or(child.name()).to_string();
        let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
        let args = self.list_args(relation.target, &arguments, None).await?;
        let ability = self.ability(relation.target, &self.inner.read_action).await?;
        let app_filtered =
            self.inner.abilities.app_filters.contains_key(&(relation.target, self.inner.read_action.clone()));

        let limit = resolve_limit(ability.limit, args.limit, self.inner.default_limit);
        let offset = args.offset.filter(|o| *o > 0);
        // related rows only belong to a row if they expose the columns the
        // relation joins on
        let joined = filter::and(relation.target_fields.iter().map(|f| where_input::visible(&ability, *f)).collect());
        let filter = filter::and(vec![
            args.filter.clone().unwrap_or_else(filter::always),
            ability.filter.clone(),
            joined,
            relation.rows(),
        ]);

        let (sql_limit, sql_offset, page) = match (relation.many, app_filtered) {
            (false, _) => (Some(1), None, None),
            (true, false) => (limit, offset, None),
            (true, true) => (None, None, Some((offset.unwrap_or(0) as usize, limit.map(|l| l.max(0) as usize)))),
        };

        let child_scope = Scope { model: relation.target, alias: c.alias() };
        let child_level = Level {
            model: relation.target,
            filter,
            order: args.order.clone(),
            limit: sql_limit,
            offset: sql_offset,
            ability,
            selection: Some(child),
            unmasked: app_filtered,
        };

        let parent = Some((scope, &relation, parent_ability));
        let (rows_sql, layout) = Box::pin(self.level(c, child_level, &child_scope, scopes, parent)).await?;
        let item = if relation.many {
            format!("(SELECT coalesce(json_agg(t.r ORDER BY t.o), '[]'::json) FROM ({rows_sql}) t)")
        } else {
            format!("(SELECT t.r FROM ({rows_sql}) t)")
        };

        Ok((item, Child { key, relation, layout, page }))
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

    Ok(match where_input::visible(&level.ability, col.index) {
        Expr::Value(Value::Bool(true)) => value,
        Expr::Value(Value::Bool(false)) => "NULL".into(),
        v => format!("CASE WHEN {} THEN {value} END", c.expr(&v, scopes)?),
    })
}

/// The level's filter and, for relations, the join to the parent row.
fn row_conditions(
    c: &mut Compiler<'_>,
    level: &Level<'_>,
    scope: &Scope,
    scopes: &[Scope],
    parent: Option<(&Scope, &RelationMeta, &Resolved)>,
) -> Result<Vec<String>> {
    let mut conditions = vec![c.expr(&level.filter, scopes)?];
    if let Some((outer_scope, relation, outer_ability)) = parent {
        conditions.push(c.join(relation, outer_scope, scope)?);

        // a row hiding the columns a relation joins on must not reveal it
        let parent_scopes = &scopes[..scopes.len() - 1];
        for f in &relation.source_fields {
            match where_input::visible(outer_ability, *f) {
                Expr::Value(Value::Bool(true)) => {}
                v => conditions.push(c.expr(&v, parent_scopes)?),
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
        "SELECT {} AS r, {position} AS o FROM {} {} WHERE {}",
        json_array(items),
        c.table(level.model),
        scope.alias,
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
/// sees the rows (custom fields, application filters) or nothing says
/// what is selected.
fn needed_columns(
    m: &crate::meta::ModelMeta,
    level: &Level<'_>,
    parent: Option<&RelationMeta>,
) -> Option<HashSet<usize>> {
    let selection = level.selection?;
    if level.unmasked {
        return None;
    }

    let mut needed: HashSet<usize> = m.primary_key.iter().copied().collect();
    if let Some(r) = parent {
        needed.extend(r.target_fields.iter().copied());
    }

    for field in selection.selection_set() {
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

impl Session {
    /// Which rows the application filters keep, judged on the rows before
    /// their columns are masked (as the level by level read does).
    async fn unmasked_keep(&self, model: ModelId, action: &str, mut rows: Vec<Row>) -> Result<Vec<bool>, Error> {
        for r in rows.iter_mut() {
            r.hidden = None;
        }

        Ok(self.app_filter_keep(model, action, &rows).await?.unwrap_or_else(|| vec![true; rows.len()]))
    }

    async fn app_filter_unmasked(&self, model: ModelId, action: &str, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        if !self.inner.abilities.app_filters.contains_key(&(model, action.to_string())) {
            return Ok(rows);
        }

        let keep = self.unmasked_keep(model, action, rows.clone()).await?;
        Ok(rows.into_iter().zip(keep).filter_map(|(r, k)| k.then_some(r)).collect())
    }

    /// Runs the application filters of related rows, one call per relation
    /// for all parents, and pages what is left.
    async fn filter_children(&self, layout: &Layout, mut rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        for child in &layout.relations {
            // the children of every row, by parent
            let mut flat = Vec::new();
            let mut owners = Vec::new();
            for (i, row) in rows.iter_mut().enumerate() {
                let children = match row.related.remove(&child.key) {
                    Some(Related::Many(list)) => list,
                    Some(Related::One(one)) => one.into_iter().collect(),
                    None => vec![],
                };

                for c in children {
                    owners.push(i);
                    flat.push(Arc::try_unwrap(c).unwrap_or_else(|a| (*a).clone()));
                }
            }

            let filtered =
                self.inner.abilities.app_filters.contains_key(&(child.relation.target, self.inner.read_action.clone()));

            let keep = if filtered {
                self.unmasked_keep(child.relation.target, &self.inner.read_action, flat.clone()).await?
            } else {
                vec![true; flat.len()]
            };

            let (flat, owners): (Vec<Row>, Vec<usize>) =
                flat.into_iter().zip(owners).zip(keep).filter_map(|(pair, k)| k.then_some(pair)).unzip();

            let flat = Box::pin(self.filter_children(&child.layout, flat)).await?;
            let mut grouped: Vec<Vec<Arc<Row>>> = vec![vec![]; rows.len()];
            for (row, owner) in flat.into_iter().zip(owners) {
                grouped[owner].push(Arc::new(row));
            }

            for (row, group) in rows.iter_mut().zip(grouped) {
                let value = if child.relation.many {
                    let it = group.into_iter();

                    Related::Many(match child.page {
                        Some((offset, Some(limit))) => it.skip(offset).take(limit).collect(),
                        Some((offset, None)) => it.skip(offset).collect(),
                        None => it.collect(),
                    })
                } else {
                    Related::One(group.into_iter().next())
                };

                row.related.insert(child.key.clone(), value);
            }
        }

        Ok(rows)
    }
}

/// The rows of the text the statement returned, read straight into rows
/// (no JSON tree in between).
fn decode(meta: &Meta, layout: &Layout, text: &str) -> Result<Vec<Row>> {
    use serde::de::DeserializeSeed;

    let mut de = serde_json::Deserializer::from_str(text);
    let rows = Rows { meta, layout }
        .deserialize(&mut de)
        .map_err(|e| PlanError::Unsupported(format!("decoding the planned result: {e}")))?;

    de.end().map_err(|e| PlanError::Failed(Error::new(e.to_string())))?;
    Ok(rows)
}

struct Rows<'a> {
    meta: &'a Meta,
    layout: &'a Layout,
}

impl<'de> serde::de::DeserializeSeed<'de> for Rows<'_> {
    type Value = Vec<Row>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Vec<Row>, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Rows<'_> {
    type Value = Vec<Row>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a list of rows")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Vec<Row>, A::Error> {
        let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(row) = seq.next_element_seed(OneRow { meta: self.meta, layout: self.layout })? {
            rows.push(row);
        }

        Ok(rows)
    }
}

/// A to-one relation: a row or null.
struct MaybeRow<'a>(OneRow<'a>);

impl<'de> serde::de::DeserializeSeed<'de> for MaybeRow<'_> {
    type Value = Option<Row>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Option<Row>, D::Error> {
        d.deserialize_option(self)
    }
}

impl<'de> serde::de::Visitor<'de> for MaybeRow<'_> {
    type Value = Option<Row>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a row or null")
    }

    fn visit_none<E>(self) -> std::result::Result<Option<Row>, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> std::result::Result<Option<Row>, E> {
        Ok(None)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Option<Row>, D::Error> {
        use serde::de::DeserializeSeed;

        self.0.deserialize(d).map(Some)
    }
}

struct OneRow<'a> {
    meta: &'a Meta,
    layout: &'a Layout,
}

impl<'de> serde::de::DeserializeSeed<'de> for OneRow<'_> {
    type Value = Row;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<Row, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for OneRow<'_> {
    type Value = Row;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a row")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Row, A::Error> {
        use serde::de::Error as _;

        let layout = self.layout;
        let m = self.meta.model(layout.model);
        let mut values = vec![Value::Null; m.field_count];
        for index in &layout.columns {
            let c = m.column_by_index(*index).expect("a column");
            let json: Json = seq.next_element()?.unwrap_or(Json::Null);
            values[*index] = crate::value::from_json_owned(&c.ty, json)
                .map_err(|e| A::Error::custom(format!("`{}`: {}", c.name, e.message())))?;
        }

        let hidden = match &layout.mask {
            None => None,
            Some(mask) => {
                let mut hidden: Vec<bool> = mask.guaranteed.iter().map(|v| !v).collect();
                for (_, cols) in &mask.groups {
                    if seq.next_element::<Option<bool>>()?.flatten() == Some(true) {
                        for c in cols {
                            hidden[*c] = false;
                        }
                    }
                }

                Some(hidden)
            }
        };

        let mut related = HashMap::with_capacity(layout.relations.len());
        for child in &layout.relations {
            let value = if child.relation.many {
                let rows = seq.next_element_seed(Rows { meta: self.meta, layout: &child.layout })?.unwrap_or_default();
                Related::Many(rows.into_iter().map(Arc::new).collect())
            } else {
                let row = seq.next_element_seed(MaybeRow(OneRow { meta: self.meta, layout: &child.layout }))?.flatten();
                Related::One(row.map(Arc::new))
            };

            related.insert(child.key.clone(), value);
        }

        // nothing else is expected; drain anything left to stay in sync
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(Row { model: layout.model, values, hidden, related })
    }
}
