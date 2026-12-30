//! Names as Toasty needs them.

use std::borrow::Cow;

/// `name` for Toasty, which writes names between quotes as they are.
pub fn escaped(name: &str) -> String {
    name.replace('"', "\"\"")
}

/// `name` between quotes, for SQL.
pub fn quoted(name: &str) -> String {
    format!("\"{}\"", escaped(name))
}

/// The name in the database behind one Toasty has.
pub fn unescaped(name: &str) -> Cow<'_, str> {
    if name.contains('"') { name.replace("\"\"", "\"").into() } else { name.into() }
}

/// The table name Toasty quotes as `"schema"."table"`: Toasty has no
/// schemas yet and writes names between quotes as they are. Delete once it
/// knows schemas.
pub fn table_name(schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(schema) => format!("{}\".\"{}", escaped(schema), escaped(table)),
        None => escaped(table),
    }
}

/// The schema and table of a name from [`table_name`], both [`escaped`].
pub fn split_table_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once("\".\"") {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}
