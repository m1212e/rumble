//! Warns of relations whose tables are searched without an index.
//!
//! The related rows are looked up for each row of a list. Postgres makes no
//! index for a foreign key by itself, and without one it reads the whole table
//! each time.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use toasty_core::schema::app::ModelId;

use crate::builder::Warn;
use crate::foreign_keys::Table;
use crate::graphql::{ObjectConfig, exposed_relations};
use crate::meta::Meta;
use crate::plan::{Part, column_in};
use crate::shared::Shared;
use crate::sql_bridge::unescaped;
use crate::{Error, text_rows};

/// Every table with the first column of each index that finds rows by equal
/// values. Partial ones are left out, as they may lack the rows. An index on
/// an expression has no such column.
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
        ))), '[]')::text
    from pg_class c join pg_namespace n on n.oid = c.relnamespace
    where relkind in ('r', 'p', 'm') and $1::text is not null";

#[derive(Deserialize)]
struct Indexed {
    #[serde(flatten)]
    table: Table,

    /// The columns that an index starts with.
    indexed: Vec<String>,
}

/// The columns a relation finds rows of a table by.
type Lookup = (ModelId, Vec<usize>);

/// The relations that need each lookup, as `posts.comments`.
type Lookups = HashMap<Lookup, Vec<String>>;

/// Warns, in the background, of the relations between `objects` without an
/// index.
pub(crate) fn check(shared: &Arc<Shared>, objects: &[ObjectConfig], warn: Warn) {
    let lookups = lookups(&shared.meta, objects);
    if lookups.is_empty() {
        return;
    }

    let checked = shared.clone();
    shared.runtime.spawn(async move {
        match checked.unindexed(lookups).await {
            Ok(warnings) => warnings.iter().for_each(|warning| warn(warning)),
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
    /// A warning for each lookup without an index.
    async fn unindexed(&self, lookups: Lookups) -> Result<Vec<String>, Error> {
        let tables = text_rows::one_for(&mut *self.executor().await?, INDEXES, "").await?;
        let tables: Vec<Indexed> = serde_json::from_str(&tables).map_err(|e| Error::new(e.to_string()))?;

        let mut warnings = Vec::new();
        for ((model, fields), relations) in lookups {
            // a view has no indexes
            let Some(found) = tables.iter().find(|t| t.table.is_of(self, model)) else { continue };
            // a field of several columns joins nothing
            let Some(columns) = fields.iter().map(|field| self.column_name(model, *field)).collect::<Option<Vec<_>>>()
            else {
                continue;
            };

            if !columns.iter().any(|column| found.indexed.contains(column)) {
                warnings.push(warning(&found.table.name, &columns.join(", "), &relations.join(", ")));
            }
        }

        warnings.sort();
        Ok(warnings)
    }

    /// The name of a field's column in the database.
    fn column_name(&self, model: ModelId, field: usize) -> Option<String> {
        let schema = self.db.schema();
        let column = column_in(&schema.mapping_for(model).fields[field], &[], Part::Value)?;
        Some(unescaped(&schema.db.column(column).name).to_string())
    }
}

fn warning(table: &str, columns: &str, relations: &str) -> String {
    format!(
        "no index of the table `{table}` starts with `{columns}`, so Postgres reads all of it for each row whose \
         {relations} is asked for. `missingIndexWarnings: false` (Rust: `missing_index_warnings(false)`) turns \
         this warning off."
    )
}
