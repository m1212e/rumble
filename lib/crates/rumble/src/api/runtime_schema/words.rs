//! The words of a request that can be the names of tables and their fields.
//! Finding too many costs little, missing one would make a table unknown. So
//! nothing here knows GraphQL, REST or MCP: every word counts.

use std::collections::HashSet;

use serde_json::Value as Json;

use crate::engine::async_graphql::Request;
#[cfg(feature = "tower")]
use crate::engine::{HttpRequest, http::url::decode};

pub(crate) struct Words {
    pub all: HashSet<String>,

    /// The request may need what it does not name, as introspection does.
    pub whole: bool,

    /// It gets fields it does not name, so the columns hidden from the caller must
    /// not be among them.
    pub is_open: bool,
}

impl Words {
    /// A request that names these tables and may need everything else.
    #[cfg(feature = "tower")]
    pub fn whole(all: HashSet<String>) -> Self {
        Self { all, whole: true, is_open: true }
    }

    /// A request for some fields of these tables, which rumble chooses.
    pub fn open(all: HashSet<String>) -> Self {
        Self { all, whole: false, is_open: true }
    }

    /// A document, which names the fields it gets. Those that its caller may not read
    /// are empty, as they are for the app's models, unless it asks for the schema.
    fn of_document(all: HashSet<String>) -> Self {
        let whole = ["__schema", "__type"].iter().any(|field| all.contains(*field));
        Self { all, whole, is_open: whole }
    }
}

/// The words of an operation and its variables.
pub(crate) fn in_operation(request: &Request) -> Words {
    let mut words = HashSet::new();
    add(&request.query, &mut words);
    add_json(&serde_json::to_value(&request.variables).unwrap_or_default(), &mut words);
    Words::of_document(words)
}

/// The words of the address and the body. Whether it is a document depends on the
/// address alone: REST and MCP choose the fields themselves, whatever a body says.
#[cfg(feature = "tower")]
pub(crate) fn in_http(request: &HttpRequest, is_document: bool) -> Words {
    let mut words = HashSet::new();
    add(&decode(&request.url), &mut words);
    match serde_json::from_slice::<Json>(&request.body) {
        Ok(body) => add_json(&body, &mut words),
        Err(_) => add(&String::from_utf8_lossy(&request.body), &mut words),
    }

    if is_document { Words::of_document(words) } else { Words::whole(words) }
}

pub(super) fn add(text: &str, words: &mut HashSet<String>) {
    for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if !word.is_empty() && !words.contains(word) {
            words.insert(word.to_owned());
        }
    }
}

pub(super) fn add_json(value: &Json, words: &mut HashSet<String>) {
    match value {
        Json::String(text) => add(text, words),
        Json::Array(items) => items.iter().for_each(|item| add_json(item, words)),
        Json::Object(fields) => fields.iter().for_each(|(name, value)| {
            add(name, words);
            add_json(value, words);
        }),
        _ => {}
    }
}
