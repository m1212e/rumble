//! Who may do what: rules on models and filters in your own code.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;

use rumble_core::loader::hkey;
use rumble_core::{AppFilter, Caller, FilterRows, Rule, RuleId};
use toasty::schema::Model;
use toasty::stmt::IntoExpr;

use crate::rows::{key_of, load_row};
use crate::{Actions, BoxFuture, Columns, Error, Grant, Outcome, Rumble, columns, context};

impl Rumble {
    /// The abilities of a model: who may do what with its rows. Nothing is
    /// allowed until you allow it.
    ///
    /// ```ignore
    /// r.abilities::<Post>().allow("read");
    /// ```
    pub fn abilities<M: Model>(&self) -> ModelAbilities<'_, M> {
        ModelAbilities { r: self, _model: PhantomData }
    }
}

/// Restricts a rule made by [`ModelAbilities::allow`].
pub struct RuleBuilder<'r, M> {
    r: &'r Rumble,
    id: RuleId,
    columns: Option<Vec<String>>,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> RuleBuilder<'_, M> {
    /// Limits the rule to these columns, on every row or on those of
    /// [`when`](Self::when).
    ///
    /// ```ignore
    /// r.abilities::<User>().allow("read").columns(|u| (u.id(), u.name()));
    /// ```
    pub fn columns<K: Columns<M>>(mut self, pick: impl FnOnce(M::Path<M>) -> K) -> Self {
        let columns = columns::names::<M, K>(pick);
        let grant = only(&columns, Grant::all());
        self.r.configure("columns()", |b| b.abilities.set(self.id, Rule::Static(grant)));
        self.columns = Some(columns);
        self
    }

    /// Limits the rule, usually to the rows the request context may see.
    /// Pass a condition, or a function of the context returning one. `None`
    /// grants nothing. Take a `bool` as well to learn whether an AI agent is
    /// calling (see [`Resolve::is_ai`](crate::Resolve::is_ai)).
    ///
    /// ```ignore
    /// r.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().author_id().eq(me.id));
    /// r.abilities::<Post>().allow("update").when(|me: &Me| me.user_id.map(|id| Post::fields().author_id().eq(id)));
    /// // agents delete drafts only
    /// r.abilities::<Post>().allow("delete").when(|me: &Me, is_ai: bool| {
    ///     let own = Post::fields().author_id().eq(me.id);
    ///     if is_ai { own.and(Post::fields().published().eq(false)) } else { own }
    /// });
    /// ```
    pub fn when<K>(self, rule: impl IntoRule<K>) {
        let rule = match self.columns {
            Some(columns) => limit_columns(rule.into_rule(), columns),
            None => rule.into_rule(),
        };

        self.r.configure("when()", |b| b.abilities.set(self.id, rule));
    }
}

/// `rule` granting no more than `columns`.
fn limit_columns(rule: Rule, columns: Vec<String>) -> Rule {
    match rule {
        Rule::Bare => Rule::Static(only(&columns, Grant::all())),
        Rule::Static(grant) => Rule::Static(only(&columns, grant)),
        Rule::Dynamic(rule) => {
            let columns = Arc::new(columns);

            Rule::Dynamic(Arc::new(move |caller: Caller| {
                let (outcome, columns) = (rule(caller), columns.clone());

                Box::pin(async move {
                    Ok(match outcome.await? {
                        Outcome::Allow => only(&columns, Grant::all()).into(),
                        Outcome::Deny => Outcome::Deny,
                        Outcome::Grant(grant) => only(&columns, grant).into(),
                    })
                })
            }))
        }
    }
}

/// `grant` without the columns that are not in `columns`.
fn only(columns: &[String], mut grant: Grant) -> Grant {
    grant.columns = Some(match grant.columns {
        Some(granted) => granted.into_iter().filter(|c| columns.contains(c)).collect(),
        None => columns.to_vec(),
    });

    grant
}

/// Something [`RuleBuilder::when`] takes: a Toasty expression, a [`Grant`],
/// or a function (sync or async) of the context returning one, an
/// [`Outcome`] or `None`. The function may take a second argument: whether an
/// AI agent is calling. `K` tells the kinds apart; it is inferred.
pub trait IntoRule<K> {
    fn into_rule(self) -> Rule;
}

#[doc(hidden)]
pub struct Fixed;

#[doc(hidden)]
pub struct FromContext<C, O>(PhantomData<fn(&C) -> O>);

#[doc(hidden)]
pub struct FromContextAsync<C, O, Fut>(PhantomData<(C, O, Fut)>);

#[doc(hidden)]
pub struct FromCaller<C, O>(PhantomData<fn(&C) -> O>);

#[doc(hidden)]
pub struct FromCallerAsync<C, O, Fut>(PhantomData<(C, O, Fut)>);

impl<G: Into<Grant>> IntoRule<Fixed> for G {
    fn into_rule(self) -> Rule {
        Rule::Static(self.into())
    }
}

