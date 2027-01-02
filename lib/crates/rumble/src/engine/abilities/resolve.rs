//! Resolves the rules for one request: which rows and columns its caller gets.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;
use tokio::sync::OnceCell;

use super::registry::{Access, AccessRules, AiHidden, Compiled};
use super::rule::{Caller, Ctx, Grant, JointGrants, ListLimit, Outcome, Placed, Rule};
use crate::engine::Error;
use crate::engine::filter;
use crate::engine::meta::{Meta, ModelMeta};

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

    /// Columns visible on some rows.
    pub groups: Vec<MaskGroup>,
}

impl Mask {
    /// The columns a row hides that is in none of the groups, by field index.
    pub(crate) fn hidden_outside_groups(&self) -> Vec<bool> {
        self.guaranteed.iter().map(|visible| !visible).collect()
    }
}

/// Columns that the same rows show.
#[derive(Debug, Clone)]
pub struct MaskGroup {
    pub rows: Expr,

    /// Field indexes.
    pub columns: Vec<usize>,
}

impl MaskGroup {
    /// Shows the columns on a row of the group.
    pub(crate) fn uncover(&self, hidden: &mut [bool]) {
        self.columns.iter().for_each(|column| hidden[*column] = false);
    }
}

/// The rules of a model and action, resolved for one request.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub filter: Expr,

    /// The most rows a list read may return.
    pub limit: ListLimit,
    pub columns: ColumnAccess,

    /// No rule grants anything.
    pub blocked: bool,

    /// What it is made of, unless a rule grants everything.
    pub(crate) grants: Arc<Vec<Placed<Grant>>>,
}

impl Resolved {
    pub fn unrestricted() -> Self {
        Self {
            filter: filter::always(),
            limit: ListLimit::Default,
            columns: ColumnAccess::All,
            blocked: false,
            grants: Default::default(),
        }
    }

    pub fn blocked() -> Self {
        Self { filter: filter::never(), blocked: true, ..Self::unrestricted() }
    }

    /// Tells the columns shown on some rows only.
    pub(crate) fn mask(&self) -> Option<Arc<Mask>> {
        match &self.columns {
            ColumnAccess::Masked(mask) => Some(mask.clone()),
            ColumnAccess::All => None,
        }
    }

    /// The rows matching `filter` (every row without one) that are granted. The
    /// rule comes first, so that Postgres joins its relations rather than those
    /// of a client's filter (see [`crate::engine::Limits::max_filter_joins`]).
    pub(crate) fn narrow(&self, filter: Option<Expr>) -> Expr {
        filter::and(vec![self.filter.clone(), filter.unwrap_or_else(filter::always)])
    }

    /// Whether any row may show column `index`.
    pub(crate) fn shows(&self, index: usize) -> bool {
        let shown = match &self.columns {
            ColumnAccess::All => true,
            ColumnAccess::Masked(mask) => {
                mask.guaranteed[index] || mask.groups.iter().any(|group| group.columns.contains(&index))
            }
        };

        shown && !self.blocked
    }

    /// Whether some of the rows do not show column `index`.
    pub(crate) fn hides(&self, index: usize) -> bool {
        matches!(&self.columns, ColumnAccess::Masked(mask) if !mask.guaranteed[index]) && !self.blocked
    }

    /// The rows exposing column `index`.
    pub fn exposing(&self, index: usize) -> Expr {
        let ColumnAccess::Masked(mask) = &self.columns else { return filter::always() };
        if mask.guaranteed[index] {
            return filter::always();
        }

        let groups = mask.groups.iter().filter(|group| group.columns.contains(&index));
        filter::or(groups.map(|group| group.rows.clone()).collect())
    }

