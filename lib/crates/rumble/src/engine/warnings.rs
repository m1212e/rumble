//! What rumble tells the developer about: probable mistakes, found while it
//! runs.

use std::collections::HashSet;
use std::sync::Mutex;

use crate::engine::Warn;

pub(crate) struct Warnings {
    warn: Warn,

    /// What was said already, by [`once`](Self::once).
    said: Mutex<HashSet<String>>,
}

impl Warnings {
    pub fn new(warn: Warn) -> Self {
        Self { warn, said: Mutex::default() }
    }

    pub fn say(&self, message: &str) {
        (self.warn)(message);
    }

    /// Whether to say something about `what`: only the first time.
    pub fn is_new(&self, what: String) -> bool {
        self.said.lock().unwrap().insert(what)
    }
}