impl<F, C, O> IntoRule<FromContext<C, O>> for F
where
    F: Fn(&C) -> O + Send + Sync + 'static,
    C: Send + Sync + 'static,
    O: Into<Outcome>,
{
    fn into_rule(self) -> Rule {
        (move |context: &C, _: bool| self(context)).into_rule()
    }
}

impl<F, C, O> IntoRule<FromCaller<C, O>> for F
where
    F: Fn(&C, bool) -> O + Send + Sync + 'static,
    C: Send + Sync + 'static,
    O: Into<Outcome>,
{
    fn into_rule(self) -> Rule {
        Rule::Dynamic(Arc::new(move |Caller { ctx, is_ai }| {
            let outcome = context::borrow::<C>(&ctx).map(|context| self(context, is_ai).into());
            Box::pin(async move { outcome })
        }))
    }
}

impl<F, C, O, Fut> IntoRule<FromContextAsync<C, O, Fut>> for F
where
    F: Fn(Arc<C>) -> Fut + Send + Sync + 'static,
    C: Send + Sync + 'static,
    O: Into<Outcome>,
    Fut: Future<Output = Result<O, Error>> + Send + 'static,
{
    fn into_rule(self) -> Rule {
        (move |context: Arc<C>, _: bool| self(context)).into_rule()
    }
}

impl<F, C, O, Fut> IntoRule<FromCallerAsync<C, O, Fut>> for F
where
    F: Fn(Arc<C>, bool) -> Fut + Send + Sync + 'static,
    C: Send + Sync + 'static,
    O: Into<Outcome>,
    Fut: Future<Output = Result<O, Error>> + Send + 'static,
{
    fn into_rule(self) -> Rule {
        let f = Arc::new(self);

        Rule::Dynamic(Arc::new(move |Caller { ctx, is_ai }| {
            let f = f.clone();
            Box::pin(async move { Ok(f(context::downcast::<C>(ctx)?, is_ai).await?.into()) })
        }))
    }
}

/// The abilities of the model `M`, from [`Rumble::abilities`].
pub struct ModelAbilities<'r, M> {
    r: &'r Rumble,
    _model: PhantomData<fn() -> M>,
}

impl<'r, M: Model + IntoExpr<M> + Send + 'static> ModelAbilities<'r, M> {
    /// Allows actions on this model, on every row and column unless you add
    /// [`when`](RuleBuilder::when) or [`columns`](RuleBuilder::columns).
    /// Several restricted rules add up. Next to an unrestricted rule for the
    /// same action they are an error, as they would have no effect.
    ///
    /// ```ignore
    /// r.abilities::<Post>().allow(["read", "update"]);
    /// ```
    pub fn allow(&self, actions: impl Actions) -> RuleBuilder<'r, M> {
        let id = self.r.configure("allow()", |b| b.abilities.allow(M::id(), actions.names()));
        RuleBuilder { r: self.r, id, columns: None, _model: PhantomData }
    }

    /// Filters rows in your own code after they are read, for checks the
    /// database can't do. A page is read until enough rows are kept, and a
    /// count reads every row, so prefer [`allow`](Self::allow) for tables with
    /// many rows. Finish it with [`keep`](FilterBuilder::keep) or
    /// [`by`](FilterBuilder::by). With several filters, a row has to pass all
    /// of them.
    ///
    /// ```ignore
    /// r.abilities::<Post>().filter("read").keep(|me: &Me, post| me.may_see(&post.title));
    /// ```
    pub fn filter(&self, actions: impl Actions) -> FilterBuilder<'r, M> {
        self.r.configure("filter()", |_| ());

        FilterBuilder { r: self.r, actions: actions.names(), _model: PhantomData }
    }

    /// Hides the whole model from AI callers: their reads find nothing, and
    /// MCP offers no tools or fields for it.
    pub fn hide_from_ai(&self) {
        self.r.configure("hide_from_ai()", |b| b.abilities.hide_from_ai(M::id(), None));
    }

    /// Hides columns from AI callers on every row, whatever their rules grant.
    ///
    /// ```ignore
    /// r.abilities::<User>().hide_columns_from_ai(|u| u.email());
    /// ```
    pub fn hide_columns_from_ai<K: Columns<M>>(&self, pick: impl FnOnce(M::Path<M>) -> K) {
        let columns = columns::names::<M, K>(pick);
        self.r.configure("hide_columns_from_ai()", |b| b.abilities.hide_from_ai(M::id(), Some(columns)));
    }
}

/// A filter in your own code, from [`ModelAbilities::filter`].
#[must_use = "a filter does nothing until `by` or `keep` gets its function"]
pub struct FilterBuilder<'r, M> {
    r: &'r Rumble,
    actions: Vec<String>,
    _model: PhantomData<fn() -> M>,
}

/// A filter with what it loads first, from [`FilterBuilder::prefetch`].
#[must_use = "a filter does nothing until `by` or `keep` gets its function"]
pub struct PrefetchedFilter<'r, M, C, P> {
    filter: FilterBuilder<'r, M>,
    prefetch: Prefetch<C, P>,
}

