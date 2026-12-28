//! Compiles Toasty expressions and columns into the SQL of a plan.

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::{ModelId, VariantId};
use toasty_core::schema::db;
use toasty_core::schema::mapping;
use toasty_core::stmt::{self, BinaryOp, Expr, ExprReference, Type, Value};

use super::related::merged;
use super::{Result, unsupported};
use crate::abilities::Mask;
use crate::filter::constant;
use crate::heavy::{PlanCount, Text};
use crate::meta::{ColumnMeta, EmbeddedMeta, EmbeddedShape, Meta, RelationMeta, ScalarKind};
use crate::shared::Trigrams;
use crate::sql_bridge::unescaped;
use crate::value::text;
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

    /// Where the operators of the fuzzy search are; `None` before the first
    /// search.
    trigrams: Option<&'a Trigrams>,

    count: PlanCount,
}

/// A column at the end of a path.
struct Path {
    /// The tables of the belongs-to relations it follows, and what joins them
    /// to the row the path starts from.
    related: Option<(String, String)>,

    column: String,
    ty: db::Type,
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
    pub(super) fn new(meta: &'a Meta, schema: &'a toasty_core::Schema, trigrams: Option<&'a Trigrams>) -> Self {
        Self { meta, schema, params: vec![], aliases: 0, trigrams, count: PlanCount::default() }
    }

