//! The fuzzy search of lists, with the similarity of pg_trgm.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Path};
use tokio::sync::OnceCell;

use super::ListArgs;
use crate::engine::session::Session;
use crate::engine::shared::Shared;
use crate::engine::where_input::{self, Guard};
use crate::engine::{Error, filter, text_rows};

/// How long a search term may be. Postgres compares it with every row.
const MAX_TERM: usize = 1000;

/// The fuzzy search of an engine.
pub(crate) struct FuzzySearch {
    /// Searchable columns per model.
    pub columns: HashMap<ModelId, Vec<usize>>,

    /// The similarity a match needs, if not that of the database.
    pub threshold: Option<f64>,

    /// Found out at the start, or by the first search if that failed.
    pub trigrams: OnceCell<Trigrams>,
}

/// The pg_trgm extension, for the fuzzy search.
#[derive(Debug)]
pub(crate) struct Trigrams {
    /// The schema it is in, which need not be on the search path.
    pub schema: String,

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
            Some(Gql::String(t)) if !t.is_empty() => crate::engine::value::storable(t)?,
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
        let matches = filter::or(columns.iter().map(|c| filter::search::matches(c.clone(), term)).collect());
        out.filter = Some(match out.filter.take() {
            Some(f) => filter::and(vec![f, matches]),
            None => matches,
        });

        if let Some(distance) = filter::search::distance(columns, term) {
            out.order.push((distance, Direction::Asc));
        }

        self.shared.prepare_search().await?;
        Ok(())
    }
}

impl Shared {
    /// Prepares the search in the background, if there is any, and tells when
    /// the database doesn't have what it needs.
    pub(crate) fn check_search(self: &Arc<Self>) {
        if self.search.columns.is_empty() {
            return;
        }

        let shared = self.clone();
        self.runtime.spawn(async move {
            match shared.prepare_search().await {
                Err(e) if e.message() == NO_TRIGRAMS => shared.warnings.say(NO_TRIGRAMS),
                // reads tell when the database can't be reached
                Err(e) => tracing::debug!(error = %e, "the search is prepared later"),
                Ok(()) => {}
            }
        });
    }

    /// Installs pg_trgm and finds out where it is, until that worked.
    async fn prepare_search(&self) -> Result<(), Error> {
        let find = || async {
            let schema = find_trigrams(&mut *self.executor().await?).await?;
            let schema = schema.ok_or_else(|| Error::internal(NO_TRIGRAMS))?;
            Ok(Trigrams { schema, threshold: self.search.threshold })
        };

        self.search.trigrams.get_or_try_init(find).await.map(drop)
    }
}

const NO_TRIGRAMS: &str = "searches fail: the database lacks the extension pg_trgm, and this user may not install it \
     (`CREATE EXTENSION pg_trgm`)";

/// The schema pg_trgm is in. Installs it if it is missing; `None` without the
/// privileges for that.
async fn find_trigrams(db: &mut dyn toasty::Executor) -> Result<Option<String>, Error> {
    let schema = "SELECT n.nspname::text FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                  WHERE e.extname = 'pg_trgm'";

    if let Some(schema) = text_rows::texts(db, schema, vec![]).await?.pop() {
        return Ok(Some(schema));
    }

    // where every connection finds it, not in the first schema of the search
    // path this one happens to have
    let public = "CREATE EXTENSION IF NOT EXISTS pg_trgm SCHEMA public";
    let anywhere = "CREATE EXTENSION IF NOT EXISTS pg_trgm";
    if toasty::sql::statement(public).exec(db).await.is_err()
        && let Err(e) = toasty::sql::statement(anywhere).exec(db).await
    {
        // another instance may have been faster
        tracing::debug!(error = %e, "installing pg_trgm failed");
    }

    Ok(text_rows::texts(db, schema, vec![]).await?.pop())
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
