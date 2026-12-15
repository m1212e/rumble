//! The typed Rust API: models are `#[derive(toasty::schema::Model)]` types, ability
//! conditions are Toasty expressions, the request context is your own type.
//!
//! ```ignore
//! let mut b = rumble::Builder::connect(toasty::models!(User, Post), driver).await?;
//! b.allow::<User>("read");
//! b.allow::<Post>("read").when_ctx(|ctx: &Me| Post::fields().owner_id().eq(&ctx.user_id));
//! b.object::<User>("User");
//! b.object::<Post>("Post");
//! b.query::<User>();
//! let rumble = b.build()?;
//! ```

use std::future::Future;
use std::sync::Arc;

use toasty_core::driver::Driver;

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
    ctx.downcast_ref::<C>().ok_or_else(|| {
        Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
    })
}

/// Restricts a rule made by [`Builder::allow`]. Without a restriction the
/// rule grants every row and column.
pub struct RuleBuilder<'a> {
    builder: &'a mut Builder,
    id: RuleId,
}

impl RuleBuilder<'_> {
    /// A fixed condition: a Toasty expression or a [`Grant`].
    pub fn when(self, grant: impl Into<Grant>) {
        self.builder.abilities.set(self.id, Rule::Static(grant.into()));
    }

    /// A condition computed from the request context `C`, e.g.
    /// `|me: &Me| Post::fields().owner_id().eq(&me.id)`. Return an
    /// expression, a [`Grant`], an [`Outcome`] or `None` to grant nothing.
    pub fn when_ctx<C, O>(self, f: impl Fn(&C) -> O + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        O: Into<Outcome>,
    {
        let f = Arc::new(f);
        self.builder.abilities.set(
            self.id,
            Rule::Dynamic(Arc::new(move |ctx: Ctx| {
                let outcome = context::<C>(&ctx).map(|c| f(c).into());
                Box::pin(async move { outcome })
            })),
        );
    }

    /// Like [`when_ctx`](Self::when_ctx), for conditions that need to wait,
    /// e.g. on another service. Gets the context as shared `Arc<C>`.
    pub fn when_async<C, O, Fut>(self, f: impl Fn(Arc<C>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        O: Into<Outcome>,
        Fut: Future<Output = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        self.builder.abilities.set(
            self.id,
            Rule::Dynamic(Arc::new(move |ctx: Ctx| {
                let f = f.clone();
                Box::pin(async move {
                    let c = ctx.downcast::<C>().map_err(|_| {
                        Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
                    })?;
                    Ok(f(c).await?.into())
                })
            })),
        );
    }
}

impl Builder {
    /// Connects to the models of `toasty::models!(...)` through `driver`
    /// (e.g. `toasty_driver_postgresql::PostgreSQL::new(url)?`).
    pub async fn connect(models: toasty::ModelSet, driver: impl Driver) -> Result<Self, Error> {
        let mut builder = toasty::Db::builder();
        builder.models(models);
        let db = builder.build(crate::sql_bridge::Bridge(driver)).await?;
        Self::new(db, &Default::default())
    }

    /// Lets callers do `actions` on rows of `M`; restrict it with the
    /// returned builder.
    pub fn allow<M: toasty::schema::Model>(&mut self, actions: impl Actions) -> RuleBuilder<'_> {
        let id = self.abilities.allow(M::id(), actions.names());
        RuleBuilder { builder: self, id }
    }

    /// Keeps only the rows `keep` approves after a read for `actions`:
    /// `keep(ctx, rows)` returns the indices of the rows to keep. For checks
    /// a query cannot express, e.g. asking another service.
    pub fn filter<M, C, Fut>(&mut self, actions: impl Actions, keep: impl Fn(Arc<C>, Vec<serde_json::Value>) -> Fut + Send + Sync + 'static)
    where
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

    /// Exposes `M` as the GraphQL object type `type_name`.
    pub fn object<M: toasty::schema::Model>(&mut self, type_name: &str) -> &mut ObjectConfig {
        self.schema.objects.push(ObjectConfig::new(M::id(), type_name));
        self.schema.objects.last_mut().unwrap()
    }

    /// Adds list and single queries (and live queries) for `M`.
    pub fn query<M: toasty::schema::Model>(&mut self) -> &mut QueryConfig {
        self.schema.queries.push(QueryConfig::new(M::id()));
        self.schema.queries.last_mut().unwrap()
    }

    /// Adds a count query for `M`.
    pub fn count<M: toasty::schema::Model>(&mut self) -> &mut CountConfig {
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

    /// The filter of the caller's `action` ability on `M`, to put into your
    /// own Toasty queries.
    pub async fn ability<M: toasty::schema::Model>(&self, action: impl Action) -> Result<toasty_core::stmt::Expr, Error> {
        let resolved = self.session.ability(M::id(), action.name()).await?;
        if resolved.blocked {
            return Ok(crate::filter::never());
        }
        Ok(resolved.filter.clone())
    }
}

/// Adds a custom field; finish it with [`resolve`](Self::resolve).
pub struct FieldBuilder<'a> {
    target: &'a mut Vec<crate::CustomField>,
    name: String,
    output: crate::Output,
    args: Vec<(String, String)>,
    description: Option<String>,
}

impl FieldBuilder<'_> {
    /// An argument and its GraphQL type, e.g. `.arg("id", "ID!")`.
    pub fn arg(mut self, name: &str, ty: &str) -> Self {
        self.args.push((name.into(), ty.into()));
        self
    }

    pub fn description(mut self, text: &str) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Returns a GraphQL type, e.g. `"String!"` (the default) or `"[Int!]"`.
    pub fn returns(mut self, ty: &str) -> Self {
        self.output = crate::Output::Type(ty.into());
        self
    }

    /// Returns one row of `M`, read again through the caller's abilities so
    /// selections and masks work as for generated fields. The resolver
    /// returns the row (or its primary key) as JSON.
    pub fn returns_one<M: toasty::schema::Model>(mut self, nullable: bool) -> Self {
        self.output = crate::Output::Model { model: M::id(), list: false, nullable };
        self
    }

    /// Returns rows of `M`, like [`returns_one`](Self::returns_one).
    pub fn returns_many<M: toasty::schema::Model>(mut self) -> Self {
        self.output = crate::Output::Model { model: M::id(), list: true, nullable: false };
        self
    }

    /// Resolves the field: `f` gets the context `C`, the arguments as `A`
    /// (any `Deserialize`, e.g. a struct named like the arguments) and
    /// returns anything `Serialize`.
    pub fn resolve<C, A, O, Fut>(self, f: impl Fn(Resolve<C, A>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: serde::de::DeserializeOwned + Send + 'static,
        O: serde::Serialize,
        Fut: Future<Output = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        let resolve: crate::Resolver = Arc::new(move |p: crate::ResolveParams| {
            let f = f.clone();
            Box::pin(async move {
                let ctx = p.session.ctx.clone().downcast::<C>().map_err(|_| {
                    Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
                })?;
                let args = serde_json::from_value(p.args).map_err(|e| Error::new(format!("invalid arguments: {e}")))?;
                let out = f(Resolve { ctx, args, parent: p.parent, session: p.session }).await?;
                serde_json::to_value(out).map_err(|e| Error::internal(e.to_string()))
            })
        });
        self.target.push(crate::CustomField {
            name: self.name,
            output: self.output,
            args: self.args,
            description: self.description,
            resolve,
        });
    }
}

impl Builder {
    fn field_builder<'a>(target: &'a mut Vec<crate::CustomField>, name: &str) -> FieldBuilder<'a> {
        FieldBuilder { target, name: name.into(), output: crate::Output::Type("String!".into()), args: vec![], description: None }
    }

    /// A custom query field.
    pub fn query_field(&mut self, name: &str) -> FieldBuilder<'_> {
        Self::field_builder(&mut self.schema.query_fields, name)
    }

    /// A custom mutation field.
    pub fn mutation_field(&mut self, name: &str) -> FieldBuilder<'_> {
        Self::field_builder(&mut self.schema.mutation_fields, name)
    }

    /// A custom field on the object type of `M` (add the object first).
    pub fn field<M: toasty::schema::Model>(&mut self, name: &str) -> FieldBuilder<'_> {
        let object = self
            .schema
            .objects
            .iter_mut()
            .rev()
            .find(|o| o.model == M::id())
            .unwrap_or_else(|| panic!("add the object type of `{}` before its fields", std::any::type_name::<M>()));
        Self::field_builder(&mut object.fields, name)
    }
}
