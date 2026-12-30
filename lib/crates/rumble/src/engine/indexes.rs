//! Warns of tables that Postgres reads as a whole for want of an index.
//!
//! Related rows are looked up for each row of a list. Postgres makes no index
//! for a foreign key by itself, and without one it reads the whole table each
//! time. A fuzzy search does so unless every column it looks at has a trigram
//! index, as a row may match by any of them.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use toasty_core::schema::app::ModelId;

use crate::engine::foreign_keys::Table;
use crate::engine::graphql::{ObjectConfig, exposed_relations};
use crate::engine::meta::Meta;
use crate::engine::plan::{Part, column_in};
use crate::engine::shared::Shared;
use crate::engine::sql_bridge::unescaped;
use crate::engine::{Error, text_rows};

/// Every table with the first column of each index that finds rows by equal
/// values. Partial ones are left out, as they may lack the rows. An index on
/// an expression has no such column. The trigram indexes find rows by each of
/// their columns.
const INDEXES: &str = "
    select coalesce(jsonb_agg(jsonb_build_object(
        'schema', nspname, 'name', relname, 'visible', pg_table_is_visible(c.oid),
        'indexed', (
            select coalesce(jsonb_agg(distinct attname), '[]')
            from pg_index i
            join pg_class index on index.oid = i.indexrelid
            join pg_am am on am.oid = index.relam
            join pg_attribute a on a.attrelid = c.oid and a.attnum = i.indkey[0]
            where i.indrelid = c.oid and i.indisvalid and i.indpred is null and amname in ('btree', 'hash')
        ),
        'searched', (
            select coalesce(jsonb_agg(distinct attname), '[]')
            from pg_index i
            cross join unnest(i.indkey::int2[], i.indclass::oid[]) as part (attnum, class)
            join pg_opclass o on o.oid = part.class
            join pg_attribute a on a.attrelid = c.oid and a.attnum = part.attnum
            where i.indrelid = c.oid and i.indisvalid and i.indpred is null
                and opcname in ('gin_trgm_ops', 'gist_trgm_ops')
        ))), '[]')::text
    from pg_class c join pg_namespace n on n.oid = c.relnamespace
    where relkind in ('r', 'p', 'm') and $1::text is not null";

#[derive(Deserialize)]
struct Indexed {
    #[serde(flatten)]
    table: Table,

    /// The columns that an index starts with.
    indexed: Vec<String>,

    /// The columns with a trigram index.
    searched: Vec<String>,
}

/// The columns a relation finds rows of a table by.
type Lookup = (ModelId, Vec<usize>);

/// The relations that need each lookup, as `posts.comments`.
type Lookups = HashMap<Lookup, Vec<String>>;

/// Warns, in the background, of the relations between `objects` and of the
/// searches without an index.
pub(crate) fn check(shared: &Arc<Shared>, objects: &[ObjectConfig], is_wanted: bool) {
    let lookups = lookups(&shared.meta, objects);
    if !is_wanted || lookups.is_empty() && shared.search.columns.is_empty() {
        return;
    }

    let checked = shared.clone();
    shared.runtime.spawn(async move {
        match checked.indexed_tables().await {
            Ok(tables) => {
                checked.warn_of(NO_INDEX, checked.unindexed(&tables, lookups));
                checked.warn_of(NO_TRIGRAM_INDEX, checked.unsearched(&tables));
            }
            // reads tell when the database can't be reached
            Err(e) => tracing::debug!(error = %e, "the indexes can't be read, so no missing one is reported"),
        }
    });
}

fn lookups(meta: &Meta, objects: &[ObjectConfig]) -> Lookups {
    let mut lookups = Lookups::new();
    for (model, relation) in exposed_relations(meta, objects) {
        let between = relation.junction.as_ref().map(|junction| (junction.model, junction.source_fields.clone()));
        for lookup in between.into_iter().chain([(relation.target, relation.target_fields.clone())]) {
            lookups.entry(lookup).or_default().push(format!("`{}.{}`", model.name, relation.name));
        }
    }

    lookups
}

impl Shared {
    async fn indexed_tables(&self) -> Result<Vec<Indexed>, Error> {
        let tables = text_rows::one_for(&mut *self.executor().await?, INDEXES, "").await?;
        serde_json::from_str(&tables).map_err(|e| Error::new(e.to_string()))
    }

    /// One warning for all `missing` indexes: large schemas may lack dozens.
    fn warn_of(&self, problem: &str, mut missing: Vec<String>) {
        if !missing.is_empty() {
            missing.sort();
            self.warnings.say(&format!("{problem}\n  {}\n{TURN_OFF}", missing.join("\n  ")));
        }
    }

    /// The columns of each table that a search reads without an index.
    fn unsearched(&self, tables: &[Indexed]) -> Vec<String> {
        let mut unsearched = Vec::new();
        for (model, fields) in &self.search.columns {
            let Some(found) = tables.iter().find(|t| t.table.is_of(self, *model)) else { continue };
            let columns = fields.iter().filter_map(|field| self.column_name(*model, *field));
            let missing: Vec<_> = columns.filter(|column| !found.searched.contains(column)).collect();
            if !missing.is_empty() {
                unsearched.push(format!("`{}`: `{}`", found.table.name, missing.join("`, `")));
            }
        }

        unsearched
    }

    /// The lookups without an index.
    fn unindexed(&self, tables: &[Indexed], lookups: Lookups) -> Vec<String> {
        let mut unindexed = Vec::new();
        for ((model, fields), relations) in lookups {
            // a view has no indexes
            let Some(found) = tables.iter().find(|t| t.table.is_of(self, model)) else { continue };
            // a field of several columns joins nothing
            let Some(columns) = fields.iter().map(|field| self.column_name(model, *field)).collect::<Option<Vec<_>>>()
            else {
                continue;
            };

            if !columns.iter().any(|column| found.indexed.contains(column)) {
                let (table, columns) = (&found.table.name, columns.join("`, `"));
                unindexed.push(format!("`{table}`: `{columns}`, for {}", relations.join(", ")));
            }
        }

        unindexed
    }

    /// The name of a field's column in the database.
    pub(crate) fn column_name(&self, model: ModelId, field: usize) -> Option<String> {
        let schema = self.db.schema();
        let column = column_in(&schema.mapping_for(model).fields[field], &[], Part::Value)?;
        Some(unescaped(&schema.db.column(column).name).to_string())
    }
}

const NO_INDEX: &str =
    "Postgres reads the whole table for each row whose relation is asked for, as no index starts with these columns:";

const NO_TRIGRAM_INDEX: &str = "Postgres reads the whole table for each search, as no trigram index (`gin_trgm_ops` or \
                                `gist_trgm_ops`) covers these columns:";

/// How to go without these warnings.
const TURN_OFF: &str = "`missingIndexWarnings: false` (Rust: `missing_index_warnings(false)`) turns this warning off.";
