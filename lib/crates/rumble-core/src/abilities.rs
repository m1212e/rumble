//! Ability rules: who may do what on which rows and columns.
//!
//! Rules are registered once at startup. Per request, the rules of a model
//! and action are resolved into one [`Resolved`]: the row filter, the row
//! limit and which columns each row may show.

use std::any::Any;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;
use tokio::sync::OnceCell;

use crate::Error;
use crate::filter;
use crate::meta::{Meta, ModelMeta};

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

    /// The most rows a single read may return under this rule.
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

    /// Returns at most this many rows per read.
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

impl From<Expr> for Outcome {
    fn from(filter: Expr) -> Self {
        Outcome::Grant(Grant { filter: Some(filter), ..Default::default() })
    }
}

impl From<Option<Expr>> for Outcome {
    fn from(filter: Option<Expr>) -> Self {
        match filter {
            Some(f) => f.into(),
            None => Outcome::Deny,
        }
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

/// Identifies a registered rule so a builder can refine it.
#[derive(Debug, Clone, Copy)]
pub struct RuleId(usize);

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

/// A model, and an action on it.
pub(crate) type Access = (ModelId, String);

/// Something registered for several actions of a model.
#[derive(Clone)]
struct Registered<T> {
    model: ModelId,
    actions: Vec<String>,
    entry: T,
}

/// What a model hides from AI callers.
#[derive(Clone, Debug)]
pub(crate) enum AiHidden<C> {
    Model,
    Columns(Vec<C>),
}

#[derive(Clone, Default)]
pub struct Registry {
    rules: Vec<Registered<Rule>>,
    app_filters: Vec<Registered<AppFilter>>,

    /// Columns by their names in the API.
    ai_hidden: Vec<(ModelId, AiHidden<String>)>,
}

impl Registry {
    pub fn allow(&mut self, model: ModelId, actions: Vec<String>) -> RuleId {
        self.rules.push(Registered { model, actions, entry: Rule::Bare });
        RuleId(self.rules.len() - 1)
    }

    pub fn set(&mut self, id: RuleId, rule: Rule) {
        self.rules[id.0].entry = rule;
    }

    /// Registers an application level filter for reads of `actions`.
    pub fn app_filter(&mut self, model: ModelId, actions: Vec<String>, filter: AppFilter) {
        self.app_filters.push(Registered { model, actions, entry: filter });
    }

    /// Hides `columns` of a model (or, with `None`, the whole model) from
    /// AI callers, whatever their other rules grant.
    pub fn hide_from_ai(&mut self, model: ModelId, columns: Option<Vec<String>>) {
        self.ai_hidden.push((model, columns.map_or(AiHidden::Model, AiHidden::Columns)));
    }

    /// What AI callers may not see, with columns by their field index.
    pub(crate) fn compile_ai_hidden(&self, meta: &Meta) -> Result<HashMap<ModelId, AiHidden<usize>>, Error> {
        let mut out = HashMap::new();
        for (model, hidden) in &self.ai_hidden {
            let known = out.entry(*model).or_insert(AiHidden::Columns(vec![]));
            match hidden {
                AiHidden::Model => *known = AiHidden::Model,
                AiHidden::Columns(names) => {
                    let columns = columns_to_hide(meta.model(*model), names)?;
                    // a hidden model stays hidden
                    if let AiHidden::Columns(known) = known {
                        known.extend(columns);
                    }
                }
            }
        }

        Ok(out)
    }

    pub(crate) fn compile_app_filters(&self) -> HashMap<Access, Vec<AppFilter>> {
        let mut out: HashMap<Access, Vec<AppFilter>> = HashMap::new();
        for Registered { model, actions, entry: filter } in &self.app_filters {
            for action in actions {
                out.entry((*model, action.clone())).or_default().push(filter.clone());
            }
        }

        out
    }

    /// The rules per model and action. An `allow` without conditions grants
    /// everything, so conditional rules next to it are an error: they would
    /// restrict nothing.
    pub(crate) fn compile(&self, meta: &Meta) -> Result<HashMap<Access, AccessRules>, Error> {
        let mut out = HashMap::new();
        for Registered { model, actions, entry: rule } in &self.rules {
            for action in actions {
                let access = out.entry((*model, action.clone())).or_insert_with(|| match rule {
                    Rule::Bare => AccessRules::Unrestricted,
                    _ => AccessRules::Conditional(vec![]),
                });

                match (access, rule) {
                    (AccessRules::Unrestricted, Rule::Bare) => {}
                    (AccessRules::Conditional(rules), Rule::Static(_) | Rule::Dynamic(_)) => rules.push(rule.clone()),
                    _ => return Err(conflicting_rules(&meta.model(*model).name, action)),
                }
            }
        }

        Ok(out)
    }
}

/// The field indices of the columns `names` hide from AI callers.
fn columns_to_hide(m: &ModelMeta, names: &[String]) -> Result<Vec<usize>, Error> {
    let to_hide = |name: &String| {
        let unknown = || Error::new(format!("unknown column `{name}` hidden from AI on `{}`", m.name));
        let column = m.column(name).ok_or_else(unknown)?;
        if m.primary_key.contains(&column.index) {
            return Err(Error::new(format!(
                "`{name}` is the primary key of `{}`: hide the whole model from AI instead",
                m.name
            )));
        }

        Ok(column.index)
    };

    names.iter().map(to_hide).collect()
}

fn conflicting_rules(model: &str, action: &str) -> Error {
    Error::new(format!(
        "`{model}` allows `{action}` both without and with conditions: the rule without conditions grants \
         everything, so the others have no effect. Remove one of them."
    ))
}

#[derive(Clone)]
pub(crate) enum AccessRules {
    Unrestricted,
    Conditional(Vec<Rule>),
}

/// Which columns the rows of a read may show.
#[derive(Debug, Clone)]
pub enum ColumnAccess {
    All,
    Masked(Arc<Mask>),
}

#[derive(Debug, Clone)]
pub struct Mask {
    /// Indexed by field: visible on every row.
    pub guaranteed: Vec<bool>,

    /// Columns visible on the rows matching the filter.
    pub groups: Vec<(Expr, Vec<usize>)>,
}

/// The rules of a model and action, resolved for one request.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub filter: Expr,
    pub limit: Option<i64>,
    pub columns: ColumnAccess,

    /// No rule grants anything.
    pub blocked: bool,
}

impl Resolved {
    pub fn unrestricted() -> Self {
        Self { filter: filter::always(), limit: None, columns: ColumnAccess::All, blocked: false }
    }

