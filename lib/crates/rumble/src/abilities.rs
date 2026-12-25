//! Who may do what: rules on models and filters in your own code.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;

use rumble_core::graphql::camel_case;
use rumble_core::loader::hkey;
use rumble_core::{AppFilter, FilterRows, Rule, RuleId};
use toasty::schema::Model;
use toasty::stmt::IntoExpr;

use crate::rows::{key_of, load_row};
use crate::{Actions, BoxFuture, Ctx, Error, Grant, Outcome, Rumble, context};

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
pub struct RuleBuilder<'r> {
    r: &'r Rumble,
    id: RuleId,
}

impl RuleBuilder<'_> {
    /// Limits the rule, usually to the rows the request context may see.
    /// Pass a condition, or a function of the context returning one.
    ///
    /// ```ignore
    /// r.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().author_id().eq(me.id));
    /// ```
    pub fn when<K>(self, rule: impl IntoRule<K>) {
        let rule = rule.into_rule();
        self.r.configure("when()", |b| b.abilities.set(self.id, rule));
    }
}

/// Something [`RuleBuilder::when`] takes: a Toasty expression, a [`Grant`],
/// or a function (sync or async) of the context returning one, an
/// [`Outcome`] or `None`. `K` tells the kinds apart; it is inferred.
pub trait IntoRule<K> {
    fn into_rule(self) -> Rule;
}

#[doc(hidden)]
pub struct Fixed;

#[doc(hidden)]
pub struct FromContext<C, O>(PhantomData<fn(&C) -> O>);

#[doc(hidden)]
pub struct FromContextAsync<C, O, Fut>(PhantomData<(C, O, Fut)>);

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
        let f = Arc::new(self);

        Rule::Dynamic(Arc::new(move |ctx: Ctx| {
            let outcome = context::borrow::<C>(&ctx).map(|c| f(c).into());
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
        let f = Arc::new(self);

        Rule::Dynamic(Arc::new(move |ctx: Ctx| {
            let f = f.clone();
            Box::pin(async move { Ok(f(context::downcast::<C>(ctx)?).await?.into()) })
        }))
    }
}

/// The abilities of the model `M`, from [`Rumble::abilities`].
pub struct ModelAbilities<'r, M> {
    r: &'r Rumble,
    _model: PhantomData<fn() -> M>,
}

impl<'r, M: Model + IntoExpr<M> + Send + 'static> ModelAbilities<'r, M> {
    /// Allows actions on this model, on every row unless you add
    /// [`when`](RuleBuilder::when).
    ///
    /// ```ignore
    /// r.abilities::<Post>().allow(["read", "update"]);
    /// ```
    pub fn allow(&self, actions: impl Actions) -> RuleBuilder<'r> {
        let id = self.r.configure("allow()", |b| b.abilities.allow(M::id(), actions.names()));
        RuleBuilder { r: self.r, id }
    }

    /// Filters rows in your own code after they are read, for checks the
    /// database can't do. A page is read until enough rows are kept, and a
    /// count reads every row, so prefer [`allow`](Self::allow) for tables with
    /// many rows. Finish it with [`by`](FilterBuilder::by).
    ///
    /// ```ignore
    /// r.abilities::<Post>().filter("read").by(|f| async move { Ok(f.entities) });
    /// ```
    pub fn filter(&self, actions: impl Actions) -> FilterBuilder<'r, M> {
        self.r.configure("filter()", |_| ());

        FilterBuilder {
            r: self.r,
            actions: actions.names(),
            prefetch: Arc::new(|_| Box::pin(async { Ok(()) })),
            _model: PhantomData,
        }
    }

    /// Hides the whole model from AI callers: their reads find nothing, and
    /// MCP offers no tools or fields for it.
    pub fn hide_from_ai(&self) {
        self.r.configure("hide_from_ai()", |b| b.abilities.hide_from_ai(M::id(), None));
    }

    /// Hides columns from AI callers on every row, whatever their rules grant.
    /// Name them like the fields of the model.
    ///
    /// ```ignore
    /// r.abilities::<User>().hide_columns_from_ai(["email"]);
    /// ```
    pub fn hide_columns_from_ai(&self, columns: impl IntoIterator<Item = impl Into<String>>) {
        let columns = columns.into_iter().map(|c| camel_case(&c.into())).collect();
        self.r.configure("hide_columns_from_ai()", |b| b.abilities.hide_from_ai(M::id(), Some(columns)));
    }
}

