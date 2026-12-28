//! The `where` argument of generated fields, turned into Toasty filters.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::{Name, Value as Gql};
use futures_util::future::BoxFuture as Boxed;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Value};

use crate::Error;
use crate::abilities::{ColumnAccess, Resolved};
use crate::filter::{self, Op};
use crate::loader::key_filter;
use crate::meta::{ColumnMeta, EmbeddedMeta, Meta, ModelMeta, RelationMeta, ScalarKind};
use crate::session::Session;
use crate::value;

/// Restricts client filters to what the caller may read: masking hides
/// values after a query ran, but a filter or sort runs on the real values.
///
/// - a column condition only holds on rows exposing the column
/// - a relation condition only sees related rows the caller may read, and
///   needs the columns the relation joins on to be exposed
pub struct Guard {
    pub abilities: HashMap<ModelId, Arc<Resolved>>,

    /// Columns hidden from an AI caller: filtering or sorting by them is
    /// refused, not just matched against nothing, so the caller learns why.
    pub hidden: HashMap<ModelId, Vec<usize>>,
}

impl Guard {
    /// An error if `index` of `model` is hidden from this caller.
    pub fn usable(&self, model: ModelId, meta: &Meta, index: usize, what: &str) -> Result<(), Error> {
        if self.hidden.get(&model).is_some_and(|h| h.contains(&index)) {
            let m = meta.model(model);
            let name = m.column_by_index(index).map(|c| c.name.as_str()).unwrap_or("?");

            return Err(Error::forbidden(format!(
                "cannot {what} by `{name}` of `{}`: it is hidden from AI callers",
                m.name
            )));
        }

        Ok(())
    }

    fn ability(&self, model: ModelId) -> Option<&Resolved> {
        self.abilities.get(&model).map(|a| &**a)
    }

    /// Rows of `model` the caller may read.
    pub fn read_filter(&self, model: ModelId) -> Expr {
        self.ability(model).map(|a| a.filter.clone()).unwrap_or_else(filter::never)
    }

    /// Rows of `model` exposing column `index`.
    pub fn visible(&self, model: ModelId, index: usize) -> Expr {
        match self.ability(model) {
            None => filter::never(),
            Some(a) => visible(a, index),
        }
    }

    fn visible_all(&self, model: ModelId, fields: &[usize]) -> Expr {
        self.ability(model).map(|a| visible_all(a, fields)).unwrap_or_else(filter::never)
    }
}

/// Rows exposing column `index` under a resolved ability.
pub fn visible(ability: &Resolved, index: usize) -> Expr {
    match &ability.columns {
        ColumnAccess::All => filter::always(),
        ColumnAccess::Masked(mask) => {
            if mask.guaranteed[index] {
                return filter::always();
            }

            filter::or(mask.groups.iter().filter(|(_, cols)| cols.contains(&index)).map(|(f, _)| f.clone()).collect())
        }
    }
}

/// Rows exposing all of `fields`. Related rows only belong to a row if they
/// expose the columns the relation joins on.
pub(crate) fn visible_all(ability: &Resolved, fields: &[usize]) -> Expr {
    filter::and(fields.iter().map(|f| visible(ability, *f)).collect())
}

/// The models a where input reaches, so their abilities can be resolved first.
pub fn models_used(meta: &Meta, model: ModelId, input: &Gql, out: &mut HashSet<ModelId>) {
    out.insert(model);

    let Gql::Object(fields) = input else { return };
    let m = meta.model(model);
    for (key, value) in fields {
        match key.as_str() {
            "AND" | "OR" => items(value).iter().for_each(|i| models_used(meta, model, i, out)),
            "NOT" => models_used(meta, model, value, out),
            k => {
                if let Some(r) = m.relation(k) {
                    models_used(meta, r.target, value, out);
                }
            }
        }
    }
}

/// How many relations a client's filter may follow in a row. Every one is a
/// subquery in the one before.
const MAX_RELATIONS: usize = 10;

