//! Compiles Toasty expressions into the SQL of a plan.

mod embedded;
mod output;
mod paths;
mod types;

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;
use toasty_core::schema::db;
use toasty_core::stmt::{self, BinaryOp, Expr, ExprReference, Value};

use self::embedded::Compare;
pub(super) use self::output::json_array;
pub(crate) use self::paths::{Part, column_in};
use self::types::{cast_from_text, has_patterns, in_text, infer, is_json, scalar, type_name};
use super::related::merged;
use super::{Result, unsupported};
use crate::engine::abilities::Mask;
use crate::engine::filter::{FieldPath, constant, search};
use crate::engine::heavy::{PlanCount, Text};
use crate::engine::loader::Trigrams;
use crate::engine::meta::{ColumnMeta, Meta, RelationMeta};
use crate::engine::shared::Shared;
use crate::engine::sql_bridge::{self, quoted, unescaped};

/// Postgres counts the parameters of a statement in 16 bits.
const MOST_PARAMETERS: usize = u16::MAX as usize;

/// A table in scope: its model and SQL alias.
#[derive(Clone)]
pub(super) struct Scope {
    pub model: ModelId,
    pub alias: String,
}

/// Builds the SQL text and its parameters.
pub(super) struct Compiler<'a> {
    pub meta: &'a Meta,

    /// Tells which columns a field is stored in.
    schema: &'a toasty_core::Schema,

    /// The values of `$1`, `$2` and so on, in this order.
    pub params: Vec<TypedValue>,

    /// How many tables have an alias so far.
    aliases: usize,

    /// Where the operators of the fuzzy search are; `None` before the first
    /// search.
    trigrams: Option<&'a Trigrams>,

    /// Tells whether the statement is heavy.
    count: PlanCount,
}

/// A side of a comparison.
pub(super) struct Operand {
    pub sql: String,

    /// The type a column is stored as, for the value on the other side.
    ty: Option<db::Type>,
}

impl<'a> Compiler<'a> {
    pub(super) fn new(shared: &'a Shared) -> Self {
        Self {
            meta: &shared.meta,
            schema: shared.db.schema(),
            params: vec![],
            aliases: 0,
            trigrams: shared.search.trigrams.get(),
            count: PlanCount::new(&shared.limits),
        }
    }

    /// The statement with this SQL, and its parameters. More of them than
    /// Postgres takes are the client's mistake, not an error of the database.
    pub(super) fn finish(self, sql: String) -> Result<(Text, Vec<TypedValue>)> {
        if self.params.len() > MOST_PARAMETERS {
            let message = format!(
                "the request compares with {} values, one statement takes at most {MOST_PARAMETERS}",
                self.params.len()
            );
            return Err(crate::engine::Error::bad_request(message).into());
        }

        Ok((Text { sql, heavy: self.count.is_heavy() }, self.params))
    }

    /// Compiles what stands where Postgres makes no joins of its subqueries.
    pub(super) fn unjoinable<T>(&mut self, compile: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = self.count.enter_unjoinable();
        let compiled = compile(self);
        self.count.leave(before);
        compiled
    }