    /// The statement with this SQL, and its parameters.
    pub(super) fn finish(self, sql: String) -> (Text, Vec<TypedValue>) {
        (Text { sql, heavy: self.count.is_heavy() }, self.params)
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
            (Some(schema), table) => format!("{}.{}", quote(&unescaped(schema)), quote(&unescaped(table))),
            (None, table) => quote(&unescaped(table)),
        }
    }

    /// The database column at `steps`: a field of `model`, and from there the
    /// way into an embedded struct.
    fn column(&self, model: ModelId, steps: &[usize], part: Part) -> Result<&'a db::Column> {
        let [index, inside @ ..] = steps else { return unsupported("a path that ends on a relation") };
        match column_in(&self.schema.mapping_for(model).fields[*index], inside, part) {
            Some(column) => Ok(self.schema.db.column(column)),
            None => unsupported("a field that is not one column"),
        }
    }

    fn col(&self, scope: &Scope, index: usize) -> Result<String> {
        Ok(self.named(scope, self.column(scope.model, &[index], Part::Value)?))
    }

    fn named(&self, scope: &Scope, column: &db::Column) -> String {
        format!("{}.{}", scope.alias, quote(&unescaped(&column.name)))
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

    /// The SQL of a column value as the engine reads it (see
    /// [`ColumnMeta::read_planned`]).
    pub(super) fn output(&self, scope: &Scope, c: &ColumnMeta) -> Result<String> {
        self.output_of(scope, &self.schema.mapping_for(scope.model).fields[c.index], c)
    }

    /// [`output`](Self::output) of a column or a field of an embedded struct,
    /// kept as `field` says.
    fn output_of(&self, scope: &Scope, field: &mapping::Field, c: &ColumnMeta) -> Result<String> {
        if let ScalarKind::Embedded(i) = c.kind {
            let field = (0..c.wrapped).try_fold(field, |field, _| field.as_struct()?.fields.first());
            return self.output_embedded(scope, field, &self.meta.embedded[i]);
        }

        let Some(column) = column_in(field, &[], Part::Value) else {
            return unsupported("a field that is not one column");
        };

        let column = self.schema.db.column(column);
        let sql = self.named(scope, column);
        if !decodable(&c.ty) {
            return unsupported(format!("column type {:?}", c.ty));
        }

        let or_null = |f: String, x: &str| format!("CASE WHEN {x} IS NULL THEN NULL ELSE {f} END");

        Ok(match &column.storage_ty {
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

    /// The fields of an embedded struct as an array. For an enum with data, the
    /// variant and then its fields, or the variant alone when it has none.
    fn output_embedded(
        &self,
        scope: &Scope,
        field: Option<&mapping::Field>,
        embedded: &EmbeddedMeta,
    ) -> Result<String> {
        let named = |id| self.named(scope, self.schema.db.column(id));
        let outputs = |fields: &[mapping::Field], columns: &[ColumnMeta]| {
            columns.iter().map(|c| self.output_of(scope, &fields[c.index], c)).collect::<Result<Vec<_>>>()
        };

        match (field, &embedded.shape) {
            (Some(mapping::Field::Struct(s)), EmbeddedShape::Struct(columns)) => {
                let fields = json_array(&outputs(&s.fields, columns)?);

                Ok(match s.presence {
                    Some(presence) => format!("CASE WHEN {} IS NULL THEN NULL ELSE {fields} END", named(presence)),
                    None => fields,
                })
            }
            (Some(mapping::Field::Enum(e)), EmbeddedShape::Enum { variants, .. }) => {
                let stored = named(e.discriminant.column);
                let mut cases = String::new();
                for v in variants {
                    let Some(mapped) = e.variants.iter().find(|m| m.discriminant == v.stored) else {
                        return unsupported("a variant without columns");
                    };

                    let items = [vec![stored.clone()], outputs(&mapped.fields, &v.fields)?].concat();
                    cases.push_str(&format!(" WHEN {stored} = {} THEN {}", literal(&v.stored)?, json_array(&items)));
                }

                Ok(format!("CASE{cases} ELSE to_json({stored}) END"))
            }
            _ => unsupported("an embedded struct in a JSON column"),
        }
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

    /// The condition of a `WHERE`. `scopes` ends with the table of its query.
    pub(super) fn filter(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        let condition = self.expr(e, scopes)?;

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
        mask.groups
            .iter()
            .map(|(group, _)| {
                let shows = self.unjoinable(|c| c.expr(group, scopes))?;
                Ok(format!("coalesce({shows}, FALSE)"))
            })
            .collect()
    }

    /// An operator of pg_trgm, whose schema need not be on the search path.
    fn trigram_operator(&self, operator: &str) -> String {
        match self.trigrams {
            Some(Trigrams { schema: Some(schema), .. }) => format!("OPERATOR({}.{operator})", quote(schema)),
            _ => operator.to_owned(),
        }
    }

    /// A boolean expression. `scopes` ends with the current table; outer
    /// queries come before it.
    pub(super) fn expr(&mut self, e: &Expr, scopes: &[Scope]) -> Result<String> {
        // like Toasty, a condition on the data of a variant asks for the variant
        // as well: a shared column holds the data of others
        let variants: Vec<_> = compared(e).into_iter().flat_map(variants_on).collect();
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
            Expr::Not(not) => format!("(NOT {})", self.unjoinable(|c| c.expr(&not.expr, scopes))?),
            Expr::IsNull(n) => {
                let sql = match filter::value_steps(&n.expr) {
                    Some((nesting, steps)) => self.field(nesting, &steps, Part::Presence, scopes)?.0,
                    None => self.operand(&n.expr, scopes, None)?.0,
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
            other => return unsupported(format!("expression {}", kind(other))),
        })
    }

    fn or(&mut self, operands: &[Expr], scopes: &[Scope]) -> Result<String> {
        // the summed search distance, in ORDER BY
        if !operands.is_empty() && operands.iter().all(is_distance) {
            let parts = operands.iter().map(|o| self.expr(o, scopes)).collect::<Result<Vec<_>>>()?;
            return Ok(format!("({})", parts.join(" + ")));
        }

        match merged(operands).as_deref().unwrap_or(operands) {
            [one] => self.expr(one, scopes),
            operands => self.unjoinable(|c| c.joined(operands, " OR ", "FALSE", scopes)),
        }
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

        let is_value = |e| constant(e).is_some_and(|value| !value.is_null());
        match (b.lhs.as_ref(), b.rhs.as_ref()) {
            (path @ Expr::Project(_), v) if is_value(v) => {
                return self.path_compare(path, Part::Value, op, v, scopes);
            }
            (v, path @ Expr::Project(_)) if is_value(v) && matches!(op, "=" | "<>") => {
                return self.path_compare(path, Part::Value, op, v, scopes);
            }
            _ => {}
        }

        let (lhs, rhs) = self.pair(&b.lhs, &b.rhs, scopes)?;
        Ok(format!("({lhs} {op} {rhs})"))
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

        let (lhs, ty) = self.compared(&i.expr, scopes, None)?;
        // Postgres takes an array of arrays for a single one
        if matches!(ty, Some(db::Type::List(_))) {
            let equals = items.into_iter().map(|item| {
                let (item, _) = self.operand(&Expr::Value(item), scopes, ty.as_ref())?;
                Ok(format!("{lhs} = {item}"))
            });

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
            let (sql, Some(ty)) = self.operand(column, scopes, None)? else {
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

    /// LIKE, or a fuzzy search match (`%`) when the pattern is the marker.
    fn like(&mut self, l: &stmt::ExprLike, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = text_of(&l.pattern).and_then(sql_bridge::match_term) {
            let (lhs, _) = self.operand(&l.expr, scopes, None)?;
            let p = self.param(Value::String(term.to_string()), Some(&db::Type::Text))?;
            return Ok(format!("({lhs} {} {p})", self.trigram_operator("%")));
        }

        let (mut lhs, mut ty) = self.operand(&l.expr, scopes, None)?;
        if ty.as_ref().is_some_and(|ty| !has_patterns(ty)) {
            lhs.push_str("::text");
            ty = Some(db::Type::Text);
        }

        let (pattern, _) = self.operand(&l.pattern, scopes, ty.as_ref())?;
        let op = if l.case_insensitive { "ILIKE" } else { "LIKE" };

        Ok(match l.escape {
            None => format!("({lhs} {op} {pattern})"),
            Some(c) => format!("({lhs} {op} {pattern} ESCAPE '{}')", c.to_string().replace('\'', "''")),
        })
    }

    /// starts_with, or a search distance (`<->`) when the prefix is the marker.
    fn starts_with(&mut self, s: &stmt::ExprStartsWith, scopes: &[Scope]) -> Result<String> {
        if let Some(term) = text_of(&s.prefix).and_then(sql_bridge::distance_term) {
            let (lhs, _) = self.operand(&s.expr, scopes, None)?;
            let p = self.param(Value::String(term.to_string()), Some(&db::Type::Text))?;
            return Ok(format!("COALESCE({lhs}::text {} {p}, 1)", self.trigram_operator("<->")));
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
        if constant(lhs).is_some() {
            let (r, ty) = self.compared(rhs, scopes, None)?;
            let (l, _) = self.compared(lhs, scopes, ty.as_ref())?;
            Ok((l, r))
        } else {
            let (l, ty) = self.compared(lhs, scopes, None)?;
            let (r, _) = self.compared(rhs, scopes, ty.as_ref())?;
            Ok((l, r))
        }
    }

    /// [`operand`](Self::operand) of a comparison or an order, which Postgres
    /// has for `jsonb` but not for `json`.
    pub(super) fn compared(
        &mut self,
        e: &Expr,
        scopes: &[Scope],
        hint: Option<&db::Type>,
    ) -> Result<(String, Option<db::Type>)> {
        let (sql, ty) = self.operand(e, scopes, hint)?;
        Ok(match ty {
            Some(ty) if is_json(&ty) => (format!("{sql}::jsonb"), Some(db::Type::Custom("jsonb".into()))),
            ty => (sql, ty),
        })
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
        if let Some(value) = constant(e) {
            let hint = match (&value, hint) {
                // an element compared with an array column
                (Value::List(_), Some(t)) if !matches!(t, db::Type::List(_)) => {
                    Some(db::Type::List(Box::new(t.clone())))
                }
                (v, Some(db::Type::List(inner))) if !matches!(v, Value::List(_)) => Some(inner.as_ref().clone()),
                (_, h) => h.cloned(),
            };

            return Ok((self.param(value, hint.as_ref())?, None));
        }

        match e {
            Expr::Reference(ExprReference::Field { nesting, index }) => {
                let (sql, ty) = self.field(*nesting, &[*index], Part::Value, scopes)?;
                Ok((sql, Some(ty)))
            }
            Expr::Project(_) => match filter::value_steps(e) {
                Some((nesting, steps)) => {
                    let (sql, ty) = self.field(nesting, &steps, Part::Value, scopes)?;
                    Ok((sql, Some(ty)))
                }
                None => unsupported("a projection of something else than a field"),
            },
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

    /// A column of a row in scope, or one reached through single relations:
    /// `post.author.name`.
    fn field(&mut self, nesting: usize, steps: &[usize], part: Part, scopes: &[Scope]) -> Result<(String, db::Type)> {
        let path = self.path(nesting, steps, part, scopes)?;
        let sql = match &path.related {
            Some((from, join)) => format!("(SELECT {} FROM {from} WHERE {join} LIMIT 1)", path.column),
            None => path.column,
        };

        Ok((sql, path.ty))
    }

    /// `post.author.name = $1` as `EXISTS (...)`: Postgres turns it into a
    /// semi-join, where the scalar subquery runs once per row.
    fn path_compare(&mut self, path: &Expr, part: Part, op: &str, value: &Expr, scopes: &[Scope]) -> Result<String> {
        let Some((nesting, steps)) = filter::value_steps(path) else {
            return unsupported("a projection of something else than a field");
        };

        let mut path = self.path(nesting, &steps, part, scopes)?;
        if is_json(&path.ty) {
            path.column.push_str("::jsonb");
            path.ty = db::Type::Custom("jsonb".into());
        }

        let (v, _) = self.operand(value, scopes, Some(&path.ty))?;
        let condition = format!("{} {op} {v}", path.column);

        Ok(match path.related {
            Some((from, join)) => format!("EXISTS (SELECT 1 FROM {from} WHERE {join} AND {condition})"),
            None => format!("({condition})"),
        })
    }

    /// The enum at the end of a path has a variant.
    fn is_variant(&mut self, path: &Expr, variant: VariantId, scopes: &[Scope]) -> Result<String> {
        let variants = &self.schema.app.model(variant.model).as_embedded_enum_unwrap().variants;
        let stored = Expr::Value(variants[variant.index].discriminant.clone());
        self.path_compare(path, Part::Presence, "=", &stored, scopes)
    }

    fn path(&mut self, nesting: usize, steps: &[usize], part: Part, scopes: &[Scope]) -> Result<Path> {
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

        Ok(Path {
            related: (!from.is_empty()).then(|| (from.join(" "), first_join)),
            column: self.named(&current, column),
            ty: column.storage_ty.clone(),
        })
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
        let (relations, []) = self.meta.split_path(current.model, &steps) else {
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
            Some(e) => self.subquery(|c| c.expr(e, &nested))?,
            None => self.subquery(|_| Ok("TRUE".into()))?,
        };

        Ok(format!("EXISTS (SELECT 1 FROM {} WHERE {} AND {filter})", from.join(", "), joins.join(" AND ")))
    }
}

/// Whether a condition has a fuzzy search in it.
fn searches(e: &Expr) -> bool {
    match e {
        Expr::And(e) => e.operands.iter().any(searches),
        Expr::Or(e) => e.operands.iter().any(searches),
        Expr::Like(l) => text_of(&l.pattern).and_then(sql_bridge::match_term).is_some(),
        _ => false,
    }
}

/// Whether Postgres compares values of this type with patterns itself. It has no
/// `LIKE` for a `uuid`, a `time` or an `inet`, while `citext` has one of its own.
fn has_patterns(ty: &db::Type) -> bool {
    match ty {
        db::Type::Text | db::Type::VarChar(_) => true,
        db::Type::Custom(name) => name == "citext",
        _ => false,
    }
}

/// Postgres' name for a type, `None` for one it isn't safe to cast to.
fn type_name(ty: &db::Type) -> Option<String> {
    Some(match ty {
        db::Type::Boolean => "bool".into(),
        db::Type::Integer(1 | 2) | db::Type::UnsignedInteger(1) => "int2".into(),
        db::Type::Integer(4) | db::Type::UnsignedInteger(2) => "int4".into(),
        db::Type::Integer(8) | db::Type::UnsignedInteger(4 | 8) => "int8".into(),
        db::Type::Float(4) => "float4".into(),
        db::Type::Float(8) => "float8".into(),
        db::Type::Text | db::Type::VarChar(_) => "text".into(),
        db::Type::Uuid => "uuid".into(),
        // without precision, which would round
        db::Type::Numeric(_) => "numeric".into(),
        db::Type::Timestamp(_) => "timestamptz".into(),
        db::Type::DateTime(_) => "timestamp".into(),
        db::Type::Date => "date".into(),
        db::Type::Time(_) => "time".into(),
        db::Type::Blob | db::Type::Binary(_) => "bytea".into(),
        db::Type::Cidr => "cidr".into(),
        db::Type::Inet => "inet".into(),
        db::Type::MacAddr => "macaddr".into(),
        db::Type::MacAddr8 => "macaddr8".into(),
        db::Type::Enum(e) => quote(e.name.as_ref()?),
        // `bit` alone means `bit(1)`
        db::Type::Custom(name) if name != "bit" && !name.contains('(') => name.clone(),
        _ => return None,
    })
}

/// The values a condition is about.
fn compared(e: &Expr) -> Vec<&Expr> {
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
        // the data of a variant, see `filter::value_steps`
        (mapping::Field::Enum(e), [variant, field, inside @ ..], _) => {
            column_in(e.variants.get(variant.checked_sub(1)?)?.fields.get(*field)?, inside, part)
        }
        (mapping::Field::Enum(e), [], Part::Value) => {
            e.variants.iter().all(|v| v.fields.is_empty()).then_some(e.discriminant.column)
        }
        _ => None,
    }
}

/// A value a single column holds, taken out of its newtypes.
fn scalar(value: Value) -> Result<Value> {
    match value {
        Value::Record(record) if record.fields.len() == 1 => {
            scalar(record.fields.into_iter().next().unwrap_or_default())
        }
        Value::Record(_) | Value::Object(_) => unsupported("a value of several columns"),
        value => Ok(value),
    }
}

/// A value JSON has no form for, or a list of them, as text for a column of type
/// `ty`: drivers don't know every type, but all know text. `None` for any other.
fn in_text(value: &Value, ty: &db::Type) -> Option<Value> {
    match (value, ty) {
        (Value::List(items), db::Type::List(ty)) => {
            let texts: Vec<_> = items.iter().map(|item| in_text(item, ty)).collect();
            let is_known = texts.iter().all(Option::is_none);
            let items = texts.into_iter().zip(items).map(|(text, item)| text.unwrap_or_else(|| item.clone()));
            (!is_known).then(|| Value::List(items.collect()))
        }
        (value, ty) => {
            let is_time = matches!(ty, db::Type::Timestamp(_) | db::Type::DateTime(_));
            text::sent(value, is_time).map(Value::String)
        }
    }
}

/// The cast of a parameter with the text of a `ty`, and its own type.
fn cast_from_text(ty: &db::Type) -> Result<(String, db::Type)> {
    let (item, list) = match ty {
        db::Type::List(item) => (item.as_ref(), "[]"),
        ty => (ty, ""),
    };

    let Some(name) = type_name(item) else { return unsupported(format!("a value of type {ty:?}")) };
    let cast = if name == "text" { String::new() } else { format!("::text{list}::{name}{list}") };
    let text = if list.is_empty() { db::Type::Text } else { db::Type::List(Box::new(db::Type::Text)) };
    Ok((cast, text))
}

/// The stored value of an enum variant.
fn literal(value: &Value) -> Result<String> {
    match value {
        Value::I64(n) => Ok(n.to_string()),
        Value::String(s) => Ok(format!("'{}'", s.replace('\'', "''"))),
        other => unsupported(format!("the enum variant {other:?}")),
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

fn is_json(ty: &db::Type) -> bool {
    matches!(ty, db::Type::Custom(name) if name == "json")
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
        // Postgres breaks base64 into lines
        db::Type::Blob | db::Type::Binary(_) => {
            return Ok(Some(format!("translate(encode({x}, 'base64'), E'\\n', '')")));
        }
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

fn text_of(e: &Expr) -> Option<&str> {
    match e {
        Expr::Value(Value::String(s)) => Some(s),
        _ => None,
    }
}

/// Whether this is a search distance (see `sql_bridge`), a number.
fn is_distance(e: &Expr) -> bool {
    matches!(e, Expr::StartsWith(s) if text_of(&s.prefix).and_then(sql_bridge::distance_term).is_some())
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
        ty => text::is_text_only(ty),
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
