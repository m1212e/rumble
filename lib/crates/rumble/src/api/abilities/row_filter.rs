//! Filters rows in your own code after they are read.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::engine::loader::hkey;
use crate::engine::{AppFilter, Caller, FilterRows};
use toasty::schema::Model;
use toasty::stmt::IntoExpr;

use crate::api::rows::{key_of, load_row};
use crate::api::{BoxFuture, Error, Rumble, context};

/// A filter in your own code, from [`ModelAbilities::filter`](crate::ModelAbilities::filter).
#[must_use = "a filter does nothing until `by` or `keep` gets its function"]
pub struct FilterBuilder<'r, M> {
    pub(super) r: &'r Rumble,
    pub(super) actions: Vec<String>,
    pub(super) _model: PhantomData<fn() -> M>,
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
                let entities =
                    input.rows.iter().map(|row| load_row::<M>(&input.meta, row)).collect::<Result<_, Error>>()?;

                let kept = by(FilterArgs { context: caller, is_ai, entities, prefetched }).await?;
                positions(&input, &kept)
            })
        });

        let FilterBuilder { r, actions, .. } = self.filter;
        r.configure("by()", |b| b.abilities.app_filter(M::id(), actions, filter));
    }
}

/// Where the rows of the `kept` models are in `input`.
fn positions<M: Model + IntoExpr<M>>(input: &FilterRows, kept: &[M]) -> Result<Vec<usize>, Error> {
    let primary_key = &input.meta.model(M::id()).primary_key;
    // a row is there once per parent that has it
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    for (at, row) in input.rows.iter().enumerate() {
        by_key.entry(row.hkey(primary_key)).or_default().push(at);
    }

    let mut positions = Vec::with_capacity(input.rows.len());
    for model in kept {
        positions.extend(by_key.remove(&hkey(&key_of(model)?)).unwrap_or_default());
    }

    Ok(positions)
}