/// Where in a client's `where` a condition is.
#[derive(Clone, Copy)]
struct Place {
    /// Inside of a `NOT`.
    negated: bool,

    /// The relations it follows.
    relations: usize,
}

impl Session {
    /// The filter of a client's `where`, restricted by `guard`.
    pub async fn client_filter(&self, model: ModelId, input: &Gql, guard: &Guard) -> Result<Expr, Error> {
        let place = Place { negated: false, relations: 0 };
        Ok(self.conditions(model, input, guard, place).await?.unwrap_or_else(filter::always))
    }

    /// The conditions of a filter object; `None` when it has none. What says
    /// nothing is left out rather than taken for true, which in an `OR` would
    /// match every row and in a `NOT` none.
    fn conditions<'a>(
        &'a self,
        model: ModelId,
        input: &'a Gql,
        guard: &'a Guard,
        place: Place,
    ) -> Boxed<'a, Result<Option<Expr>, Error>> {
        Box::pin(async move {
            let m = self.meta().model(model);
            let mut operands = Vec::new();
            for (key, value) in object(input, &m.name)? {
                operands.push(match key.as_str() {
                    "AND" => join(self.each(model, value, guard, place).await?, filter::and),
                    "OR" => join(self.each(model, value, guard, place).await?, filter::or),
                    "NOT" => {
                        let inside = Place { negated: true, ..place };
                        self.conditions(model, value, guard, inside).await?.map(filter::not)
                    }
                    name => self.condition(m, name, value, guard, place).await?,
                });
            }

            Ok(join(operands, filter::and))
        })
    }

    async fn each(&self, model: ModelId, value: &Gql, guard: &Guard, place: Place) -> Result<Vec<Option<Expr>>, Error> {
        let mut conditions = Vec::new();
        for item in items(value) {
            conditions.push(self.conditions(model, item, guard, place).await?);
        }

        Ok(conditions)
    }

    /// The condition on the column or relation `name`.
    async fn condition(
        &self,
        m: &ModelMeta,
        name: &str,
        value: &Gql,
        guard: &Guard,
        place: Place,
    ) -> Result<Option<Expr>, Error> {
        let meta = self.meta();
        let (visible, condition) = if let Some(column) = m.column(name) {
            guard.usable(m.id, meta, column.index, "filter")?;
            (guard.visible(m.id, column.index), column_filter(meta, &column.path(m.id), column, value)?)
        } else if let Some(r) = m.relation(name) {
            (guard.visible_all(m.id, &r.source_fields), Some(self.related(m.id, r, value, guard, place).await?))
        } else {
            return Err(Error::new(format!("unknown field `{name}` in the where argument of `{}`", m.name)));
        };

        let Some(condition) = condition else { return Ok(None) };

        // a null here would survive the `NOT` for some of the hidden
        // values and not for others, which tells them apart
        let visible = if place.negated { filter::null_as_false(meta, m.id, visible) } else { visible };
        Ok(Some(filter::and(vec![visible, condition])))
    }

    /// A related row the caller may read matches `input`. Without conditions,
    /// any does.
    async fn related(
        &self,
        model: ModelId,
        r: &RelationMeta,
        input: &Gql,
        guard: &Guard,
        place: Place,
    ) -> Result<Expr, Error> {
        if place.relations == MAX_RELATIONS {
            let message = format!("a filter follows at most {MAX_RELATIONS} relations in a row");
            return Err(Error::bad_request(message));
        }

        let there = Place { relations: place.relations + 1, ..place };
        let condition = self.conditions(r.target, input, guard, there).await?;
        let mut rows = filter::and(vec![
            condition.unwrap_or_else(filter::always),
            guard.read_filter(r.target),
            guard.visible_all(r.target, &r.target_fields),
            r.rows(),
        ]);

        // the application's filters can't be asked in a statement: without
        // them, the answer tells whether a row they drop matches
        let action = &self.shared.read_action;
        if self.shared.filters_reads(r.target, action) {
            let key = &self.meta().model(r.target).primary_key;
            rows = key_filter(r.target, key, self.kept_keys(r.target, rows, action).await?);
        }

        Ok(filter::any(Path::field(model, r.index), r.target, rows))
    }
}

