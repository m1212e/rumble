//! The rules and filters hosts write, and what they get and answer.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use toasty_core::stmt::Expr;

use crate::Error;
use crate::meta::Meta;

/// The request context, as built by the host's context function.
pub type Ctx = Arc<dyn Any + Send + Sync>;

/// Who asks: what rules, application filters and guards decide by.
#[derive(Clone)]
pub struct Caller {
    /// The request context.
    pub ctx: Ctx,

    /// An AI agent is calling (see [`crate::Session::is_ai`]).
    pub is_ai: bool,
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What a rule grants when it applies.
#[derive(Debug, Clone, Default)]
pub struct Grant {
    /// The rows the rule applies to; `None` means every row.
    pub filter: Option<Expr>,

    /// The columns the rule exposes, by their names in the API; `None` means
    /// every column.
    pub columns: Option<Vec<String>>,

    /// The most rows a single read may return. It caps the whole read: with
    /// several rules the largest limit counts, and a rule without one lifts it.
    pub limit: Option<i64>,
}

impl Grant {
    /// Grants the rows matching `filter`.
    ///
    /// ```ignore
    /// Grant::filter(Post::fields().published().eq(true))
    /// ```
    pub fn filter(filter: impl Into<Expr>) -> Self {
        Self { filter: Some(filter.into()), ..Default::default() }
    }

    /// Grants every row.
    pub fn all() -> Self {
        Self::default()
    }

    /// Returns at most this many rows per read (see [`Grant::limit`](#structfield.limit)).
    pub fn limit(mut self, limit: i64) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// The answer of a rule evaluated against a request.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Everything, overriding every other rule of the action.
    Allow,

    /// Nothing from this rule.
    Deny,

    Grant(Grant),
}

impl From<Grant> for Outcome {
    fn from(g: Grant) -> Self {
        Outcome::Grant(g)
    }
}

impl<T> From<toasty::stmt::Expr<T>> for Grant {
    fn from(filter: toasty::stmt::Expr<T>) -> Self {
        Grant::filter(filter)
    }
}

impl<T> From<toasty::stmt::Expr<T>> for Outcome {
    fn from(filter: toasty::stmt::Expr<T>) -> Self {
        Outcome::Grant(filter.into())
    }
}

impl<T> From<Option<toasty::stmt::Expr<T>>> for Outcome {
    fn from(filter: Option<toasty::stmt::Expr<T>>) -> Self {
        filter.map(Outcome::from).unwrap_or(Outcome::Deny)
    }
}

pub type DynamicRule = Arc<dyn Fn(Caller) -> BoxFuture<Result<Outcome, Error>> + Send + Sync>;

#[derive(Clone)]
pub enum Rule {
    /// `allow(action)` without conditions.
    Bare,

    Static(Grant),
    Dynamic(DynamicRule),
}

/// An application level filter: gets the rows a read returned and answers
/// with the indices of the rows to keep. Long lists come in several calls:
/// limits, offsets and counts only count kept rows, so reading goes on until a
/// page is full, and a count reads every row the abilities grant. With several
/// filters, a row has to pass all of them.
pub type AppFilter = Arc<dyn Fn(Caller, FilterRows) -> BoxFuture<Result<Vec<usize>, Error>> + Send + Sync>;

/// The rows an application level filter judges, before column masks.
#[derive(Clone)]
pub struct FilterRows {
    pub rows: Arc<[crate::loader::Row]>,
    pub meta: Arc<Meta>,
}

impl FilterRows {
    /// The rows as JSON objects.
    pub fn json(&self) -> Result<Vec<serde_json::Value>, Error> {
        self.rows.iter().map(|r| r.to_json(&self.meta)).collect()
    }
}
