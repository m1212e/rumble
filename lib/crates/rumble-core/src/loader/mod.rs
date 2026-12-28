//! Reading and writing rows through the caller's abilities: ability filters,
//! limits, column masks and the relations a GraphQL selection asks for.
//!
//! Reads go through one planned statement where they can (see `plan`), and
//! level by level otherwise, one query per relation (see `read`).

mod list_args;
mod read;
mod row;
mod write;

pub use list_args::{ListArgs, column_value, resolve_limit};
pub(crate) use read::{Stretch, response_name};
use row::key_chunks;
pub use row::{Related, Row, hkey, key_filter, key_text};
pub use write::{Accept, Assignments, Delete, Insert, Matches, Update};