/// The conditions in the filter object `input` that have a value.
fn object<'a>(input: &'a Gql, name: &str) -> Result<impl Iterator<Item = (&'a Name, &'a Gql)>, Error> {
    let fields = match input {
        Gql::Object(fields) => Some(fields),
        Gql::Null => None,
        other => {
            let message = format!("expected conditions on the fields of `{name}`, got {other}");
            return Err(Error::bad_request(message));
        }
    };

    Ok(fields.into_iter().flatten().filter(|(_, value)| !matches!(value, Gql::Null)))
}

/// The items of a list, or a single value, which GraphQL reads as a list of one.
pub(crate) fn items(value: &Gql) -> &[Gql] {
    match value {
        Gql::List(items) => items,
        single => std::slice::from_ref(single),
    }
}

/// The operands that say something; `None` when none does.
fn join(operands: Vec<Option<Expr>>, combine: fn(Vec<Expr>) -> Expr) -> Option<Expr> {
    let operands: Vec<Expr> = operands.into_iter().flatten().collect();
    (!operands.is_empty()).then(|| combine(operands))
}

fn operand(meta: &Meta, c: &ColumnMeta, value: &Gql) -> Result<Value, Error> {
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    c.client_operand(meta, json)
}

fn list_operand(meta: &Meta, c: &ColumnMeta, value: &Gql) -> Result<Vec<Value>, Error> {
    items(value).iter().map(|v| operand(meta, c, v)).collect()
}

/// The pattern of a `like`. What Postgres refuses is refused here: it only does
/// so when it compares a row, which would tell that a hidden one exists.
fn pattern(value: &Gql) -> Result<String, Error> {
    match value {
        Gql::String(s) if s.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1 => {
            Err(Error::bad_request("a pattern can't end in a single backslash, write two to match one"))
        }
        Gql::String(s) => value::storable(s).map(str::to_owned),
        other => Err(Error::new(format!("expected a string pattern, got {other}"))),
    }
}

/// The array column holds the elements of `value`, as many as it has.
/// (Toasty 0.12 reads lists inside `IN` as records, so `in` on array columns
/// compares this way instead of by equality.)
fn same_elements(path: Path, value: Value) -> Expr {
    let len = match &value {
        Value::List(items) => items.len() as i64,
        _ => 1,
    };

    filter::and(vec![
        Expr::array_is_superset(path.clone().into_stmt(), value.clone()),
        Expr::array_is_superset(value, path.clone().into_stmt()),
        Expr::eq(Expr::array_length(path.into_stmt()), Value::I64(len)),
    ])
}

/// A column's operator object, e.g. `{ eq: 1 }` or `{ in: [1, 2], NOT: {...} }`.
/// A bare value is shorthand for `eq`. `None` without a condition.
pub fn column_filter(meta: &Meta, path: &Path, c: &ColumnMeta, value: &Gql) -> Result<Option<Expr>, Error> {
    field_filter(meta, path, None, c, value)
}

