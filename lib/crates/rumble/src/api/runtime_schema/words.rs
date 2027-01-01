//! The words of a request that can be the names of tables and their fields.
//! Finding too many costs little, missing one would make a table unknown. So
//! nothing here knows GraphQL, REST or MCP: every word counts.

use std::collections::HashSet;

use serde_json::Value as Json;

use crate::engine::HttpRequest;
use crate::engine::async_graphql::Request;
use crate::engine::http::url::decode;

pub(super) fn in_text(text: &str) -> HashSet<String> {
    let mut words = HashSet::new();
    add(text, &mut words);
    words
}

/// The words of an operation and its variables.
pub(crate) fn in_operation(request: &Request) -> HashSet<String> {
    let mut words = in_text(&request.query);
    add_json(&serde_json::to_value(&request.variables).unwrap_or_default(), &mut words);
    words
}

/// The words of the address and the body.
pub(crate) fn in_http(request: &HttpRequest) -> HashSet<String> {
    let mut words = in_text(&decode(&request.url));
    match serde_json::from_slice(&request.body) {
        Ok(body) => add_json(&body, &mut words),
        Err(_) => add(&String::from_utf8_lossy(&request.body), &mut words),
    }

    words
}

fn add(text: &str, words: &mut HashSet<String>) {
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