    pub fn blocked() -> Self {
        Self { filter: filter::never(), limit: None, columns: ColumnAccess::All, blocked: true }
    }

    /// The rows matching `filter` (every row without one) that are granted.
    pub(crate) fn narrow(&self, filter: Option<Expr>) -> Expr {
        filter::and(vec![filter.unwrap_or_else(filter::always), self.filter.clone()])
    }
}

pub(crate) struct Compiled {
    pub access: HashMap<Access, AccessRules>,
    pub app_filters: HashMap<Access, Vec<AppFilter>>,
    pub ai_hidden: HashMap<ModelId, AiHidden<usize>>,
}

impl Compiled {
    pub fn has_app_filter(&self, model: ModelId, action: &str) -> bool {
        self.app_filters.contains_key(&(model, action.to_string()))
    }

    async fn resolve(&self, meta: &Meta, model: ModelId, action: &str, caller: &Caller) -> Result<Resolved, Error> {
        let Some(access) = self.access.get(&(model, action.to_string())) else {
            return Ok(Resolved::blocked());
        };

        let rules = match access {
            AccessRules::Unrestricted => return Ok(Resolved::unrestricted()),
            AccessRules::Conditional(rules) => rules,
        };

        let mut grants = Vec::new();
        let mut dynamic = Vec::new();
        for rule in rules {
            match rule {
                Rule::Bare => {}
                Rule::Static(g) => grants.push(g.clone()),
                Rule::Dynamic(f) => dynamic.push(f(caller.clone())),
            }
        }

        // dynamic rules may be slow (e.g. call another service): run them at once
        let outcomes = futures_util::future::join_all(dynamic).await;
        for outcome in outcomes {
            let outcome = outcome?;
            match outcome {
                Outcome::Allow => return Ok(Resolved::unrestricted()),
                Outcome::Deny => {}
                Outcome::Grant(g) => grants.push(g),
            }
        }

        if grants.is_empty() {
            return Ok(Resolved::blocked());
        }

        merge(meta, model, grants)
    }
}

/// OR-merges grants: a row is readable if any grant covers it; a column of a
/// row is readable if a grant covering the row exposes it.
fn merge(meta: &Meta, model: ModelId, grants: Vec<Grant>) -> Result<Resolved, Error> {
    let m = meta.model(model);
    if let Some(name) = grants.iter().find_map(|g| filter::whole_enum(meta, model, g.filter.as_ref()?)) {
        return Err(Error::new(format!(
            "an ability of `{}` compares a whole `{name}`, an enum with data: check its variant and fields instead",
            m.name
        )));
    }

    let filter = if grants.iter().any(|g| g.filter.is_none()) {
        filter::always()
    } else {
        filter::or(grants.iter().filter_map(|g| g.filter.clone()).collect())
    };

    let limit =
        if grants.iter().any(|g| g.limit.is_none()) { None } else { grants.iter().filter_map(|g| g.limit).max() };

    Ok(Resolved { filter, limit, columns: exposed_columns(m, &grants)?, blocked: false })
}

/// Which columns the grants expose on which rows.
fn exposed_columns(m: &ModelMeta, grants: &[Grant]) -> Result<ColumnAccess, Error> {
    let all: BTreeSet<usize> = m.columns.iter().map(|c| c.index).collect();
    let exposed = grants.iter().map(|g| granted_columns(m, g)).collect::<Result<Vec<_>, _>>()?;

    // on every row: by a grant without a filter, or by each of them
    let everywhere = |c: &usize| {
        let on_every_row = grants.iter().zip(&exposed).any(|(g, columns)| g.filter.is_none() && columns.contains(c));
        on_every_row || exposed.iter().all(|columns| columns.contains(c))
    };

    let guaranteed: BTreeSet<usize> = all.iter().copied().filter(everywhere).collect();
    if guaranteed == all {
        return Ok(ColumnAccess::All);
    }

    // the filters that expose the same further columns, together
    let mut groups: Vec<(Vec<Expr>, Vec<usize>)> = Vec::new();
    for (grant, columns) in grants.iter().zip(&exposed) {
        let Some(filter) = &grant.filter else { continue };
        let extra: Vec<usize> = columns.difference(&guaranteed).copied().collect();
        if extra.is_empty() {
            continue;
        }

        match groups.iter_mut().find(|(_, columns)| *columns == extra) {
            Some((filters, _)) => filters.push(filter.clone()),
            None => groups.push((vec![filter.clone()], extra)),
        }
    }

    Ok(ColumnAccess::Masked(Arc::new(Mask {
        guaranteed: (0..m.field_count).map(|i| guaranteed.contains(&i)).collect(),
        groups: groups.into_iter().map(|(filters, columns)| (filter::or(filters), columns)).collect(),
    })))
}

fn granted_columns(m: &ModelMeta, grant: &Grant) -> Result<BTreeSet<usize>, Error> {
    let Some(names) = &grant.columns else {
        return Ok(m.columns.iter().map(|c| c.index).collect());
    };

    names
        .iter()
        .map(|n| {
            m.column(n)
                .map(|c| c.index)
                .ok_or_else(|| Error::new(format!("unknown column `{n}` in an ability of `{}`", m.name)))
        })
        .collect()
}

/// An ability, resolved by the first to ask for it.
type Once = OnceCell<Arc<Resolved>>;

/// Resolved abilities of one request, each computed once.
pub(crate) struct RequestAbilities {
    compiled: Arc<Compiled>,
    cache: Mutex<HashMap<Access, Arc<Once>>>,

