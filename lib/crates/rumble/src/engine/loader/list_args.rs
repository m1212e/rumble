//! The arguments of a list, as clients send them: `where`, `orderBy`,
//! `limit`, `offset` and `search`.

use std::collections::{HashMap, HashSet};

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr, Path, Value};

use crate::engine::Error;
use crate::engine::abilities::AiHidden;
use crate::engine::filter;
use crate::engine::graphql::THEN;
use crate::engine::meta::{ColumnMeta, EmbeddedShape, Meta, ScalarKind};
use crate::engine::session::Session;
use crate::engine::where_input::{self, Guard};

/// Sorting, paging and filtering asked for by the caller.
#[derive(Debug, Clone, Default)]
pub struct ListArgs {
    pub filter: Option<Expr>,

    /// Sort keys, first one first.
    pub order: Vec<(Expr, Direction)>,

    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl Session {
    /// Reads list arguments from a client, guarding `where` and `orderBy`
    /// so they only see what the caller may read.
    pub async fn list_args(
        &self,
        model: ModelId,
        args: &[(async_graphql::Name, Gql)],
        action: Option<&str>,
    ) -> Result<ListArgs, Error> {
        let guard = self.list_guard(model, args, action).await?;
        let argument = |name: &str| {
            let sent = args.iter().find(|(sent, _)| sent.as_str() == name);
            sent.map(|(_, value)| value).filter(|value| !matches!(value, Gql::Null))
        };

        let mut out = ListArgs {
            limit: argument("limit").map(|value| page_number("limit", value)).transpose()?,
            offset: argument("offset").map(|value| page_number("offset", value)).transpose()?,
            ..Default::default()
        };

        if let Some(value) = argument("where") {
            out.filter = Some(self.client_filter(model, value, &guard).await?);
        }

        if let Some(value) = argument("orderBy") {
            out.order = order_by(self.meta(), model, value, &guard)?;
        }

        // last, whatever the order of the arguments: it narrows the filter and
        // sorts what the client leaves open
        if let Some(value) = argument("search") {
            self.search(model, value, &guard, &mut out).await?;
        }

        if !out.order.is_empty() {
            self.order_ties(model, &guard, &mut out.order);
        }

        Ok(out)
    }

    /// Sorts rows that are equal so far by their key. Postgres would return them
    /// in any order, another one for each page, so rows would be on two pages or
    /// on none.
    fn order_ties(&self, model: ModelId, guard: &Guard, order: &mut Vec<(Expr, Direction)>) {
        let meta = self.meta();
        let keys: Vec<&ColumnMeta> = meta.model(model).key_columns().collect();
        let is_shown = |key: &&ColumnMeta| {
            guard.usable(model, meta, key.index, "sort").is_ok() && filter::is_always(&guard.visible(model, key.index))
        };

        // the order must not tell anything about keys the caller can't read
        if !keys.iter().all(is_shown) {
            return;
        }

        for key in keys.iter().map(|key| key.path(model).into_stmt()) {
            if !order.iter().any(|(sorted, _)| *sorted == key) {
                order.push((key, Direction::Asc));
            }
        }
    }

    /// What client filters and sorting may see: the listed model with the
    /// action it is read with, related models with the read action.
    async fn list_guard(
        &self,
        model: ModelId,
        args: &[(async_graphql::Name, Gql)],
        action: Option<&str>,
    ) -> Result<Guard, Error> {
        let mut models = HashSet::new();
        for (name, value) in args {
            match (name.as_str(), value) {
                (_, Gql::Null) => {}
                ("where", _) => where_input::models_used(self.meta(), model, value, &mut models),
                ("orderBy" | "search", _) => {
                    models.insert(model);
                }
                _ => {}
            }
        }

        let mut guard = Guard { abilities: HashMap::new(), hidden: HashMap::new() };
        for m in models {
            let action = action.filter(|_| m == model).unwrap_or(&self.shared.read_action);
            guard.abilities.insert(m, self.ability(m, action).await?);

            if self.is_ai()
                && let Some(AiHidden::Columns(columns)) = self.shared.abilities.ai_hidden.get(&m)
            {
                guard.hidden.insert(m, columns.clone());
            }
        }

        Ok(guard)
    }
}

/// The sort keys of an `orderBy` object, in its order, then those of its `THEN`.
fn order_by(meta: &Meta, model: ModelId, input: &Gql, guard: &Guard) -> Result<Vec<(Expr, Direction)>, Error> {
    let Gql::Object(fields) = input else {
        return Err(Error::bad_request(format!("`orderBy` needs an object, got {input}")));
    };

    let m = meta.model(model);
    let mut order = Vec::new();
    for (name, direction) in fields.iter().filter(|(name, _)| *name != THEN) {
        let c = m.column(name.as_str()).ok_or_else(|| Error::new(format!("cannot order by `{name}`")))?;
        if matches!(direction, Gql::Null) {
            continue;
        }

        guard.usable(model, meta, c.index, "sort")?;

        let visible = guard.visible(model, c.index);
        if filter::is_never(&visible) {
            // no row exposes it: sorting by it changes nothing
            continue;
        }

        if !filter::is_always(&visible) {
            return Err(Error::new(format!("cannot sort by `{name}`: it is readable on some rows only")));
        }

        sort_keys(meta, c, c.path(model), direction, &mut order)?;
    }

    if let Some(next) = fields.get(THEN).filter(|next| !matches!(next, Gql::Null)) {
        order.extend(order_by(meta, model, next, guard)?);
    }

    Ok(order)
}

/// Sorts by the column at `path`, or by the named fields of an embedded struct.
fn sort_keys(
    meta: &Meta,
    c: &ColumnMeta,
    path: Path,
    direction: &Gql,
    order: &mut Vec<(Expr, Direction)>,
) -> Result<(), Error> {
    let ScalarKind::Embedded(i) = c.kind else {
        let descending = match direction {
            Gql::Null => return Ok(()),
            Gql::Enum(e) if matches!(e.as_str(), "asc" | "desc") => e.as_str() == "desc",
            Gql::String(s) if matches!(s.as_str(), "asc" | "desc") => s == "desc",
            other => {
                let message = format!("`{}` sorts `asc` or `desc`, not {other}", c.name);
                return Err(Error::bad_request(message));
            }
        };

        order.push((path.into_stmt(), if descending { Direction::Desc } else { Direction::Asc }));
        return Ok(());
    };

    let (EmbeddedShape::Struct(columns), Gql::Object(fields)) = (&meta.embedded[i].shape, direction) else {
        return Err(Error::new(format!("cannot order by `{}`", c.name)));
    };

    for (name, direction) in fields.iter().filter(|(name, _)| *name != THEN) {
        let field = columns.iter().find(|f| f.name == name.as_str());
        let field = field.ok_or_else(|| Error::new(format!("cannot order by `{name}` of `{}`", c.name)))?;
        sort_keys(meta, field, field.path_from(path.clone()), direction, order)?;
    }

    match fields.get(THEN) {
        None | Some(Gql::Null) => Ok(()),
        Some(next) => sort_keys(meta, c, path, next, order),
    }
}

/// A page in code, for rows that the database can't page.
#[derive(Clone, Copy)]
pub(super) struct Page {
    offset: usize,
    limit: usize,
}

impl Page {
    pub fn new(limit: Option<i64>, offset: Option<i64>) -> Self {
        let size = |n: i64| usize::try_from(n.max(0)).unwrap_or(usize::MAX);
        Self { offset: offset.map_or(0, size), limit: limit.map_or(usize::MAX, size) }
    }

    /// How many of the first rows reach to its end; `None` for all.
    pub fn end(self) -> Option<usize> {
        (self.limit < usize::MAX).then(|| self.offset.saturating_add(self.limit))
    }

    pub fn of<T>(self, rows: impl IntoIterator<Item = T>) -> impl Iterator<Item = T> {
        rows.into_iter().skip(self.offset).take(self.limit)
    }
}

/// `limit` or `offset`.
fn page_number(name: &str, value: &Gql) -> Result<i64, Error> {
    let number = if let Gql::Number(n) = value { n.as_i64() } else { None };
    match number {
        Some(number) if number >= 0 => Ok(number),
        Some(_) => Err(Error::bad_request(format!("`{name}` can't be negative, got {value}"))),
        None => Err(Error::bad_request(format!("`{name}` needs a whole number, got {value}"))),
    }
}

/// Reads a GraphQL input value for a column.
pub fn column_value(meta: &Meta, model: ModelId, column: &str, value: &Gql) -> Result<Value, Error> {
    let m = meta.model(model);
    let c = m.column(column).ok_or_else(|| Error::new(format!("unknown column `{column}` on `{}`", m.name)))?;
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    c.client_value(meta, json)
}
