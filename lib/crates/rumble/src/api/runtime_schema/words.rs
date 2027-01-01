//! The words of a request that can be the names of tables and their fields.
//! Finding too many costs little, missing one would make a table unknown. So
//! nothing here knows GraphQL, REST or MCP: every word counts.

use std::collections::HashSet;

use serde_json::Value as Json;

use crate::engine::HttpRequest;
use crate::engine::async_graphql::Request;
use crate::engine::http::url::decode;

pub(crate) struct Words {
    pub all: HashSet<String>,

    /// The request may need what it does not name, as introspection does.
    pub whole: bool,
}

impl Words {
    /// A request that names these tables and may need everything else.
    pub fn whole(all: HashSet<String>) -> Self {
        Self { all, whole: true }
    }

    fn of_document(all: HashSet<String>) -> Self {
        let whole = ["__schema", "__type"].iter().any(|field| all.contains(*field));
        Self { all, whole }
    }
}

/// The words of an operation and its variables.
pub(crate) fn in_operation(request: &Request) -> Words {
    let mut words = HashSet::new();
    add(&request.query, &mut words);
    add_json(&serde_json::to_value(&request.variables).unwrap_or_default(), &mut words);
    Words::of_document(words)
}

/// The words of the address and the body.
pub(crate) fn in_http(request: &HttpRequest) -> Words {
    let mut words = HashSet::new();
    add(&decode(&request.url), &mut words);
    match serde_json::from_slice::<Json>(&request.body) {
        Ok(body) => {
            add_json(&body, &mut words);
            // REST and MCP choose the fields themselves
            if body.get("query").is_some_and(Json::is_string) {
                return Words::of_document(words);
            }
        }
        Err(_) => add(&String::from_utf8_lossy(&request.body), &mut words),
    }

    Words::whole(words)
}

pub(super) fn add(text: &str, words: &mut HashSet<String>) {
    for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if !word.is_empty() && !words.contains(word) {
            words.insert(word.to_owned());
        }
    }
}

fn add_json(value: &Json, words: &mut HashSet<String>) {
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