/// [`column_filter`] of a column, or of a field of an embedded struct. `outer`
/// is the innermost struct around it that may be null.
fn field_filter(
    meta: &Meta,
    path: &Path,
    outer: Option<&Path>,
    c: &ColumnMeta,
    value: &Gql,
) -> Result<Option<Expr>, Error> {
    if let ScalarKind::Embedded(i) = c.kind {
        let nullable = if c.nullable { Some(path) } else { outer };
        return embedded_filter(meta, path, nullable, &meta.embedded[i], value);
    }

    let one = |v: &Gql| operand(meta, c, v);
    if !matches!(value, Gql::Object(_) | Gql::Null) {
        return Ok(Some(filter::compare(path.clone(), Op::Eq, one(value)?)));
    }

    let nested = |v: &Gql| field_filter(meta, path, outer, c, v);
    let each = |list: &Gql| items(list).iter().map(nested).collect::<Result<Vec<_>, Error>>();
    let mut operands = Vec::new();
    for (op, arg) in object(value, &c.name)? {
        let p = || path.clone();
        operands.push(Some(match op.as_str() {
            "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => filter::compare(p(), Op::parse(op.as_str())?, one(arg)?),
            "in" if c.list => {
                filter::or(list_operand(meta, c, arg)?.into_iter().map(|v| same_elements(p(), v)).collect())
            }
            "notIn" if c.list => filter::and(
                list_operand(meta, c, arg)?.into_iter().map(|v| filter::not(same_elements(p(), v))).collect(),
            ),
            "in" => filter::in_list(p(), list_operand(meta, c, arg)?),
            "notIn" => filter::not_in_list(p(), list_operand(meta, c, arg)?),
            // array columns
            "arrayContains" => Expr::array_is_superset(p().into_stmt(), one(arg)?),
            "arrayContained" => Expr::array_is_superset(one(arg)?, p().into_stmt()),
            "arrayOverlaps" => Expr::array_intersects(p().into_stmt(), one(arg)?),
            "like" => filter::like(p(), pattern(arg)?),
            "ilike" => filter::ilike(p(), pattern(arg)?),
            "notLike" => filter::not(filter::like(p(), pattern(arg)?)),
            "notIlike" => filter::not(filter::ilike(p(), pattern(arg)?)),
            "isNull" => match arg {
                Gql::Boolean(false) => filter::is_not_null(p()),
                _ => filter::is_null(p()),
            },
            "isNotNull" => match arg {
                Gql::Boolean(false) => filter::is_null(p()),
                _ => filter::is_not_null(p()),
            },
            "AND" | "OR" | "NOT" => {
                operands.push(match op.as_str() {
                    "AND" => join(each(arg)?, filter::and),
                    "OR" => join(each(arg)?, filter::or),
                    _ => nested(arg)?.map(filter::not),
                });

                continue;
            }
            other => return Err(Error::new(format!("unknown filter operator `{other}`"))),
        }));
    }

    Ok(join(operands, filter::and))
}

/// Conditions on the fields of an embedded struct, or on the variant of an
/// enum with data. `nullable` is the path whose null means there is none.
fn embedded_filter(
    meta: &Meta,
    path: &Path,
    nullable: Option<&Path>,
    embedded: &EmbeddedMeta,
    value: &Gql,
) -> Result<Option<Expr>, Error> {
    let nested = |v: &Gql| embedded_filter(meta, path, nullable, embedded, v);
    let each = |list: &Gql| items(list).iter().map(nested).collect::<Result<Vec<_>, Error>>();
    let is_null = || nullable.map_or_else(filter::never, |path| filter::is_null(path.clone()));

    let mut operands = Vec::new();
    for (key, value) in object(value, &embedded.name)? {
        operands.push(match (key.as_str(), value) {
            ("AND", _) => join(each(value)?, filter::and),
            ("OR", _) => join(each(value)?, filter::or),
            ("NOT", _) => nested(value)?.map(filter::not),
            ("isNull", Gql::Boolean(false)) | ("isNotNull", Gql::Boolean(true)) => Some(filter::not(is_null())),
            ("isNull" | "isNotNull", _) => Some(is_null()),
            (name, _) => {
                let field = embedded.filterable().iter().find(|f| f.name == name);
                let field = field
                    .ok_or_else(|| Error::new(format!("unknown field `{name}` in a filter of `{}`", embedded.name)))?;

                field_filter(meta, &field.path_from(path.clone()), nullable, field, value)?
            }
        });
    }

    Ok(join(operands, filter::and))
}
