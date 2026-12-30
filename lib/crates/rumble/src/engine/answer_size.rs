//! How large the answer to a request may get. The number of its rows says
//! little about that, as one of them can hold megabytes.
//!
//! An answer takes many times its size in memory while it is made, so it is
//! measured on the way: in Postgres, which keeps a list that is too long to
//! itself, as the rows arrive, and as the fields copy their values.

use std::sync::atomic::{AtomicU64, Ordering};

use async_graphql::{Response, Value as Gql};

use crate::engine::Error;
use crate::engine::instance::failure;

/// The code of the error in place of an answer that got too large.
pub const RESPONSE_TOO_LARGE: &str = "RESPONSE_TOO_LARGE";

/// The size of one answer: of the response to a request, or of a result of a
/// subscription.
pub(crate) struct AnswerSize {
    /// See [`crate::engine::Limits::max_response_bytes`].
    pub most: Option<u64>,

    /// Bytes of the rows read for it.
    read: AtomicU64,

    /// Bytes of the values written to it, which are more than were read when a
    /// field is asked for under several names.
    written: AtomicU64,
}

impl AnswerSize {
    pub fn new(most: Option<u64>) -> Self {
        Self { most, read: AtomicU64::new(0), written: AtomicU64::new(0) }
    }

    /// The statement that answers with the text of `list`, or with an empty one
    /// if that is too long.
    pub fn bound(&self, list: String) -> String {
        match self.most {
            Some(most) => {
                format!("SELECT CASE WHEN octet_length(a.t) <= {most} THEN a.t ELSE '' END FROM ({list}) a(t)")
            }
            None => list,
        }
    }

    /// Counts a text of [`bound`](Self::bound), before it is decoded.
    pub fn count_bound(&self, text: &str) -> Result<(), Error> {
        self.count_read(if text.is_empty() { u64::MAX / 2 } else { text.len() as u64 })
    }

    /// Counts rows that were read, before they are decoded.
    pub fn count_read(&self, bytes: u64) -> Result<(), Error> {
        self.read.fetch_add(bytes, Ordering::Relaxed);
        // the answer is replaced, so nobody sees this error
        if self.is_exceeded() { Err(Error::bad_request("the answer is too large")) } else { Ok(()) }
    }

    /// Counts a value about to be written; whether there is room for it.
    pub fn count_written(&self, bytes: usize) -> bool {
        let Some(most) = self.most else { return true };
        self.written.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64 <= most
    }

    fn is_exceeded(&self) -> bool {
        self.most.is_some_and(|most| [&self.read, &self.written].iter().any(|n| n.load(Ordering::Relaxed) > most))
    }

    /// Replaces a finished response that is too large, and starts anew for the
    /// next one.
    pub fn check(&self, response: &mut Response, is_mutation: bool) {
        let Some(most) = self.most else { return };
        if self.is_exceeded() || !fits(&response.data, &mut { most }) {
            let written = if is_mutation { " What the mutation wrote is saved." } else { "" };
            let message = format!(
                "the answer is larger than {most} bytes (limits.maxResponseBytes): \
                 ask for fewer rows with `limit`, or for fewer fields.{written}"
            );
            *response = failure(&message, RESPONSE_TOO_LARGE);
        }

        self.read.store(0, Ordering::Relaxed);
        self.written.store(0, Ordering::Relaxed);
    }
}

/// Whether the JSON of `value` has at most `left` bytes, which it takes them
/// from. Counts neither escapes nor the digits of numbers, as writing the JSON
/// to see would cost as much again.
fn fits(value: &Gql, left: &mut u64) -> bool {
    match value {
        Gql::String(text) => take(left, text.len() + 2),
        Gql::List(items) => take(left, items.len() + 2) && items.iter().all(|item| fits(item, left)),
        // quotes, colon and comma for each
        Gql::Object(fields) => fields.iter().all(|(name, value)| take(left, name.len() + 4) && fits(value, left)),
        _ => take(left, 4),
    }
}

fn take(left: &mut u64, bytes: usize) -> bool {
    let rest = left.checked_sub(bytes as u64);
    *left = rest.unwrap_or(0);
    rest.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits_in(most: u64, json: serde_json::Value) -> bool {
        fits(&Gql::from_json(json).unwrap(), &mut { most })
    }

    #[test]
    fn measures_about_the_json() {
        let json = serde_json::json!({ "users": [{ "id": "1", "name": "Ada" }, { "id": "2", "name": "Bob" }] });
        let bytes = json.to_string().len() as u64;
        assert!(fits_in(bytes + 10, json.clone()));
        assert!(!fits_in(bytes - 10, json));
        assert!(!fits_in(10, serde_json::json!(vec![1; 100])));
    }

    #[test]
    fn counts_each_answer_for_itself() {
        let size = AnswerSize::new(Some(10));
        let answer = |response: &mut Response| {
            size.check(response, false);
            response.errors.len()
        };

        assert!(size.count_read(10).is_ok());
        assert_eq!(answer(&mut Response::new(Gql::Null)), 0);
        assert!(size.count_read(10).is_ok());
        assert!(size.count_read(1).is_err());
        assert_eq!(answer(&mut Response::new(Gql::Null)), 1);
        assert!(size.count_written(10) && !size.count_written(1));
        assert_eq!(answer(&mut Response::new(Gql::Null)), 1);
        assert!(size.count_bound("").is_err());
        assert_eq!(answer(&mut Response::new(Gql::from("a longer text"))), 1);
        assert_eq!(answer(&mut Response::new(Gql::from("short"))), 0);
    }
}
