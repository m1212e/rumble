//! The typed Rust API: models are `#[derive(toasty::schema::Model)]` types, ability
//! conditions are Toasty expressions, the request context is your own type.
//!
//! ```ignore
//! let mut b = rumble::rumble().models(toasty::models!(User, Post)).driver(driver).build().await?;
//! b.allow::<User>("read");
//! b.allow::<Post>("read").when(|ctx: &Me| Post::fields().owner_id().eq(&ctx.user_id));
//! b.implement_object::<User>();
//! b.implement_object::<Post>();
//! b.implement_query::<User>();
//! let rumble = b.finish()?;
//! ```

use std::future::Future;
use std::sync::Arc;

use crate::abilities::{Ctx, Grant, Outcome, Rule, RuleId};
use crate::{Builder, CountConfig, Error, ObjectConfig, QueryConfig};

/// An action abilities grant, e.g. `"read"` or a variant of your own enum:
///
/// ```ignore
/// enum Action { Read, Update }
/// impl rumble::Action for Action {
///     fn name(&self) -> &str { match self { Action::Read => "read", Action::Update => "update" } }
/// }
/// ```
pub trait Action {
    fn name(&self) -> &str;
}

impl Action for &str {
    fn name(&self) -> &str {
        self
    }
}

impl Action for String {
    fn name(&self) -> &str {
        self
    }
}

/// One action or several.
pub trait Actions {
    fn names(self) -> Vec<String>;
}

impl<A: Action> Actions for A {
    fn names(self) -> Vec<String> {
        vec![self.name().to_string()]
    }
}

impl<A: Action, const N: usize> Actions for [A; N] {
    fn names(self) -> Vec<String> {
        self.iter().map(|a| a.name().to_string()).collect()
    }
}

impl<A: Action> Actions for Vec<A> {
    fn names(self) -> Vec<String> {
        self.iter().map(|a| a.name().to_string()).collect()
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

impl Grant {
    /// Rows matching `filter`, e.g. `Post::fields().published().eq(true)`.
    pub fn filter(filter: impl Into<toasty_core::stmt::Expr>) -> Self {
        Self { filter: Some(filter.into()), ..Default::default() }
    }

    /// Every row.
    pub fn all() -> Self {
        Self::default()
    }

    /// Only these columns.
    pub fn columns<S: Into<String>>(mut self, columns: impl IntoIterator<Item = S>) -> Self {
        self.columns = Some(columns.into_iter().map(Into::into).collect());
        self
    }

    /// At most this many rows per read.
    pub fn limit(mut self, limit: i64) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// The context of a request as the type the host gave it.
pub fn context<C: Send + Sync + 'static>(ctx: &Ctx) -> Result<&C, Error> {
    ctx.downcast_ref::<C>()
        .ok_or_else(|| Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>())))
}

/// Restricts a rule made by [`Builder::allow`]. Without a restriction the
/// rule grants every row and column.
pub struct RuleBuilder<'a> {
    builder: &'a mut Builder,
    id: RuleId,
}

impl RuleBuilder<'_> {
    /// Restricts the rule. `when` takes any of:
    ///
    /// - a fixed condition: a Toasty expression or a [`Grant`],
    ///   `.when(Post::fields().published().eq(true))`
    /// - a function of the request context `C`:
    ///   `.when(|me: &Me| Post::fields().owner_id().eq(&me.id))`
    /// - an async function of it, for conditions that need to wait:
    ///   `.when(|me: Arc<Me>| async move { Ok(lookup(&me).await?) })`
    ///
    /// Functions return an expression, a [`Grant`], an [`Outcome`] or `None`
    /// to grant nothing.
    pub fn when<M>(self, rule: impl IntoRule<M>) {
        self.builder.abilities.set(self.id, rule.into_rule());
    }
}

/// Something [`RuleBuilder::when`] takes; `M` tells the kinds apart.
pub trait IntoRule<M> {
    fn into_rule(self) -> Rule;
}

#[doc(hidden)]
pub struct Fixed;
#[doc(hidden)]
pub struct FromContext<C, O>(std::marker::PhantomData<fn(&C) -> O>);
#[doc(hidden)]
pub struct FromContextAsync<C, O, Fut>(std::marker::PhantomData<fn(Arc<C>) -> (O, Fut)>);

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
            let outcome = context::<C>(&ctx).map(|c| f(c).into());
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
            Box::pin(async move {
                let c = ctx.downcast::<C>().map_err(|_| {
                    Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
                })?;
                Ok(f(c).await?.into())
            })
        }))
    }
}

