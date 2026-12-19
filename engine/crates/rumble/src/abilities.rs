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

use crate::filter;
use crate::meta::Meta;
use crate::Error;

/// The request context, as built by the host's context function.
pub type Ctx = Arc<dyn Any + Send + Sync>;
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What a rule grants when it applies.
#[derive(Debug, Clone, Default)]
pub struct Grant {
    /// The rows the rule applies to; `None` means every row.
    pub filter: Option<Expr>,
    /// The columns the rule exposes; `None` means every column.
    pub columns: Option<Vec<String>>,
    /// The most rows a single read may return under this rule.
    pub limit: Option<i64>,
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
        Outcome::Grant(Grant {
            filter: Some(filter),
            ..Default::default()
        })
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

pub type DynamicRule = Arc<dyn Fn(Ctx) -> BoxFuture<Result<Outcome, Error>> + Send + Sync>;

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

impl RuleId {
    pub fn index(self) -> usize {
        self.0
    }

    pub fn from_index(index: usize) -> Self {
        Self(index)
    }
}

/// An application level filter: gets the rows a read returned (as JSON) and
/// answers with the indices of the rows to keep.
pub type AppFilter =
    Arc<dyn Fn(Ctx, Vec<serde_json::Value>) -> BoxFuture<Result<Vec<usize>, Error>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct Registry {
    rules: Vec<(ModelId, Vec<String>, Rule)>,
    app_filters: Vec<(ModelId, Vec<String>, AppFilter)>,
    ai_hidden: Vec<(ModelId, Option<Vec<String>>)>,
}

impl Registry {
    pub fn allow(&mut self, model: ModelId, actions: Vec<String>) -> RuleId {
        self.rules.push((model, actions, Rule::Bare));
        RuleId(self.rules.len() - 1)
    }

    pub fn set(&mut self, id: RuleId, rule: Rule) {
        self.rules[id.0].2 = rule;
    }

    pub fn rule_mut(&mut self, id: RuleId) -> &mut Rule {
        &mut self.rules[id.0].2
    }

    /// Registers an application level filter for reads of `actions`.
    pub fn app_filter(&mut self, model: ModelId, actions: Vec<String>, filter: AppFilter) {
        self.app_filters.push((model, actions, filter));
    }

    /// Hides `columns` of a model (or, with `None`, the whole model) from
    /// AI callers, whatever their other rules grant.
    pub fn hide_from_ai(&mut self, model: ModelId, columns: Option<Vec<String>>) {
        self.ai_hidden.push((model, columns));
    }

    /// What AI callers may not see, per model: `None` the whole model.
    pub(crate) fn compile_ai_hidden(&self, meta: &Meta) -> Result<HashMap<ModelId, Option<Vec<usize>>>, Error> {
        let mut out: HashMap<ModelId, Option<Vec<usize>>> = HashMap::new();
        for (model, columns) in &self.ai_hidden {
            let m = meta.model(*model);
            let Some(columns) = columns else {
                out.insert(*model, None);
                continue;
            };
            let mut indices = Vec::new();
            for name in columns {
                let c = m
                    .column(name)
                    .ok_or_else(|| Error::new(format!("unknown column `{name}` hidden from AI on `{}`", m.name)))?;
                if m.primary_key.contains(&c.index) {
                    return Err(Error::new(format!(
                        "`{name}` is the primary key of `{}`: hide the whole model from AI instead",
                        m.name
                    )));
                }
                indices.push(c.index);
            }
            if let Some(Some(existing)) = out.get_mut(model) {
                existing.extend(indices);
            } else if !out.contains_key(model) {
                out.insert(*model, Some(indices));
            }
        }
        Ok(out)
    }

    pub(crate) fn compile_app_filters(&self) -> HashMap<(ModelId, String), Vec<AppFilter>> {
        let mut out: HashMap<(ModelId, String), Vec<AppFilter>> = HashMap::new();
        for (model, actions, f) in &self.app_filters {
            for a in actions {
                out.entry((*model, a.clone())).or_default().push(f.clone());
            }
        }
        out
    }

    /// The rules of a model and action in registration order, after the
    /// registration semantics: a bare `allow` registered first grants
    /// everything and later rules are ignored; once a conditional rule is
    /// registered first, bare `allow` calls are ignored.
    pub(crate) fn compile(&self) -> HashMap<(ModelId, String), Access> {
        let mut out: HashMap<(ModelId, String), Access> = HashMap::new();
        for (model, actions, rule) in &self.rules {
            for action in actions {
                let entry = out.entry((*model, action.clone()));
                match entry {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(match rule {
                            Rule::Bare => Access::Unrestricted,
                            r => Access::Rules(vec![r.clone()]),
                        });
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => match o.get_mut() {
                        Access::Unrestricted => {}
                        Access::Rules(rules) => {
                            if !matches!(rule, Rule::Bare) {
                                rules.push(rule.clone());
                            }
                        }
                    },
                }
            }
        }
        out
    }
}

#[derive(Clone)]
pub(crate) enum Access {
    Unrestricted,
    Rules(Vec<Rule>),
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
        Self {
            filter: filter::always(),
            limit: None,
            columns: ColumnAccess::All,
            blocked: false,
        }
    }

    pub fn blocked() -> Self {
        Self {
            filter: filter::never(),
            limit: None,
            columns: ColumnAccess::All,
            blocked: true,
        }
    }
}

pub(crate) struct Compiled {
    pub access: HashMap<(ModelId, String), Access>,
    pub app_filters: HashMap<(ModelId, String), Vec<AppFilter>>,
    /// Hidden from AI callers: whole models (`None`) or columns.
    pub ai_hidden: HashMap<ModelId, Option<Vec<usize>>>,
}

