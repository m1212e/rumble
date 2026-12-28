//! Names models in messages between instances by their tables: Rust and
//! TypeScript servers call the same one `post` and `posts`.

use std::collections::HashMap;

use toasty_core::Schema;

use crate::meta::Meta;
use crate::sql_bridge::split_table_name;

#[derive(Default)]
pub(crate) struct Tables {
    /// The table of each model, `blog.posts` when it names its schema.
    by_model: HashMap<String, String>,

    /// The models a message may mean: those of a table, or of that name when a
    /// host passes changes on by itself.
    models: HashMap<String, Vec<String>>,
}

impl Tables {
    pub fn new(meta: &Meta, schema: &Schema) -> Self {
        let mut tables = Self::default();
        for m in meta.models() {
            let table = match split_table_name(&schema.table_for(m.id).name) {
                (Some(schema), table) => format!("{schema}.{table}"),
                (None, table) => table.to_owned(),
            };

            for name in [&table, &m.name] {
                let models = tables.models.entry(name.clone()).or_default();
                if !models.contains(&m.name) {
                    models.push(m.name.clone());
                }
            }

            tables.by_model.insert(m.name.clone(), table);
        }

        tables
    }

    /// An encoded change of a model, naming its table instead.
    pub fn name_table(&self, change: &str) -> String {
        let (model, rows) = change.split_at(change.find(';').unwrap_or(change.len()));
        format!("{}{rows}", self.by_model.get(model).map_or(model, String::as_str))
    }

    /// The models that `name` in a message stands for.
    pub fn models(&self, name: &str) -> &[String] {
        self.models.get(name).map_or(&[], Vec::as_slice)
    }
}