impl Builder {
    /// Lets callers do `actions` on rows of `M`; restrict it with the
    /// returned builder.
    pub fn allow<M: toasty::schema::Model>(&mut self, actions: impl Actions) -> RuleBuilder<'_> {
        let id = self.abilities.allow(M::id(), actions.names());
        RuleBuilder { builder: self, id }
    }

    /// Hides the whole model from AI callers: their reads find nothing, and
    /// MCP offers no tools or fields for it.
    pub fn hide_from_ai<M: toasty::schema::Model>(&mut self) -> &mut Self {
        self.abilities.hide_from_ai(M::id(), None);
        self
    }

    /// Hides columns of `M` from AI callers on every row, whatever their
    /// rules grant: `b.hide_columns_from_ai::<User>(["email", "iban"])`.
    pub fn hide_columns_from_ai<M: toasty::schema::Model>(
        &mut self,
        columns: impl IntoIterator<Item = impl Into<String>>,
    ) -> &mut Self {
        self.abilities.hide_from_ai(M::id(), Some(columns.into_iter().map(Into::into).collect()));
        self
    }

    /// Tells AI callers apart by their context, e.g. an agent's token on the
    /// GraphQL endpoint. Requests over MCP are always AI callers.
    pub fn is_ai<C: Send + Sync + 'static>(&mut self, is_ai: impl Fn(&C) -> bool + Send + Sync + 'static) -> &mut Self {
        self.ai_detect = Some(Arc::new(move |ctx: &Ctx| ctx.downcast_ref::<C>().is_some_and(&is_ai)));
        self
    }

    /// Keeps only the rows `keep` approves after a read for `actions`:
    /// `keep(ctx, rows)` returns the indices of the rows to keep. For checks
    /// a query cannot express, e.g. asking another service.
    pub fn filter<M, C, Fut>(
        &mut self,
        actions: impl Actions,
        keep: impl Fn(Arc<C>, Vec<serde_json::Value>) -> Fut + Send + Sync + 'static,
    ) where
        M: toasty::schema::Model,
        C: Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<usize>, Error>> + Send + 'static,
    {
        let keep = Arc::new(keep);
        self.abilities.app_filter(
            M::id(),
            actions.names(),
            Arc::new(move |ctx: Ctx, rows| {
                let keep = keep.clone();
                Box::pin(async move {
                    let c = ctx.downcast::<C>().map_err(|_| {
                        Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
                    })?;
                    keep(c, rows).await
                })
            }),
        );
    }

    /// Implements the GraphQL object type of `M`, named like the struct
    /// (`Post`); rename it with `.name("...")` on the result.
    pub fn implement_object<M: toasty::schema::Model>(&mut self) -> &mut ObjectConfig {
        let name = std::any::type_name::<M>().rsplit("::").next().unwrap_or("Object");
        self.schema.objects.push(ObjectConfig::new(M::id(), name));
        self.schema.objects.last_mut().unwrap()
    }

    /// Implements the list and single queries (and query subscriptions) of `M`:
    /// `posts(where, orderBy, limit, offset, search)` and `post(id)`.
    pub fn implement_query<M: toasty::schema::Model>(&mut self) -> &mut QueryConfig {
        self.schema.queries.push(QueryConfig::new(M::id()));
        self.schema.queries.last_mut().unwrap()
    }

    /// Implements the count query of `M`: `postsCount(where)`.
    pub fn implement_count<M: toasty::schema::Model>(&mut self) -> &mut CountConfig {
        self.schema.counts.push(CountConfig { model: M::id(), name: None, is_allowed: None, list_action: None });
        self.schema.counts.last_mut().unwrap()
    }
}

/// What a custom field's resolver gets.
pub struct Resolve<C, A> {
    /// The request context.
    pub ctx: Arc<C>,
    /// The arguments.
    pub args: A,
    /// The parent row as JSON (fields on object types).
    pub parent: Option<serde_json::Value>,
    /// Reads and writes through the caller's abilities.
    pub session: Arc<crate::Session>,
}

impl<C, A> Resolve<C, A> {
    /// The parent row as your type.
    pub fn parent<P: serde::de::DeserializeOwned>(&self) -> Result<P, Error> {
        serde_json::from_value(self.parent.clone().unwrap_or_default()).map_err(|e| Error::internal(e.to_string()))
    }