type Prefetch<P> = Arc<dyn Fn(Ctx) -> BoxFuture<Result<P, Error>> + Send + Sync>;

/// An application filter, from [`ModelAbilities::filter`].
pub struct FilterBuilder<'r, M, P = ()> {
    r: &'r Rumble,
    actions: Vec<String>,
    prefetch: Prefetch<P>,
    _model: PhantomData<fn() -> M>,
}

/// What [`FilterBuilder::by`] gets.
pub struct FilterArgs<C, M, P = ()> {
    /// The request context.
    pub context: Arc<C>,

    /// The rows the read returned.
    pub entities: Vec<M>,

    /// What [`prefetch`](FilterBuilder::prefetch) returned.
    pub prefetched: P,
}

impl<'r, M> FilterBuilder<'r, M, ()> {
    /// Loads what the filter needs from the context, e.g. the caller's
    /// permissions from another service.
    ///
    /// ```ignore
    /// .prefetch(|me: Arc<Me>| async move { permissions_of(me.user_id).await })
    /// ```
    pub fn prefetch<C, P, Fut>(self, f: impl Fn(Arc<C>) -> Fut + Send + Sync + 'static) -> FilterBuilder<'r, M, P>
    where
        C: Send + Sync + 'static,
        Fut: Future<Output = Result<P, Error>> + Send + 'static,
    {
        let f = Arc::new(f);

        FilterBuilder {
            r: self.r,
            actions: self.actions,
            prefetch: Arc::new(move |ctx: Ctx| {
                let f = f.clone();
                Box::pin(async move { f(context::downcast::<C>(ctx)?).await })
            }),
            _model: PhantomData,
        }
    }
}

impl<M: Model + IntoExpr<M> + Send + 'static, P: Send + 'static> FilterBuilder<'_, M, P> {
    /// Keeps the rows `by` returns.
    ///
    /// ```ignore
    /// .by(|f: FilterArgs<Me, Post>| async move {
    ///     Ok(f.entities.into_iter().filter(|p| p.published).collect())
    /// });
    /// ```
    pub fn by<C, Fut>(self, by: impl Fn(FilterArgs<C, M, P>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<M>, Error>> + Send + 'static,
    {
        let by = Arc::new(by);
        let prefetch = self.prefetch;
        let filter: AppFilter = Arc::new(move |ctx: Ctx, input: FilterRows| {
            let (by, prefetch) = (by.clone(), prefetch.clone());

            Box::pin(async move {
                let caller = context::downcast::<C>(ctx.clone())?;
                if input.rows.is_empty() {
                    // nothing to filter: a failing prefetch does not matter
                    let _ = prefetch(ctx).await;
                    return Ok(vec![]);
                }

                let prefetched = prefetch(ctx).await?;
                let pk = &input.meta.model(M::id()).primary_key;
                let mut index = HashMap::new();
                let mut entities = Vec::with_capacity(input.rows.len());
                for (i, row) in input.rows.iter().enumerate() {
                    index.insert(row.hkey(pk), i);
                    entities.push(load_row::<M>(&input.meta, row)?);
                }

                let kept = by(FilterArgs { context: caller, entities, prefetched }).await?;
                let mut keep = Vec::with_capacity(kept.len());
                for entity in &kept {
                    if let Some(i) = index.get(&hkey(&key_of(entity)?)) {
                        keep.push(*i);
                    }
                }

                Ok(keep)
            })
        });

        let actions = self.actions;
        self.r.configure("by()", |b| b.abilities.app_filter(M::id(), actions, filter));
    }
}