    /// The rows exposing all of `fields`. Related rows only belong to a row if
    /// they expose the columns the relation joins on.
    pub(crate) fn exposing_all(&self, fields: &[usize]) -> Expr {
        filter::and(fields.iter().map(|index| self.exposing(*index)).collect())
    }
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
            AccessRules::Joint => return Err(Error::internal("a joint rule is asked for all of its models")),
        };

        let mut grants = Vec::new();
        let mut dynamic = Vec::new();
        for Placed { place, of: rule } in rules {
            match rule {
                Rule::Bare => {}
                Rule::Static(g) => grants.push(Placed { place: place.clone(), of: g.clone() }),
                Rule::Dynamic(f) => {
                    let outcome = f(caller.clone());
                    dynamic.push(async move { (place, outcome.await) });
                }
            }
        }

        // dynamic rules may be slow (e.g. call another service): run them at once
        let outcomes = futures_util::future::join_all(dynamic).await;
        for (place, outcome) in outcomes {
            match outcome? {
                Outcome::Allow => return Ok(Resolved::unrestricted()),
                Outcome::Deny => {}
                Outcome::Grant(g) => grants.push(Placed { place: place.clone(), of: g }),
            }
        }

        self.merged(meta, model, grants)
    }

    fn merged(&self, meta: &Meta, model: ModelId, grants: Vec<Placed<Grant>>) -> Result<Resolved, Error> {
        if grants.is_empty() {
            return Ok(Resolved::blocked());
        }

        merge(meta, model, grants, self.default_limit)
    }
}

/// Toasty and the planner have no comparison of an enum with its data.
pub(crate) fn refuse_whole_enum(meta: &Meta, model: ModelId, filter: &Expr) -> Result<(), Error> {
    let Some(name) = filter::whole_enum(meta, model, filter) else { return Ok(()) };
    Err(Error::new(format!(
        "an ability of `{}` compares a whole `{name}`, an enum with data: check its variant and fields instead",
        meta.model(model).name
    )))
}

/// OR-merges grants: a row is readable if any grant covers it; a column of a
/// row is readable if a grant covering the row exposes it.
fn merge(
    meta: &Meta,
    model: ModelId,
    placed: Vec<Placed<Grant>>,
    default_limit: Option<i64>,
) -> Result<Resolved, Error> {
    let m = meta.model(model);
    let grants: Vec<&Grant> = placed.iter().map(|g| &g.of).collect();
    grants.iter().filter_map(|g| g.filter.as_ref()).try_for_each(|filter| refuse_whole_enum(meta, model, filter))?;

    let filter = if grants.iter().any(|g| g.filter.is_none()) {
        filter::always()
    } else {
        filter::or(grants.iter().filter_map(|g| g.filter.clone()).collect())
    };

    let limit = ListLimit::largest(grants.iter().map(|g| g.limit), default_limit);
    let columns = exposed_columns(m, &grants)?;
    Ok(Resolved { filter, limit, columns, blocked: false, grants: Arc::new(placed) })
}