type Prefetch<C, P> = Arc<dyn Fn(Arc<C>) -> BoxFuture<Result<P, Error>> + Send + Sync>;

/// What [`FilterBuilder::by`] gets.
pub struct FilterArgs<C, M, P = ()> {
    /// The request context.
    pub context: Arc<C>,

    /// Whether an AI agent is calling (see
    /// [`Resolve::is_ai`](crate::Resolve::is_ai)).
    pub is_ai: bool,

    /// The rows the read returned.
    pub entities: Vec<M>,

    /// What [`prefetch`](FilterBuilder::prefetch) returned.
    pub prefetched: P,
}

impl<'r, M: Model + IntoExpr<M> + Send + 'static> FilterBuilder<'r, M> {
    /// Loads what the filter needs once per read, e.g. the caller's
    /// permissions from another service.
    ///
    /// ```ignore
    /// r.abilities::<Post>()
    ///     .filter("read")
    ///     .prefetch(|me: Arc<Me>| async move { hidden_titles_of(me.user_id).await })
    ///     .keep(|_, post, hidden| !hidden.contains(&post.title));
    /// ```
    pub fn prefetch<C, P, Fut>(self, f: impl Fn(Arc<C>) -> Fut + Send + Sync + 'static) -> PrefetchedFilter<'r, M, C, P>
    where
        C: Send + Sync + 'static,
        P: Send + 'static,
        Fut: Future<Output = Result<P, Error>> + Send + 'static,
    {
        PrefetchedFilter { filter: self, prefetch: Arc::new(move |caller| Box::pin(f(caller))) }
    }

    /// Keeps the rows `keep` says yes to.
    ///
    /// ```ignore
    /// r.abilities::<Post>().filter("read").keep(|me: &Me, post| me.may_see(&post.title));
    /// ```
    pub fn keep<C: Send + Sync + 'static>(self, keep: impl Fn(&C, &M) -> bool + Send + Sync + 'static) {
        self.without_prefetch().keep(move |caller, row, ()| keep(caller, row));
    }

    /// Keeps the rows `by` returns: for checks that wait for something, that
    /// look at all rows at once, or that treat AI agents differently.
    ///
    /// ```ignore
    /// r.abilities::<Post>().filter("read").by(|f: FilterArgs<Me, Post>| async move {
    ///     visible_to(f.context.user_id, f.entities).await
    /// });
    /// ```
    pub fn by<C, Fut>(self, by: impl Fn(FilterArgs<C, M>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<M>, Error>> + Send + 'static,
    {
        self.without_prefetch().by(by);
    }

    fn without_prefetch<C: Send + Sync + 'static>(self) -> PrefetchedFilter<'r, M, C, ()> {
        self.prefetch(|_| async { Ok(()) })
    }
}

impl<M, C, P> PrefetchedFilter<'_, M, C, P>
where
    M: Model + IntoExpr<M> + Send + 'static,
    C: Send + Sync + 'static,
    P: Send + 'static,
{
    /// Keeps the rows `keep` says yes to; it gets what was prefetched last.
    /// See [`FilterBuilder::prefetch`].
    pub fn keep(self, keep: impl Fn(&C, &M, &P) -> bool + Send + Sync + 'static) {
        self.by(move |f| {
            let kept = f.entities.into_iter().filter(|row| keep(&f.context, row, &f.prefetched)).collect();
            async { Ok(kept) }
        });
    }

    /// Keeps the rows `by` returns. See [`FilterBuilder::by`].
    pub fn by<Fut>(self, by: impl Fn(FilterArgs<C, M, P>) -> Fut + Send + Sync + 'static)
    where
        Fut: Future<Output = Result<Vec<M>, Error>> + Send + 'static,
    {
        let by = Arc::new(by);
        let prefetch = self.prefetch;
        let filter: AppFilter = Arc::new(move |Caller { ctx, is_ai }, input: FilterRows| {
            let (by, prefetch) = (by.clone(), prefetch.clone());

            Box::pin(async move {
                let caller = context::downcast::<C>(ctx)?;
                if input.rows.is_empty() {
                    // nothing to filter: a failing prefetch does not matter
                    let _ = prefetch(caller).await;
                    return Ok(vec![]);
                }

                let prefetched = prefetch(caller.clone()).await?;
                let pk = &input.meta.model(M::id()).primary_key;
                // a row is there once per parent that has it
                let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                let mut entities = Vec::with_capacity(input.rows.len());
                for (i, row) in input.rows.iter().enumerate() {
                    index.entry(row.hkey(pk)).or_default().push(i);
                    entities.push(load_row::<M>(&input.meta, row)?);
                }

                let kept = by(FilterArgs { context: caller, is_ai, entities, prefetched }).await?;
                let mut keep = Vec::with_capacity(input.rows.len());
                for entity in &kept {
                    keep.extend(index.remove(&hkey(&key_of(entity)?)).unwrap_or_default());
                }

                Ok(keep)
            })
        });

        let FilterBuilder { r, actions, .. } = self.filter;
        r.configure("by()", |b| b.abilities.app_filter(M::id(), actions, filter));
    }
}
