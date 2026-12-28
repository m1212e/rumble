//! The fuzzy search of lists, with the similarity of pg_trgm.

use std::collections::HashMap;

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Path};
use tokio::sync::OnceCell;

use super::ListArgs;
use crate::session::Session;
use crate::shared::Shared;
use crate::sql_bridge::{trigram_distance, trigram_match};
use crate::where_input::{self, Guard};
use crate::{Error, filter, text_rows};

/// How long a search term may be. Postgres compares it with every row.
const MAX_TERM: usize = 1000;

/// The fuzzy search of an engine.
pub(crate) struct FuzzySearch {
    /// Searchable columns per model.
    pub columns: HashMap<ModelId, Vec<usize>>,

    /// The similarity a match needs, if not that of the database.
    pub threshold: Option<f64>,

    /// Found out by the first search.
    pub trigrams: OnceCell<Trigrams>,
}

/// The pg_trgm extension, for the fuzzy search.
#[derive(Debug)]
pub(crate) struct Trigrams {
    /// The schema it is in, which need not be on the search path.
    pub schema: Option<String>,

    /// See [`FuzzySearch::threshold`].
    pub threshold: Option<f64>,
}

impl Session {
    /// Narrows to rows similar to the search term, closest last in the sort
    /// order (after the client's `orderBy`). Searches only columns the caller
    /// may read on every row: one only some rows expose would tell whether a
    /// hidden value matches.
    pub(super) async fn search(
        &self,
        model: ModelId,
        input: &Gql,
        guard: &Guard,
        out: &mut ListArgs,
    ) -> Result<(), Error> {
        let Some(searchable) = self.shared.search.columns.get(&model) else {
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

        self.shared.prepare_search().await;
        Ok(())
    }
}

impl Shared {
    /// Installs pg_trgm and finds out where it is, once.
    async fn prepare_search(&self) {
        let install = || async {
            let schema = match self.executor().await {
                Ok(mut db) => install_trigrams(&mut *db).await,
                Err(_) => None,
            };

            Trigrams { schema, threshold: self.search.threshold }
        };

        self.search.trigrams.get_or_init(install).await;
    }
}

/// Installs pg_trgm; the schema it is in. Goes on without the privileges for
/// it: the host may have installed it already.
async fn install_trigrams(db: &mut dyn toasty::Executor) -> Option<String> {
    // where every connection finds it, not in the first schema of the search
    // path this one happens to have
    let public = "CREATE EXTENSION IF NOT EXISTS pg_trgm SCHEMA public";
    let anywhere = "CREATE EXTENSION IF NOT EXISTS pg_trgm";
    if toasty::sql::statement(public).exec(db).await.is_err()
        && let Err(e) = toasty::sql::statement(anywhere).exec(db).await
    {
        tracing::warn!(error = %e, "installing pg_trgm failed");
    }

    let schema = "SELECT n.nspname::text FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                  WHERE e.extname = 'pg_trgm'";

    text_rows::texts(db, schema, vec![]).await.ok()?.pop()
}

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