    /// The caller is an AI: what is hidden from AI is taken away.
    ai: bool,
}

impl RequestAbilities {
    pub fn new(compiled: Arc<Compiled>, ai: bool) -> Self {
        Self { compiled, cache: Mutex::default(), ai }
    }

    pub async fn get(&self, meta: &Meta, model: ModelId, action: &str, ctx: &Ctx) -> Result<Arc<Resolved>, Error> {
        let cell = self.cache.lock().unwrap().entry((model, action.to_string())).or_default().clone();

        cell.get_or_try_init(|| async { self.resolve(meta, model, action, ctx).await.map(Arc::new) }).await.cloned()
    }

    async fn resolve(&self, meta: &Meta, model: ModelId, action: &str, ctx: &Ctx) -> Result<Resolved, Error> {
        let span = self.prepare_span(meta, model, action);
        let caller = Caller { ctx: ctx.clone(), is_ai: self.ai };
        let resolving = self.compiled.resolve(meta, model, action, &caller);
        let mut resolved = tracing::Instrument::instrument(resolving, span.clone())
            .await
            .inspect_err(|e| crate::telemetry::fail(&span, e.message()))?;

        if self.ai
            && let Some(hidden) = self.compiled.ai_hidden.get(&model)
        {
            resolved = hide(meta.model(model), resolved, hidden);
        }

        span.record("rumble.abilities.status", if resolved.blocked { "blocked" } else { "granted" });
        Ok(resolved)
    }