    fn subquery<T>(&mut self, compile: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = self.count.enter_subquery();
        let compiled = compile(self);
        self.count.leave(before);
        compiled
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
            (Some(schema), table) => format!("{}.{}", quoted(&unescaped(schema)), quoted(&unescaped(table))),
            (None, table) => quoted(&unescaped(table)),
        }
    }

    pub(super) fn col(&self, scope: &Scope, index: usize) -> Result<String> {
        Ok(self.named(scope, self.column(scope.model, &[index], Part::Value)?))
    }

    fn named(&self, scope: &Scope, column: &db::Column) -> String {
        format!("{}.{}", scope.alias, quoted(&unescaped(&column.name)))
    }

    fn param(&mut self, value: Value, ty: Option<&db::Type>) -> Result<String> {
        let value = scalar(value)?;
        let known = ty.unwrap_or(&db::Type::Text);
        if let Some(value) = in_text(&value, known) {
            let (cast, ty) = cast_from_text(known)?;
            self.params.push(TypedValue { value, ty });
            return Ok(format!("${}{cast}", self.params.len()));
        }

        let ty = match ty {
            Some(ty) if !matches!(value, Value::Null) => ty.clone(),
            _ => infer(&value),
        };

        self.params.push(TypedValue { value, ty });
        Ok(format!("${}", self.params.len()))
    }

    /// What an `UPDATE` sets a field to.
    pub(super) fn assignment(&mut self, model: ModelId, index: usize, value: &Expr) -> Result<String> {
        if self.meta.model(model).column_by_index(index).is_none_or(ColumnMeta::is_embedded) {
            return unsupported("setting an embedded struct");
        }

        let column = self.column(model, &[index], Part::Value)?;
        let value = match constant(value) {
            Some(value) if value.is_null() => "NULL".into(),
            Some(value) => self.param(value, Some(&column.storage_ty))?,
            None => return unsupported("setting a column to an expression"),
        };

        Ok(format!("{} = {value}", quoted(&unescaped(&column.name))))
    }

    /// `inner` rows of `relation` belonging to the `outer` row.
    pub(super) fn join(&mut self, relation: &RelationMeta, outer: &Scope, inner: &Scope) -> Result<String> {
        let RelationMeta { source_fields, target_fields, junction, .. } = relation;
        let Some(junction) = junction else {
            return self.equal((inner, target_fields), (outer, source_fields));
        };

        let between = self.scope(junction.model);
        let from_outer = self.equal((&between, &junction.source_fields), (outer, source_fields))?;
        let to_inner = self.equal((&between, &junction.target_fields), (inner, target_fields))?;
        self.subquery(|c| Ok(format!("EXISTS (SELECT 1 FROM {} WHERE {from_outer} AND {to_inner})", c.from(&between))))
    }

    /// The fields of one row equal those of another.
    fn equal(&self, (one, fields): (&Scope, &[usize]), (other, others): (&Scope, &[usize])) -> Result<String> {
        let pairs = fields.iter().zip(others);
        let parts = pairs
            .map(|(field, other_field)| Ok(format!("{} = {}", self.col(one, *field)?, self.col(other, *other_field)?)));

        Ok(parts.collect::<Result<Vec<_>>>()?.join(" AND "))
    }

    /// The condition of a `WHERE`. `scopes` ends with the table of its query.
    pub(super) fn filter(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        let before = self.count.enter_query();
        let condition = self.expr(e, scopes);
        self.count.leave(before);
        let condition = condition?;

        Ok(match self.trigrams.and_then(|t| t.threshold).filter(|_| searches(e)) {
            // for this statement only, and on whatever connection it runs. A
            // condition without columns is evaluated before the rows are read.
            Some(threshold) => format!(
                "(SELECT set_config('pg_trgm.similarity_threshold', '{threshold}', true)) IS NOT NULL AND {condition}"
            ),
            None => condition,
        })
    }

    /// Whether the row matches each group of `mask`, to tell hidden from null.
    pub(super) fn mask_items(&mut self, mask: &Mask, scopes: &[Scope]) -> Result<Vec<String>> {
        let groups = mask.groups.iter().map(|group| {
            let shows = self.unjoinable(|c| c.expr(&group.rows, scopes))?;
            Ok(format!("coalesce({shows}, FALSE)"))
        });

        groups.collect()
    }

    /// An operator of pg_trgm, whose schema need not be on the search path.
    fn trigram_operator(&self, operator: &str) -> String {
        match self.trigrams {
            Some(Trigrams { schema, .. }) => format!("OPERATOR({}.{operator})", quoted(schema)),
            _ => operator.to_owned(),
        }
    }

    /// A boolean expression. `scopes` ends with the current table; outer
    /// queries come before it.
    pub(super) fn expr(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        // like Toasty, a condition on the data of a variant asks for the variant
        // as well: a shared column holds the data of others
        let variants: Vec<_> = compared_values(e).into_iter().flat_map(variants_on).collect();
        let condition = self.condition(e, scopes)?;
        if variants.is_empty() {
            return Ok(condition);
        }

        let checks = variants.into_iter().map(|v| self.is_variant(&v.base, v.variant, scopes));
        let checks = checks.collect::<Result<Vec<_>>>()?;
        Ok(format!("({} AND {condition})", checks.join(" AND ")))
    }

    fn condition(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        Ok(match e {
            Expr::Value(Value::Bool(true)) => "TRUE".into(),
            Expr::Value(Value::Bool(false)) => "FALSE".into(),
            Expr::And(and) => self.joined(&and.operands, " AND ", "TRUE", scopes)?,
            Expr::Or(or) => self.or(&or.operands, scopes)?,
            Expr::Not(not) => format!("(NOT {})", self.negated(&not.expr, scopes)?),
            Expr::IsNull(n) => {
                let sql = match FieldPath::to_value(&n.expr) {
                    Some(path) => self.field(path.nesting, &path.steps, Part::Presence, scopes)?.sql,
                    None => self.operand(&n.expr, scopes, None)?.sql,
                };

                format!("({sql} IS {}NULL)", if n.negated { "NOT " } else { "" })
            }
            Expr::IsVariant(v) => self.is_variant(&v.expr, v.variant, scopes)?,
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
            Expr::Between(b) => self.between(b, scopes)?,
            Expr::AnyOp(e) => self.quantified((&e.lhs, e.op, &e.rhs), false, scopes)?,
            Expr::AllOp(e) => self.quantified((&e.lhs, e.op, &e.rhs), true, scopes)?,
            Expr::Exists(e) => self.exists(&e.subquery, scopes)?,
            other => return unsupported(format!("expression {}", kind(other))),
        })
    }

    /// What stands behind a `NOT`. Postgres joins an `EXISTS` there as well, which
    /// an `OR` may become.
    fn negated(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        match e {
            Expr::InSubquery(_) | Expr::Exists(_) | Expr::Or(_) => self.expr(e, scopes),
            e => self.unjoinable(|c| c.expr(e, scopes)),
        }
    }

    fn or(&mut self, operands: &[Expr], scopes: &[Scope]) -> Result<String> {
        match merged(operands).as_deref().unwrap_or(operands) {
            [one] => self.expr(one, scopes),
            operands => self.unjoinable(|c| c.joined(operands, " OR ", "FALSE", scopes)),
        }
    }

    fn binary_op(&mut self, b: &stmt::ExprBinaryOp, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = search::distance_term(b) {
            let column = self.operand(&b.lhs, scopes, None)?.sql;
            let term = self.param(Value::String(term.to_owned()), Some(&db::Type::Text))?;
            return Ok(format!("COALESCE({column}::text {} {term}, 1)", self.trigram_operator("<->")));
        }

        let op = operator(b.op)?;
        if let Some(sql) = self.compared_structs(b, scopes)? {
            return Ok(sql);
        }

        let is_value = |e| constant(e).is_some_and(|value| !value.is_null());
        match (b.lhs.as_ref(), b.rhs.as_ref()) {
            (path @ Expr::Project(_), v) if is_value(v) => {
                return self.path_compare(path, Part::Value, op, v, scopes);
            }
            (v, path @ Expr::Project(_)) if is_value(v) && matches!(b.op, BinaryOp::Eq | BinaryOp::Ne) => {
                return self.path_compare(path, Part::Value, op, v, scopes);
            }
            _ => {}
        }

        let (lhs, rhs) = self.pair(&b.lhs, &b.rhs, scopes)?;
        Ok(format!("({lhs} {op} {rhs})"))
    }

    /// A struct of several columns next to a value, on either side.
    fn compared_structs(&mut self, b: &stmt::ExprBinaryOp, scopes: &[Scope]) -> Result<Option<String>> {
        let compare = match b.op {
            BinaryOp::Eq => Compare::Equal,
            BinaryOp::Ne => Compare::Unequal,
            _ => return Ok(None),
        };

        for (path, value) in [(&b.lhs, &b.rhs), (&b.rhs, &b.lhs)] {
            if let Some(value) = constant(value)
                && let Some(sql) = self.compare_struct(path, compare, &value, scopes)?
            {
                return Ok(Some(sql));
            }
        }

        Ok(None)
    }

    /// `value = ANY(list)`, or `ALL`.
    fn quantified(
        &mut self,
        (value, op, list): (&Expr, BinaryOp, &Expr),
        all: bool,
        scopes: &[Scope],
    ) -> Result<String> {
        let list = self.operand(list, scopes, None)?;
        let value = self.operand(value, scopes, list.ty.as_ref())?.sql;
        Ok(format!("({value} {} {}({}))", operator(op)?, if all { "ALL" } else { "ANY" }, list.sql))
    }

    fn between(&mut self, b: &stmt::ExprBetween, scopes: &[Scope]) -> Result<String> {
        let above = Expr::binary_op((*b.expr).clone(), BinaryOp::Ge, (*b.low).clone());
        let below = Expr::binary_op((*b.expr).clone(), BinaryOp::Le, (*b.high).clone());
        self.joined(&[above, below], " AND ", "TRUE", scopes)
    }

    fn in_list(&mut self, i: &stmt::ExprInList, scopes: &[Scope]) -> Result<String> {
        let Some(Value::List(items)) = constant(&i.list) else {
            return unsupported("IN with something else than a list of values");
        };

        if items.is_empty() {
            return Ok("FALSE".into());
        }

        if let Expr::Record(columns) = i.expr.as_ref() {
            return self.in_records(&columns.fields, items, scopes);
        }

        let structs = items.iter().map(|item| self.compare_struct(&i.expr, Compare::Equal, item, scopes));
        if let Some(equal) = structs.collect::<Result<Option<Vec<_>>>>()? {
            return Ok(format!("({})", equal.join(" OR ")));
        }

        let Operand { sql: lhs, ty } = self.compared(&i.expr, scopes, None)?;
        // Postgres takes an array of arrays for a single one
        if matches!(ty, Some(db::Type::List(_))) {
            let equals = items
                .into_iter()
                .map(|item| Ok(format!("{lhs} = {}", self.operand(&Expr::Value(item), scopes, ty.as_ref())?.sql)));

            return Ok(format!("({})", equals.collect::<Result<Vec<_>>>()?.join(" OR ")));
        }

        // one parameter, whatever the number of values: Postgres takes 65,535
        if items.len() > 1
            && let Some(ty) = &ty
            && let Some(name) = type_name(ty)
        {
            let list = self.list_param(items, ty, &name, false)?;
            return Ok(format!("({lhs} = ANY({list}))"));
        }

        let params = items.into_iter().map(|v| self.param(v, ty.as_ref())).collect::<Result<Vec<_>>>()?;
        Ok(format!("({lhs} IN ({}))", params.join(", ")))
    }

    /// `(a, b) IN ((1, 2), (3, 4))` with a parameter per column.
    fn in_records(&mut self, columns: &[Expr], records: Vec<Value>, scopes: &[Scope]) -> Result<String> {
        let mut lists = vec![Vec::with_capacity(records.len()); columns.len()];
        for record in records {
            let Value::Record(record) = record else { return unsupported("a record compared with one value") };
            for (list, value) in lists.iter_mut().zip(record.fields) {
                list.push(value);
            }
        }

        let mut names = Vec::new();
        let mut params = Vec::new();
        for (column, values) in columns.iter().zip(lists) {
            let Operand { sql, ty: Some(ty) } = self.operand(column, scopes, None)? else {
                return unsupported("a record of something else than columns");
            };

            let Some(name) = type_name(&ty) else { return unsupported(format!("a list of {ty:?}")) };
            names.push(sql);
            params.push(self.list_param(values, &ty, &name, true)?);
        }

        Ok(format!("(({}) IN (SELECT * FROM unnest({})))", names.join(", "), params.join(", ")))
    }

    /// One parameter with all of `values`, which a column of type `ty`, called
    /// `name` in SQL, is compared with. What needs no cast has one if `cast`.
    fn list_param(&mut self, values: Vec<Value>, ty: &db::Type, name: &str, cast: bool) -> Result<String> {
        let one = |value| scalar(value).map(|value| in_text(&value, ty).unwrap_or(value));
        let values = values.into_iter().map(one).collect::<Result<Vec<_>>>()?;
        let is_text = values.iter().all(|v| matches!(v, Value::String(_) | Value::Null));
        // drivers don't know every type, but all know lists of text
        let sent = if is_text { db::Type::Text } else { ty.clone() };
        let through = if is_text && name != "text" { "::text[]" } else { "" };

        self.params.push(TypedValue { value: Value::List(values), ty: db::Type::List(Box::new(sent)) });
        let param = format!("${}", self.params.len());
        Ok(if name == "text" && !cast { param } else { format!("{param}{through}::{name}[]") })
    }

    /// `LIKE`, or `%` for a match of the fuzzy search.
    fn like(&mut self, l: &stmt::ExprLike, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = search::match_term(l) {
            let lhs = self.operand(&l.expr, scopes, None)?.sql;
            let p = self.param(Value::String(term.to_string()), Some(&db::Type::Text))?;
            return Ok(format!("({lhs} {} {p})", self.trigram_operator("%")));
        }

        let Operand { sql: mut lhs, mut ty } = self.operand(&l.expr, scopes, None)?;
        if ty.as_ref().is_some_and(|ty| !has_patterns(ty)) {
            lhs.push_str("::text");
            ty = Some(db::Type::Text);
        }

        let pattern = self.operand(&l.pattern, scopes, ty.as_ref())?.sql;
        let op = if l.case_insensitive { "ILIKE" } else { "LIKE" };

        Ok(match l.escape {
            None => format!("({lhs} {op} {pattern})"),
            Some(c) => format!("({lhs} {op} {pattern} ESCAPE '{}')", c.to_string().replace('\'', "''")),
        })
    }

    fn starts_with(&mut self, s: &stmt::ExprStartsWith, scopes: &[Scope]) -> Result<String> {
        let Operand { sql: lhs, ty } = self.operand(&s.expr, scopes, None)?;
        let prefix = self.operand(&s.prefix, scopes, ty.as_ref())?.sql;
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
        if constant(lhs).is_some() {
            let rhs = self.compared(rhs, scopes, None)?;
            Ok((self.compared(lhs, scopes, rhs.ty.as_ref())?.sql, rhs.sql))
        } else {
            let lhs = self.compared(lhs, scopes, None)?;
            let rhs = self.compared(rhs, scopes, lhs.ty.as_ref())?;
            Ok((lhs.sql, rhs.sql))
        }
    }

    /// [`operand`](Self::operand) of a comparison or an order, which Postgres
    /// has for `jsonb` but not for `json`.
    pub(super) fn compared(&mut self, e: &Expr, scopes: &[Scope], hint: Option<&db::Type>) -> Result<Operand> {
        let operand = self.operand(e, scopes, hint)?;
        if !operand.ty.as_ref().is_some_and(is_json) {
            return Ok(operand);
        }

        Ok(Operand { sql: format!("{}::jsonb", operand.sql), ty: Some(db::Type::Custom("jsonb".into())) })
    }

    /// A value: a parameter (typed `hint`), a column or a value reached
    /// through belongs-to relations.
    pub(super) fn operand(&mut self, e: &Expr, scopes: &[Scope], hint: Option<&db::Type>) -> Result<Operand> {
        if let Some(value) = constant(e) {
            let hint = match (&value, hint) {
                // an element compared with an array column
                (Value::List(_), Some(t)) if !matches!(t, db::Type::List(_)) => {
                    Some(db::Type::List(Box::new(t.clone())))
                }
                (v, Some(db::Type::List(inner))) if !matches!(v, Value::List(_)) => Some(inner.as_ref().clone()),
                (_, h) => h.cloned(),
            };

            return Ok(Operand { sql: self.param(value, hint.as_ref())?, ty: None });
        }

        match e {
            Expr::Reference(ExprReference::Field { nesting, index }) => {
                self.field(*nesting, &[*index], Part::Value, scopes)
            }
            Expr::Project(_) => match FieldPath::to_value(e) {
                Some(path) => self.field(path.nesting, &path.steps, Part::Value, scopes),
                None => unsupported("a projection of something else than a field"),
            },
            Expr::Length(l) => {
                let list = self.operand(&l.expr, scopes, None)?;
                Ok(Operand { sql: format!("cardinality({})", list.sql), ty: Some(db::Type::Integer(8)) })
            }
            // a boolean expression used as a value
            other => Ok(Operand { sql: self.expr(other, scopes)?, ty: None }),
        }
    }
}

