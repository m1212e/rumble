//! The arguments of a list, as clients send them: `where`, `orderBy`,
//! `limit`, `offset` and `search`.

use std::collections::{HashMap, HashSet};

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr, Path, Value};

use crate::Error;
use crate::abilities::AiHidden;
use crate::filter;
use crate::graphql::THEN;
use crate::meta::{ColumnMeta, EmbeddedShape, Meta, ScalarKind};
use crate::session::Session;
use crate::shared::Trigrams;
use crate::sql_bridge::{trigram_distance, trigram_match};
use crate::where_input::{self, Guard};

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

        Ok(out)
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

    /// Narrows to rows similar to the search term, closest last in the sort
    /// order (after the client's `orderBy`). Searches only columns the caller
    /// may read on every row: one only some rows expose would tell whether a
    /// hidden value matches.
    async fn search(&self, model: ModelId, input: &Gql, guard: &Guard, out: &mut ListArgs) -> Result<(), Error> {
        let Some(searchable) = self.shared.search.get(&model) else {
            return Ok(());
        };

        let Gql::Object(input) = input else {
            return Err(Error::bad_request(format!("`search` needs an object, got {input}")));
        };

        let term = match input.get("term") {
            Some(Gql::String(t)) if t.chars().nth(MAX_TERM).is_some() => {
                return Err(Error::bad_request(format!("a search term has at most {MAX_TERM} characters")));
            }
            Some(Gql::String(t)) if !t.is_empty() => crate::value::storable(t)?,
            _ => return Ok(()),
        };

        let m = self.meta().model(model);
        let requested = input.get("fields").and_then(names);
        let is_requested = |index: usize| match &requested {
            Some(names) => m.column_by_index(index).is_some_and(|c| names.contains(&c.name)),
            None => true,
        };

        let columns: Vec<Path> = searchable
            .iter()
            .filter(|c| is_requested(**c) && filter::is_always(&guard.visible(model, **c)))
            .filter_map(|c| Some(m.column_by_index(*c)?.path(model)))
            .collect();

        // nothing the caller may search: no row matches, rather than every one
        let matches = filter::or(columns.iter().map(|c| trigram_match(c.clone(), term)).collect());
        out.filter = Some(match out.filter.take() {
            Some(f) => filter::and(vec![f, matches]),
            None => matches,
        });

        if let Some(distance) = trigram_distance(columns, term) {
            out.order.push((distance, Direction::Asc));
        }

        self.prepare_search().await;
        Ok(())
    }

    /// Installs pg_trgm and finds out where it is, once. Goes on without the
    /// privileges for it: the host may have installed it already.
    async fn prepare_search(&self) {
        let shared = &self.shared;
        shared
            .search_ready
            .get_or_init(|| async {
                let Ok(mut db) = shared.executor().await else {
                    return Trigrams { schema: None, threshold: shared.search_threshold };
                };
                // where every connection finds it, not in the first schema of the
                // search path this one happens to have
                let public = "CREATE EXTENSION IF NOT EXISTS pg_trgm SCHEMA public";
                let anywhere = "CREATE EXTENSION IF NOT EXISTS pg_trgm";
                if toasty::sql::statement(public).exec(&mut *db).await.is_err()
                    && let Err(e) = toasty::sql::statement(anywhere).exec(&mut *db).await
                {
                    tracing::warn!(error = %e, "installing pg_trgm failed");
                }

                let schema = "SELECT n.nspname::text FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                              WHERE e.extname = 'pg_trgm'";

                let found = crate::batch::texts(&mut *db, schema, vec![]).await.ok();
                Trigrams { schema: found.and_then(|mut names| names.pop()), threshold: shared.search_threshold }
            })
            .await;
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

/// How long a search term may be. Postgres compares it with every row.
const MAX_TERM: usize = 1000;

/// The names in a list of enum values or strings; `None` for null.
fn names(list: &Gql) -> Option<Vec<String>> {
    if *list == Gql::Null {
        return None;
    }

    let names = where_input::items(list).iter().filter_map(|v| match v {
        Gql::Enum(e) => Some(e.to_string()),
        Gql::String(s) => Some(s.clone()),
        _ => None,
    });

    Some(names.collect())
}

/// `limit` or `offset`.
fn page_number(name: &str, value: &Gql) -> Result<i64, Error> {
    let number = if let Gql::Number(n) = value { n.as_i64() } else { None };
    number.ok_or_else(|| Error::bad_request(format!("`{name}` needs a whole number, got {value}")))
}

/// The limit of a list read: an explicit limit wins unless the ability allows
/// less; otherwise the default limit caps the ability limit.
pub fn resolve_limit(ability: Option<i64>, explicit: Option<i64>, default: Option<i64>) -> Option<i64> {
    if let Some(e) = explicit
        && ability.is_none_or(|a| a >= e)
    {
        return Some(e);
    }

    if let Some(d) = default
        && ability.is_none_or(|a| a > d)
    {
        return Some(d);
    }

    ability
}

/// Reads a GraphQL input value for a column.
pub fn column_value(meta: &Meta, model: ModelId, column: &str, value: &Gql) -> Result<Value, Error> {
    let m = meta.model(model);
    let c = m.column(column).ok_or_else(|| Error::new(format!("unknown column `{column}` on `{}`", m.name)))?;
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    c.client_value(meta, json)
}