/// Which columns the grants expose on which rows.
fn exposed_columns(m: &ModelMeta, grants: &[&Grant]) -> Result<ColumnAccess, Error> {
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
        groups: groups.into_iter().map(|(filters, columns)| MaskGroup { rows: filter::or(filters), columns }).collect(),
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

/// What the joint rule answered to a request.
type JointOnce = OnceCell<Arc<JointGrants>>;

/// Resolved abilities of one request, each computed once.
pub(crate) struct RequestAbilities {
    compiled: Arc<Compiled>,
    cache: Mutex<HashMap<Access, Arc<Once>>>,
    joint: Mutex<Arc<JointOnce>>,

    /// The caller is an AI: what is hidden from AI is taken away.
    is_ai: bool,
}

impl RequestAbilities {
    pub fn new(compiled: Arc<Compiled>, is_ai: bool) -> Self {
        Self { compiled, cache: Mutex::default(), joint: Mutex::default(), is_ai }
    }

    /// Takes over what the joint rule answered to this request already.
    pub fn know(&self, granted: Arc<JointGrants>) {
        *self.joint.lock().unwrap() = Arc::new(OnceCell::new_with(Some(granted)));
    }

    /// The same abilities for a session of its own, which refreshes them itself.
    pub fn copied(&self) -> Self {
        let cache = Mutex::new(self.cache.lock().unwrap().clone());
        let joint = Mutex::new(self.joint.lock().unwrap().clone());
        Self { compiled: self.compiled.clone(), cache, joint, is_ai: self.is_ai }
    }

    pub async fn get(&self, meta: &Meta, model: ModelId, action: &str, ctx: &Ctx) -> Result<Arc<Resolved>, Error> {
        let cell = self.cache.lock().unwrap().entry((model, action.to_string())).or_default().clone();

        cell.get_or_try_init(|| async { self.resolve(meta, model, action, ctx).await.map(Arc::new) }).await.cloned()
    }

    async fn resolve(&self, meta: &Meta, model: ModelId, action: &str, ctx: &Ctx) -> Result<Resolved, Error> {
        let span = self.prepare_span(meta, model, action);
        let caller = Caller { ctx: ctx.clone(), is_ai: self.is_ai };
        let resolving = async {
            if !self.is_joint(model, action) {
                return self.compiled.resolve(meta, model, action, &caller).await;
            }

            let granted = self.joint_grants(&caller).await?;
            self.compiled.merged(meta, model, self.placed(&granted, model)?)
        };

        let mut resolved = tracing::Instrument::instrument(resolving, span.clone())
            .await
            .inspect_err(|e| crate::engine::telemetry::fail(&span, e.message()))?;

        if self.is_ai
            && let Some(hidden) = self.compiled.ai_hidden.get(&model)
        {
            resolved = hide(meta.model(model), resolved, hidden);
        }

        span.record("rumble.abilities.status", if resolved.blocked { "blocked" } else { "granted" });
        Ok(resolved)
    }

    fn is_joint(&self, model: ModelId, action: &str) -> bool {
        matches!(self.compiled.access.get(&(model, action.to_string())), Some(AccessRules::Joint))
    }

    async fn joint_grants(&self, caller: &Caller) -> Result<Arc<JointGrants>, Error> {
        let asked = self.joint.lock().unwrap().clone();
        let ask = || async {
            match &self.compiled.joint {
                Some(rule) => (rule.ask)(caller.clone()).await,
                None => Ok(Default::default()),
            }
        };

        asked.get_or_try_init(ask).await.cloned()
    }

    fn placed(&self, granted: &JointGrants, model: ModelId) -> Result<Vec<Placed<Grant>>, Error> {
        let (Some(rule), Some(grants)) = (&self.compiled.joint, granted.get(&model)) else { return Ok(Vec::new()) };
        let grants = grants.as_ref().map_err(Error::clone)?;
        Ok(grants.iter().map(|of| Placed { place: rule.place.clone(), of: of.clone() }).collect())
    }

    /// Fails when the caller's rights by now need a table this engine lacks. Any
    /// other error shows where the grants are needed.
    pub async fn check_joint(&self, ctx: &Ctx) -> Result<(), Error> {
        if self.compiled.joint.is_none() {
            return Ok(());
        }

        let caller = Caller { ctx: ctx.clone(), is_ai: self.is_ai };
        match self.joint_grants(&caller).await {
            Err(e) if e.is_schema_changed() => Err(e),
            _ => Ok(()),
        }
    }

    fn prepare_span(&self, meta: &Meta, model: ModelId, action: &str) -> tracing::Span {
        use tracing::field::Empty;

        let span = crate::engine::telemetry::span!(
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
                (rules.len(), rules.iter().filter(|r| matches!(r.of, Rule::Dynamic(_))).count())
            }
            Some(AccessRules::Unrestricted) => (1, 0),
            Some(AccessRules::Joint) => (1, 1),
            None => (0, 0),
        };

        span.record("rumble.abilities.total", total);
        span.record("rumble.abilities.dynamic", dynamic);
        span.record("rumble.abilities.static", total - dynamic);
        span
    }

    pub fn is_ai(&self) -> bool {
        self.is_ai
    }

    /// Forgets resolved abilities, e.g. between subscription events.
    pub fn refresh(&self) {
        *self.joint.lock().unwrap() = Default::default();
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

    for group in &mut mask.groups {
        group.columns.retain(|c| !columns.contains(c));
    }

    mask.groups.retain(|group| !group.columns.is_empty());
    Resolved { columns: ColumnAccess::Masked(Arc::new(mask)), ..resolved }
}
