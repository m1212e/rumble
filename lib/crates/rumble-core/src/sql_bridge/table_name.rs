//! Tables in a Postgres schema.

/// The table name Toasty quotes as `"schema"."table"`: Toasty has no
/// schemas yet and writes names between quotes as they are. Delete once it
/// knows schemas.
pub fn table_name(schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(schema) => format!("{schema}\".\"{table}"),
        None => table.to_string(),
    }
}

/// The schema and table of a name from [`table_name`].
pub fn split_table_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once("\".\"") {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}
