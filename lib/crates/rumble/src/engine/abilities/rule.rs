//! The rules and filters hosts write, and what they get and answer.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::engine::Error;
use crate::engine::meta::Meta;

/// The request context, as built by the host's context function.
pub type Ctx = Arc<dyn Any + Send + Sync>;

/// Who asks: what rules, application filters and guards decide by.
#[derive(Clone)]
pub struct Caller {
    /// The request context.
    pub ctx: Ctx,

    /// An AI agent is calling (see [`crate::engine::Session::is_ai`]).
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
    /// several rules the largest limit counts.
    pub limit: ListLimit,
}

/// The most rows a list may return.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListLimit {
    /// As many as [`Builder::default_limit`](crate::engine::Builder::default_limit)
    /// says. The host's own reads may ask for more.
    #[default]
    Default,

    /// So many, whatever the default.
    Rows(i64),

    /// All of them.
    Unlimited,
}

impl ListLimit {
    /// The number of rows; `None` for no limit.
    fn rows(self, default: Option<i64>) -> Option<i64> {
        match self {
            Self::Default => default,
            Self::Rows(rows) => Some(rows),
            Self::Unlimited => None,
        }
    }

    /// The one that allows the most.
    pub(crate) fn largest(limits: impl IntoIterator<Item = Self>, default: Option<i64>) -> Self {
        limits.into_iter().max_by_key(|limit| limit.rows(default).unwrap_or(i64::MAX)).unwrap_or_default()
    }

    /// How many rows a client gets that `asked` for a number of them.
    pub fn for_client(self, asked: Option<i64>, default: Option<i64>) -> Option<i64> {
        asked.into_iter().chain(self.rows(default)).min()
    }

    /// How many rows the host's own code gets. The default is only for reads
    /// that name no number.
    pub fn for_host(self, asked: Option<i64>, default: Option<i64>) -> Option<i64> {
        match self {
            Self::Default => asked.or(default),
            _ => self.for_client(asked, default),
        }
    }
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

    /// Returns at most this many rows per read, in place of the default limit
    /// (see [`Grant::limit`](#structfield.limit)).
    pub fn limit(mut self, limit: i64) -> Self {
        self.limit = ListLimit::Rows(limit);
        self
    }

    /// Lifts the default limit: a read may return every row.
    pub fn unlimited(mut self) -> Self {
        self.limit = ListLimit::Unlimited;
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

/// What a [`JointRule`] grants on each of its models: as if every grant came from
/// a rule of its own, and nothing on a model that is missing. An error only fails
/// reads of its model.
pub type JointGrants = HashMap<ModelId, Result<Vec<Grant>, Error>>;

pub type AskJoint = Arc<dyn Fn(Caller) -> BoxFuture<Result<Arc<JointGrants>, Error>> + Send + Sync>;

/// One rule for several models, which a request asks once for all of them.
#[derive(Clone)]
pub struct JointRule {
    /// Where the host wrote it, like that of other rules.
    pub place: Arc<str>,
    pub ask: AskJoint,
}

/// A rule or what it granted, and where the host wrote the rule: a place in its
/// code, for messages to its developer.
#[derive(Debug, Clone)]
pub(crate) struct Placed<T> {
    pub place: Arc<str>,
    pub of: T,
}

#[derive(Clone)]
pub enum Rule {
    /// `allow(action)` without conditions.
    Bare,

    Static(Grant),
    Dynamic(DynamicRule),
}

/// An application level filter: gets the rows a read returned and answers
/// with the indices of the rows to keep. A page gets shorter by the others, and
/// counts include them. With several filters, a row has to pass all of them.
pub type AppFilter = Arc<dyn Fn(Caller, FilterRows) -> BoxFuture<Result<Vec<usize>, Error>> + Send + Sync>;

/// The rows an application level filter judges, before column masks.
#[derive(Clone)]
pub struct FilterRows {
    pub rows: Arc<[crate::engine::loader::Row]>,
    pub meta: Arc<Meta>,
}

impl FilterRows {
    /// The rows as JSON objects.
    pub fn json(&self) -> Result<Vec<serde_json::Value>, Error> {
        self.rows.iter().map(|r| r.to_json(&self.meta)).collect()
    }
}