    /// The filter of the caller's `action` ability on `M`, for your own
    /// Toasty queries: `Post::filter(r.ability::<Post>("read").await?)`.
    /// Rows only: column masks and application filters are not part of it.
    pub async fn ability<M: toasty::schema::Model>(
        &self,
        action: impl Action,
    ) -> Result<toasty::stmt::Expr<bool>, Error> {
        let resolved = self.session.ability(M::id(), action.name()).await?;
        let filter = if resolved.blocked { crate::filter::never() } else { resolved.filter.clone() };
        Ok(toasty::stmt::Expr::from_untyped(filter))
    }

    /// Opens a transaction: your Toasty queries on [`crate::Transaction::db`]
    /// and the engine's on [`crate::Transaction::session`] share it.
    pub async fn begin(&self) -> Result<crate::Transaction, Error> {
        self.session.begin().await
    }
}

/// Where a custom field goes.
enum Place {
    Query,
    Mutation,
    Object(usize),
}

/// Adds a custom field; finish it with [`resolve`](Self::resolve). The
/// arguments and the GraphQL type come from the resolver's types (see
/// [`crate::fields`]); `.arg` and `.returns*` set them by hand.
pub struct FieldBuilder<'a> {
    schema: &'a mut crate::SchemaConfig,
    place: Place,
    name: String,
    output: Option<crate::Output>,
    args: Vec<(String, String)>,
    description: Option<String>,
    mcp: Option<crate::McpTool>,
}

impl FieldBuilder<'_> {
    /// Offers this mutation to AI agents as an MCP tool.
    pub fn mcp_tool(mut self) -> Self {
        self.mcp = Some(crate::McpTool::default());
        self
    }

    /// Offers this mutation as an MCP tool that runs only when the agent
    /// calls it a second time with `confirm: true`; the first call answers
    /// with a preview.
    pub fn mcp_tool_confirmed(mut self) -> Self {
        self.mcp = Some(crate::McpTool { confirm: true });
        self
    }

    /// An argument and its GraphQL type, e.g. `.arg("id", "ID!")`, for
    /// [`Raw`](crate::Raw) arguments.
    pub fn arg(mut self, name: &str, ty: &str) -> Self {
        self.args.push((name.into(), ty.into()));
        self
    }

    pub fn description(mut self, text: &str) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Returns a GraphQL type by name, e.g. `"[Int!]"`, instead of the
    /// resolver's type.
    pub fn returns(mut self, ty: &str) -> Self {
        self.output = Some(crate::Output::Type(ty.into()));
        self
    }

    /// Returns one row of `M`, read again through the caller's abilities so
    /// selections and masks work as for generated fields. The resolver
    /// returns the row's primary key (or the row) as JSON.
    pub fn returns_one<M: toasty::schema::Model>(mut self, nullable: bool) -> Self {
        self.output = Some(crate::Output::Model { model: M::id(), list: false, nullable });
        self
    }

    /// Returns rows of `M`, like [`returns_one`](Self::returns_one).
    pub fn returns_many<M: toasty::schema::Model>(mut self) -> Self {
        self.output = Some(crate::Output::Model { model: M::id(), list: true, nullable: false });
        self
    }

    /// Resolves the field: `f` gets the context `C` and the arguments `A`
    /// ([`Args`](crate::Args): a `#[derive(rumble::Args)]` struct, `()` or
    /// [`Raw`](crate::Raw)) and returns an [`OutputType`](crate::OutputType).
    pub fn resolve<C, A, O, Fut>(self, f: impl Fn(Resolve<C, A>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: crate::Args + Send + 'static,
        O: crate::OutputType,
        Fut: Future<Output = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        let resolve: crate::Resolver = Arc::new(move |p: crate::ResolveParams| {
            let f = f.clone();
            Box::pin(async move {
                let ctx = p.session.ctx().downcast::<C>().map_err(|_| {
                    Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
                })?;
                let args =
                    A::from_args(p.args).map_err(|e| Error::new(format!("invalid arguments: {}", e.message())))?;
                let out = f(Resolve { ctx, args, parent: p.parent, session: p.session }).await?;
                out.into_json()
            })
        });
        let output = match self.output {
            Some(output) => output,
            None => {
                O::register(&mut self.schema.types);
                crate::Output::Type(O::type_ref())
            }
        };
        A::register(&mut self.schema.types);
        let mut args = self.args;
        for (name, ty) in A::args() {
            if !args.iter().any(|(n, _)| *n == name) {
                args.push((name, ty));
            }
        }
        let field =
            crate::CustomField { name: self.name, output, args, description: self.description, resolve, mcp: self.mcp };
        match self.place {
            Place::Query => self.schema.query_fields.push(field),
            Place::Mutation => self.schema.mutation_fields.push(field),
            Place::Object(i) => self.schema.objects[i].fields.push(field),
        }
    }
}