/// Whether a condition has a fuzzy search in it.
fn searches(e: &Expr) -> bool {
    match e {
        Expr::And(e) => e.operands.iter().any(searches),
        Expr::Or(e) => e.operands.iter().any(searches),
        Expr::Like(l) => search::match_term(l).is_some(),
        _ => false,
    }
}

/// The values a condition is about.
fn compared_values(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::IsNull(n) => vec![&n.expr],
        Expr::IsVariant(v) => vec![&v.expr],
        Expr::BinaryOp(b) => vec![&b.lhs, &b.rhs],
        Expr::InList(i) => vec![&i.expr],
        Expr::Like(l) => vec![&l.expr],
        Expr::StartsWith(s) => vec![&s.expr],
        Expr::IsSuperset(s) => vec![&s.lhs, &s.rhs],
        Expr::Intersects(s) => vec![&s.lhs, &s.rhs],
        _ => vec![],
    }
}

/// The variants whose data the path to a value leads through.
fn variants_on(value: &Expr) -> Vec<&stmt::ExprVariant> {
    match value {
        Expr::Length(l) => variants_on(&l.expr),
        Expr::Project(p) => variants_on(&p.base),
        Expr::Variant(v) => [variants_on(&v.base), vec![v]].concat(),
        _ => vec![],
    }
}

fn operator(op: BinaryOp) -> Result<&'static str> {
    Ok(match op {
        BinaryOp::Eq => "=",
        BinaryOp::Ne => "<>",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Add => "+",
        other => return unsupported(format!("operator {other:?}")),
    })
}

fn kind(e: &Expr) -> String {
    let debug = format!("{e:?}");
    debug.split(['(', ' ', '{']).next().unwrap_or("?").to_string()
}
