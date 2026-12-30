//! Reading and writing rows through the caller's abilities: ability filters,
//! limits, column masks and the relations a GraphQL selection asks for.
//!
//! Reads go through one planned statement where they can (see `plan`), and
//! level by level otherwise, one query per relation (see `relations`).

mod app_filters;
mod constraints;
mod hidden_keys;
mod list_args;
mod lost_rows;
mod mass_writes;
mod read;
mod relations;
mod row;
mod search;
mod statements;
mod write;

use list_args::Page;
pub use list_args::{ListArgs, column_value};
pub(crate) use relations::response_name;
use row::key_chunks;
pub(crate) use row::parse_key;
pub use row::{Related, Row, hkey, key_filter, key_text};
pub(crate) use search::{FuzzySearch, Trigrams};
pub use write::{Accept, Assignments, Delete, Insert, Matches, Update};