/// Adds a custom subscription field; finish it with
/// [`stream`](Self::stream). Arguments and type come from the stream's
/// types, as for [`FieldBuilder`].
pub struct SubscriptionBuilder<'a>(FieldBuilder<'a>);

impl SubscriptionBuilder<'_> {
    pub fn arg(self, name: &str, ty: &str) -> Self {
        Self(self.0.arg(name, ty))
    }

    pub fn description(self, text: &str) -> Self {
        Self(self.0.description(text))
    }

    pub fn returns(self, ty: &str) -> Self {
        Self(self.0.returns(ty))
    }

    /// Each event is a row of `M` (or its key), read through the caller's
    /// abilities as they are at that event.
    pub fn returns_one<M: toasty::schema::Model>(self, nullable: bool) -> Self {
        Self(self.0.returns_one::<M>(nullable))
    }

    pub fn returns_many<M: toasty::schema::Model>(self) -> Self {
        Self(self.0.returns_many::<M>())
    }

    /// Streams the field's events: `f` gets the context `C` and the
    /// arguments `A` and returns a stream of [`OutputType`](crate::OutputType)
    /// values. Before each event after the first, the caller's context and
    /// abilities are resolved again; an error ends the subscription.
    pub fn stream<C, A, O, S>(self, f: impl Fn(Resolve<C, A>) -> S + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: crate::Args + Send + 'static,
        O: crate::OutputType,
        S: futures_util::Stream<Item = Result<O, Error>> + Send + 'static,
    {
        use futures_util::StreamExt;
        let f = Arc::new(f);
        let subscribe: crate::Subscriber = Arc::new(move |p: crate::ResolveParams| {
            let ctx = match p.session.ctx().downcast::<C>() {
                Ok(ctx) => ctx,
                Err(_) => {
                    let e = Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()));
                    return futures_util::stream::once(async move { Err(e) }).boxed();
                }
            };
            let args = match A::from_args(p.args) {
                Ok(args) => args,
                Err(e) => {
                    let e = Error::new(format!("invalid arguments: {}", e.message()));
                    return futures_util::stream::once(async move { Err(e) }).boxed();
                }
            };
            f(Resolve { ctx, args, parent: None, session: p.session })
                .map(|item| item.and_then(crate::OutputType::into_json))
                .boxed()
        });
        let FieldBuilder { schema, name, output, args: mut field_args, description, .. } = self.0;
        let output = output.unwrap_or_else(|| {
            O::register(&mut schema.types);
            crate::Output::Type(O::type_ref())
        });
        A::register(&mut schema.types);
        for (name, ty) in A::args() {
            if !field_args.iter().any(|(n, _)| *n == name) {
                field_args.push((name, ty));
            }
        }
        schema.subscription_fields.push(crate::SubscriptionDef {
            name,
            output,
            args: field_args,
            description,
            subscribe,
        });
    }
}

impl Builder {
    fn field_builder(&mut self, place: Place, name: &str) -> FieldBuilder<'_> {
        FieldBuilder {
            schema: &mut self.schema,
            place,
            name: name.into(),
            output: None,
            args: vec![],
            description: None,
            mcp: None,
        }
    }

    /// A custom query field.
    pub fn query_field(&mut self, name: &str) -> FieldBuilder<'_> {
        self.field_builder(Place::Query, name)
    }

    /// A custom mutation field.
    pub fn mutation_field(&mut self, name: &str) -> FieldBuilder<'_> {
        self.field_builder(Place::Mutation, name)
    }

    /// A custom subscription field with its own stream of events.
    pub fn subscription_field(&mut self, name: &str) -> SubscriptionBuilder<'_> {
        SubscriptionBuilder(self.field_builder(Place::Query, name))
    }

    /// A custom field on the object type of `M` (add the object first).
    pub fn field<M: toasty::schema::Model>(&mut self, name: &str) -> FieldBuilder<'_> {
        let index = self.schema.objects.iter().rposition(|o| o.model == M::id()).unwrap_or_else(|| {
            panic!("call implement_object::<{0}>() before adding fields to it", std::any::type_name::<M>())
        });
        self.field_builder(Place::Object(index), name)
    }
}