impl Compiled {
    async fn resolve(
        &self,
        meta: &Meta,
        model: ModelId,
        action: &str,
        ctx: &Ctx,
    ) -> Result<Resolved, Error> {
        let Some(access) = self.access.get(&(model, action.to_string())) else {
            return Ok(Resolved::blocked());
        };
        let rules = match access {
            Access::Unrestricted => return Ok(Resolved::unrestricted()),
            Access::Rules(rules) => rules,
        };

        let mut grants = Vec::new();
        let mut dynamic = Vec::new();
        for rule in rules {
            match rule {
                Rule::Bare => {}
                Rule::Static(g) => grants.push(g.clone()),
                Rule::Dynamic(f) => dynamic.push(f(ctx.clone())),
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
    let filter = if grants.iter().any(|g| g.filter.is_none()) {
        filter::always()
    } else {
        filter::or(grants.iter().filter_map(|g| g.filter.clone()).collect())
    };
    let limit = if grants.iter().any(|g| g.limit.is_none()) {
        None
    } else {
        grants.iter().filter_map(|g| g.limit).max()
    };

    let all: BTreeSet<usize> = m.columns.iter().map(|c| c.index).collect();
    let mut rules = Vec::new();
    for g in &grants {
        let cols: BTreeSet<usize> = match &g.columns {
            None => all.clone(),
            Some(names) => names
                .iter()
                .map(|n| {
                    m.column(n).map(|c| c.index).ok_or_else(|| {
                        Error::new(format!("unknown column `{n}` in an ability of `{}`", m.name))
                    })
                })
                .collect::<Result<_, _>>()?,
        };
        rules.push((g.filter.clone(), cols));
    }

    let mut guaranteed: BTreeSet<usize> = BTreeSet::new();
    for (f, cols) in &rules {
        if f.is_none() {
            guaranteed.extend(cols.iter().copied());
        }
    }
    for c in &all {
        if rules.iter().all(|(_, cols)| cols.contains(c)) {
            guaranteed.insert(*c);
        }
    }

    let columns = if guaranteed == all {
        ColumnAccess::All
    } else {
        let mut groups: Vec<(Vec<Expr>, Vec<usize>)> = Vec::new();
        for (f, cols) in &rules {
            let Some(f) = f else { continue };
            let extra: Vec<usize> = cols.difference(&guaranteed).copied().collect();
            if extra.is_empty() {
                continue;
            }
            match groups.iter_mut().find(|(_, c)| *c == extra) {
                Some((filters, _)) => filters.push(f.clone()),
                None => groups.push((vec![f.clone()], extra)),
            }
        }
        let mut g = vec![false; m.field_count];
        for c in &guaranteed {
            g[*c] = true;
        }
        ColumnAccess::Masked(Arc::new(Mask {
            guaranteed: g,
            groups: groups
                .into_iter()
                .map(|(filters, cols)| (filter::or(filters), cols))
                .collect(),
        }))
    };

    Ok(Resolved {
        filter,
        limit,
        columns,
        blocked: false,
    })
}

/// Resolved abilities of one request, each computed once.
pub(crate) struct RequestAbilities {
    compiled: Arc<Compiled>,
    cache: Mutex<HashMap<(ModelId, String), Arc<OnceCell<Arc<Resolved>>>>>,
    /// The caller is an AI: what is hidden from AI is taken away.
    ai: bool,
}

impl RequestAbilities {
    pub fn new(compiled: Arc<Compiled>, ai: bool) -> Self {
        Self {
            compiled,
            cache: Mutex::default(),
            ai,
        }
    }

    pub async fn get(
        &self,
        meta: &Meta,
        model: ModelId,
        action: &str,
        ctx: &Ctx,
    ) -> Result<Arc<Resolved>, Error> {
        let cell = self
            .cache
            .lock()
            .unwrap()
            .entry((model, action.to_string()))
            .or_default()
            .clone();
        cell.get_or_try_init(|| async {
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
            if !span.is_disabled() {
                let (total, dynamic) = match self.compiled.access.get(&(model, action.to_string())) {
                    Some(Access::Rules(rules)) => {
                        (rules.len(), rules.iter().filter(|r| matches!(r, Rule::Dynamic(_))).count())
                    }
                    Some(Access::Unrestricted) => (1, 0),
                    None => (0, 0),
                };
                span.record("rumble.abilities.total", total);
                span.record("rumble.abilities.dynamic", dynamic);
                span.record("rumble.abilities.static", total - dynamic);
            }
            let mut resolved = tracing::Instrument::instrument(self.compiled.resolve(meta, model, action, ctx), span.clone()).await;
            if self.ai {
                if let (Ok(r), Some(hidden)) = (&resolved, self.compiled.ai_hidden.get(&model)) {
                    resolved = Ok(hide(meta, model, r.clone(), hidden.as_deref()));
                }
            }
            match &resolved {
                Ok(r) => {
                    span.record("rumble.abilities.status", if r.blocked { "blocked" } else { "granted" });
                }
                Err(e) => crate::telemetry::fail(&span, e.message()),
            }
            resolved.map(Arc::new)
        })
        .await
        .cloned()
    }

    pub fn ai(&self) -> bool {
        self.ai
    }

    /// Forgets resolved abilities, e.g. between subscription events.
    pub fn refresh(&self) {
        self.cache.lock().unwrap().clear();
    }
}

/// Takes away what is hidden from AI callers: the whole model (`None`) or
/// columns, on every row.
fn hide(meta: &Meta, model: ModelId, resolved: Resolved, columns: Option<&[usize]>) -> Resolved {
    let Some(columns) = columns else { return Resolved::blocked() };
    if resolved.blocked {
        return resolved;
    }
    let m = meta.model(model);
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
