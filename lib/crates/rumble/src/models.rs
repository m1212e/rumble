//! What a model adds to the schema: its object type, its list and single
//! queries, its count.

use std::marker::PhantomData;
use std::sync::Arc;

use rumble_core::graphql::Guard;
use rumble_core::{Caller, CountConfig, ObjectConfig, QueryConfig, SearchColumns};
use toasty::schema::Model;

use crate::fields::{FieldBuilder, ObjectField, Place};
use crate::{Action, Columns, Rumble, columns, context};

impl Rumble {
    /// Exposes a model as a GraphQL object type with its columns and
    /// relations, each read through the caller's abilities. Add your own
    /// fields with [`field`](ObjectBuilder::field); calling it again for the
    /// same model continues the same object type.
    ///
    /// ```ignore
    /// r.implement_object::<Post>();
    /// ```
    pub fn implement_object<M: Model>(&self) -> ObjectBuilder<'_, M> {
        let name = std::any::type_name::<M>().rsplit("::").next().unwrap_or("Object");
        let index = self.configure("implement_object()", |b| {
            if let Some(index) = b.schema.objects.iter().position(|o| o.model == M::id()) {
                return index;
            }

            b.schema.objects.push(ObjectConfig::new(M::id(), name));
            b.schema.objects.len() - 1
        });

        ObjectBuilder { r: self, index, _model: PhantomData }
    }

    /// Adds the list and single queries of a model (`posts`, `post`), with
    /// `where`, `orderBy`, `limit` and `offset`, and their subscription twins.
    ///
    /// ```ignore
    /// r.implement_query::<Post>();
    /// ```
    pub fn implement_query<M: Model>(&self) -> QueryBuilder<'_> {
        let index = self.configure("implement_query()", |b| {
            b.schema.queries.push(QueryConfig::new(M::id()));
            b.schema.queries.len() - 1
        });

        QueryBuilder { r: self, index }
    }

    /// Adds the count query of a model: `postsCount(where)`.
    pub fn implement_count<M: Model>(&self) -> CountBuilder<'_> {
        let index = self.configure("implement_count()", |b| {
            b.schema.counts.push(CountConfig::new(M::id()));

            b.schema.counts.len() - 1
        });

        CountBuilder { r: self, index }
    }
}

/// The GraphQL object type of `M`, from [`Rumble::implement_object`].
pub struct ObjectBuilder<'r, M> {
    r: &'r Rumble,
    index: usize,
    _model: PhantomData<fn() -> M>,
}

impl<'r, M: Model + Send + 'static> ObjectBuilder<'r, M> {
    /// Renames the GraphQL type (default: the struct's name).
    pub fn name(self, name: &str) -> Self {
        self.r.configure("name()", |b| {
            b.schema.objects[self.index].type_name = name.into();
        });

        self
    }

    /// Searches only these columns (default: every text column).
    ///
    /// ```ignore
    /// r.implement_object::<Post>().search(|p| (p.title(), p.body()));
    /// ```
    pub fn search<K: Columns<M>>(self, pick: impl FnOnce(M::Path<M>) -> K) -> Self {
        let columns = columns::names::<M, K>(pick);
        self.r.configure("search()", |b| b.schema.objects[self.index].search = SearchColumns::Only(columns));
        self
    }

    /// Leaves out the `search` argument for this type.
    pub fn no_search(self) -> Self {
        self.r.configure("no_search()", |b| {
            b.schema.objects[self.index].search = SearchColumns::Off;
        });

        self
    }

    /// Adds a field next to the model's columns and relations; its resolver
    /// gets the row as `parent`.
    ///
    /// ```ignore
    /// r.implement_object::<User>().field("greeting").resolve(|r: Resolve<Me, (), User>| async move {
    ///     Ok(format!("Hello {}", r.parent.name))
    /// });
    /// ```
    pub fn field(&self, name: &str) -> FieldBuilder<'r, ObjectField<M>> {
        FieldBuilder::new(self.r, Place::Object(self.index), name)
    }
}

/// The list and single queries of a model, from [`Rumble::implement_query`].
pub struct QueryBuilder<'r> {
    r: &'r Rumble,
    index: usize,
}

impl QueryBuilder<'_> {
    /// Renames the list query (default: the plural, `posts`).
    pub fn list_name(self, name: &str) -> Self {
        self.r.configure("list_name()", |b| {
            b.schema.queries[self.index].list_name = Some(name.into());
        });

        self
    }

    /// Renames the single query (default: the singular, `post`).
    pub fn single_name(self, name: &str) -> Self {
        self.r.configure("single_name()", |b| {
            b.schema.queries[self.index].single_name = Some(name.into());
        });

        self
    }

    /// The action the list query checks (default `read`).
    pub fn list_action(self, action: impl Action) -> Self {
        self.r.configure("list_action()", |b| {
            b.schema.queries[self.index].list_action = Some(action.name().into());
        });

        self
    }

    /// The action the single query checks (default `read`).
    pub fn read_action(self, action: impl Action) -> Self {
        self.r.configure("read_action()", |b| {
            b.schema.queries[self.index].read_action = Some(action.name().into());
        });

        self
    }
}

/// The count query of a model, from [`Rumble::implement_count`].
pub struct CountBuilder<'r> {
    r: &'r Rumble,
    index: usize,
}

impl CountBuilder<'_> {
    /// Renames the query (default: `postsCount`).
    pub fn name(self, name: &str) -> Self {
        self.r.configure("name()", |b| {
            b.schema.counts[self.index].name = Some(name.into());
        });

        self
    }

    /// The action whose rules decide what is counted (default `read`).
    pub fn list_action(self, action: impl Action) -> Self {
        self.r.configure("list_action()", |b| {
            b.schema.counts[self.index].list_action = Some(action.name().into());
        });

        self
    }

    /// Lets only callers `allowed` approves count at all. It gets the context
    /// and, if it takes a second argument, whether an AI agent is calling.
    ///
    /// ```ignore
    /// r.implement_count::<Post>().is_allowed(|me: &Me| me.admin);
    /// r.implement_count::<Post>().is_allowed(|me: &Me, is_ai: bool| me.admin && !is_ai);
    /// ```
    pub fn is_allowed<K>(self, allowed: impl IntoGuard<K>) -> Self {
        let allowed = allowed.into_guard();
        self.r.configure("is_allowed()", |b| {
            b.schema.counts[self.index].is_allowed = Some(allowed);
        });

        self
    }
}

/// Something [`CountBuilder::is_allowed`] takes. `K` tells the kinds apart; it
/// is inferred.
pub trait IntoGuard<K> {
    #[doc(hidden)]
    fn into_guard(self) -> Guard;
}

impl<F, C> IntoGuard<fn(&C)> for F
where
    F: Fn(&C) -> bool + Send + Sync + 'static,
    C: Send + Sync + 'static,
{
    fn into_guard(self) -> Guard {
        (move |context: &C, _: bool| self(context)).into_guard()
    }
}

impl<F, C> IntoGuard<fn(&C, bool)> for F
where
    F: Fn(&C, bool) -> bool + Send + Sync + 'static,
    C: Send + Sync + 'static,
{
    fn into_guard(self) -> Guard {
        Arc::new(move |Caller { ctx, is_ai }| {
            // a context of another type counts nothing
            let allowed = context::borrow::<C>(&ctx).is_ok_and(|context| self(context, is_ai));
            Box::pin(async move { Ok(allowed) })
        })
    }
}
