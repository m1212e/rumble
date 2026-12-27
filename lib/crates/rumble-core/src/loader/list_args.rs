//! The arguments of a list, as clients send them: `where`, `orderBy`,
//! `limit`, `offset` and `search`.

use std::collections::{HashMap, HashSet};

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr, Path, Value};

use crate::Error;
use crate::abilities::AiHidden;
use crate::filter;
use crate::meta::{ColumnMeta, EmbeddedShape, Meta, ScalarKind};
use crate::session::Session;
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
        let mut out = ListArgs::default();
        for (name, value) in args {
            if matches!(value, Gql::Null) {
                continue;
            }

            match name.as_str() {
                "where" => out.filter = Some(where_input::to_guarded_expr(self.meta(), model, value, &guard)?),
                "orderBy" => out.order.extend(order_by(self.meta(), model, value, &guard)?),
                "limit" => out.limit = int(value),
                "offset" => out.offset = int(value),
                "search" => self.search(model, value, &guard, &mut out).await?,
                _ => {}
            }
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

        let Gql::Object(input) = input else { return Ok(()) };
        let term = match input.get("term") {
            Some(Gql::String(t)) if !t.is_empty() => t,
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

    /// Installs pg_trgm and sets the similarity threshold, once. Goes on
    /// without the privileges for it: the host may have done both already.
    async fn prepare_search(&self) {
        let shared = &self.shared;
        shared
            .search_ready
            .get_or_init(|| async {
                let mut db = shared.db.clone();
                let mut run = async |what: &str, sql: String| {
                    if let Err(e) = toasty::sql::statement(sql).exec(&mut db).await {
                        tracing::warn!(error = %e, "preparing the search failed: {what}");
                    }
                };

                run("installing pg_trgm", "CREATE EXTENSION IF NOT EXISTS pg_trgm".into()).await;

                if let Some(t) = shared.search_threshold {
                    // new connections pick it up; the current one right away
                    let database = format!(
                        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET pg_trgm.similarity_threshold = {t}', current_database()); END $$"
                    );

                    run("setting the threshold of the database", database).await;

                    let connection = format!("SET pg_trgm.similarity_threshold = {t}");
                    run("setting the threshold of a connection", connection).await;
                }
            })
            .await;
    }
}

/// The sort keys of an `orderBy` object, in its order.
fn order_by(meta: &Meta, model: ModelId, input: &Gql, guard: &Guard) -> Result<Vec<(Expr, Direction)>, Error> {
    let Gql::Object(fields) = input else { return Ok(vec![]) };
    let m = meta.model(model);
    let mut order = Vec::new();
    for (name, direction) in fields {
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
            Gql::Enum(e) => e.as_str() == "desc",
            Gql::String(s) => s == "desc",
            _ => false,
        };

        order.push((path.into_stmt(), if descending { Direction::Desc } else { Direction::Asc }));
        return Ok(());
    };

    let (EmbeddedShape::Struct(columns), Gql::Object(fields)) = (&meta.embedded[i].shape, direction) else {
        return Err(Error::new(format!("cannot order by `{}`", c.name)));
    };

    for (name, direction) in fields {
        let field = columns.iter().find(|f| f.name == name.as_str());
        let field = field.ok_or_else(|| Error::new(format!("cannot order by `{name}` of `{}`", c.name)))?;
        sort_keys(meta, field, field.path_from(path.clone()), direction, order)?;
    }

    Ok(())
}

/// The names in a list of enum values or strings.
fn names(list: &Gql) -> Option<Vec<String>> {
    let Gql::List(items) = list else { return None };
    let names = items.iter().filter_map(|v| match v {
        Gql::Enum(e) => Some(e.to_string()),
        Gql::String(s) => Some(s.clone()),
        _ => None,
    });

    Some(names.collect())
}

fn int(v: &Gql) -> Option<i64> {
    match v {
        Gql::Number(n) => n.as_i64(),
        _ => None,
    }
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