    fn prepare_span(&self, meta: &Meta, model: ModelId, action: &str) -> tracing::Span {
        use tracing::field::Empty;

        let span = crate::telemetry::span!(
            "rumble.abilities.prepare",
            rumble.table = meta.model(model).name.as_str(),
            rumble.action = action,
            rumble.abilities.total = Empty,
            rumble.abilities.dynamic = Empty,
            rumble.abilities.static = Empty,
            rumble.abilities.status = Empty,
        );

        if span.is_disabled() {
            return span;
        }

        let (total, dynamic) = match self.compiled.access.get(&(model, action.to_string())) {
            Some(AccessRules::Conditional(rules)) => {
                (rules.len(), rules.iter().filter(|r| matches!(r, Rule::Dynamic(_))).count())
            }
            Some(AccessRules::Unrestricted) => (1, 0),
            None => (0, 0),
        };

        span.record("rumble.abilities.total", total);
        span.record("rumble.abilities.dynamic", dynamic);
        span.record("rumble.abilities.static", total - dynamic);
        span
    }

    pub fn ai(&self) -> bool {
        self.ai
    }

    /// Forgets resolved abilities, e.g. between subscription events.
    pub fn refresh(&self) {
        self.cache.lock().unwrap().clear();
    }
}

/// Takes away what is hidden from AI callers, on every row.
fn hide(m: &ModelMeta, resolved: Resolved, hidden: &AiHidden<usize>) -> Resolved {
    let AiHidden::Columns(columns) = hidden else { return Resolved::blocked() };
    if resolved.blocked {
        return resolved;
    }

    let mut mask = match &resolved.columns {
        ColumnAccess::All => {
            let mut guaranteed = vec![false; m.field_count];
            for c in &m.columns {
                guaranteed[c.index] = true;
            }

            Mask { guaranteed, groups: vec![] }
        }
        ColumnAccess::Masked(mask) => (**mask).clone(),
    };

    for c in columns {
        mask.guaranteed[*c] = false;
    }

    for (_, cols) in &mut mask.groups {
        cols.retain(|c| !columns.contains(c));
    }

    mask.groups.retain(|(_, cols)| !cols.is_empty());
    Resolved { columns: ColumnAccess::Masked(Arc::new(mask)), ..resolved }
}
