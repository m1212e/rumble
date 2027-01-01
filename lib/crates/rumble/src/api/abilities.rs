//! Who may do what: rules on models and filters in your own code.

mod row_filter;

use std::marker::PhantomData;
use std::sync::Arc;

use crate::engine::{Caller, Rule, RuleId};
use toasty::schema::Model;
use toasty::stmt::IntoExpr;

use crate::api::{Actions, Columns, Error, Grant, Outcome, Rumble, columns, context};

pub use row_filter::{FilterArgs, FilterBuilder, PrefetchedFilter};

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

    /// What [`columns`](Self::columns) limited it to.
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
                        Outcome::Grants(all) => {
                            Outcome::Grants(all.into_iter().map(|grant| only(&columns, grant)).collect())
                        }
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
    #[track_caller]
    pub fn allow(&self, actions: impl Actions) -> RuleBuilder<'r, M> {
        let place = std::panic::Location::caller().to_string();
        let id = self.r.configure("allow()", |b| {
            let id = b.abilities.allow(M::id(), actions.names());
            b.abilities.place(id, &place);
            id
        });
        RuleBuilder { r: self.r, id, columns: None, _model: PhantomData }
    }

    /// Filters rows in your own code after they are read, for checks the
    /// database can't do. Pages get shorter by the rows it drops, and counts
    /// include them, so prefer [`allow`](Self::allow) where the database can
    /// decide. Finish it with [`keep`](FilterBuilder::keep) or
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
