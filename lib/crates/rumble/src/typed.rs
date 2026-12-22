//! The typed Rust API: models are `#[derive(toasty::Model)]` types, ability
//! conditions are Toasty expressions, the request context is your own type.
//!
//! ```ignore
//! let r = rumble::rumble().models(toasty::models!(User, Post)).driver(driver).build().await?;
//! r.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(me.id));
//! r.implement_object::<Post>();
//! r.implement_query::<Post>();
//! ```

use std::collections::HashMap;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::sync::Arc;

use toasty::schema::Model;
use toasty::stmt::{IntoExpr, IntoInsert, IntoStatement, List};
use toasty_core::stmt::{Direction, Expr as CoreExpr, ExprSet, Limit, Source, Statement, Value};

use crate::abilities::{Ctx, FilterRows, Grant, Outcome, Rule, RuleId};
use crate::graphql::McpTool;
use crate::loader::{ListArgs, Row};
use crate::meta::Meta;
use crate::{BoxFuture, Error, Json, OutputType, ResolveParams, Rumble, Session};

/// An action abilities grant, e.g. `"read"` or a variant of your own enum.
///
/// ```ignore
/// impl rumble::Action for MyAction {
///     fn name(&self) -> &str { "publish" }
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

/// One action or several, e.g. `"read"` or `["read", "update"]`.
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
    /// Grants the rows matching `filter`.
    ///
    /// ```ignore
    /// Grant::filter(Post::fields().published().eq(true))
    /// ```
    pub fn filter(filter: impl Into<toasty_core::stmt::Expr>) -> Self {
        Self { filter: Some(filter.into()), ..Default::default() }
    }

    /// Grants every row.
    pub fn all() -> Self {
        Self::default()
    }

    /// Grants only these columns.
    ///
    /// ```ignore
    /// Grant::all().columns(["id", "name"])
    /// ```
    pub fn columns<S: Into<String>>(mut self, columns: impl IntoIterator<Item = S>) -> Self {
        self.columns = Some(columns.into_iter().map(Into::into).collect());
        self
    }

    /// Returns at most this many rows per read.
    pub fn limit(mut self, limit: i64) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// The context of a request as the type the host gave it.
pub(crate) fn context<C: Send + Sync + 'static>(ctx: &Ctx) -> Result<&C, Error> {
    ctx.downcast_ref::<C>().ok_or_else(|| wrong_context::<C>())
}

fn downcast<C: Send + Sync + 'static>(ctx: Ctx) -> Result<Arc<C>, Error> {
    ctx.downcast::<C>().map_err(|_| wrong_context::<C>())
}

fn wrong_context<C>() -> Error {
    Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
}

// ---------------------------------------------------------------- rows

/// A row as the typed model `M`. Columns the caller may not see are `None`;
/// a hidden column of a field that can't be `None` fails the row.
pub(crate) fn load_row<M: Model>(meta: &Meta, row: &Row) -> Result<M, Error> {
    let m = meta.model(row.model);
    let mut values = row.values.clone();
    if row.hidden.is_some() {
        for c in &m.columns {
            if !row.is_hidden(c.index) {
                continue;
            }
            if !c.nullable {
                return Err(Error::forbidden(format!(
                    "Not allowed to read `{}` of this `{}` (make the field an `Option` to read the row without it)",
                    c.name, m.name
                )));
            }
            values[c.index] = Value::Null;
        }
    }
    let record = Value::Record(toasty_core::stmt::ValueRecord::from_vec(values));
    <M as toasty::schema::Load>::load(record)
        .map_err(|e| Error::internal(format!("reading a `{}` row: {e}", std::any::type_name::<M>())))
}

/// The primary key values of a model instance.
fn key_of<M: IntoExpr<M>>(model: &M) -> Result<Vec<Value>, Error> {
    let expr: CoreExpr = model.by_ref().into();
    match expr {
        CoreExpr::Value(Value::Record(r)) => Ok(r.fields.into_iter().collect()),
        CoreExpr::Value(v) => Ok(vec![v]),
        CoreExpr::Record(r) => r
            .fields
            .into_iter()
            .map(|f| match f {
                CoreExpr::Value(v) => Ok(v),
                other => Err(Error::internal(format!("can't read a primary key from {other:?}"))),
            })
            .collect(),
        other => Err(Error::internal(format!("can't read a primary key from {other:?}"))),
    }
}

/// The primary key as JSON, the way custom fields hand rows to the engine.
fn key_json<M: Model + IntoExpr<M>>(model: &M) -> Result<Json, Error> {
    let key = key_of(model)?;
    if let [single] = key.as_slice() {
        return Ok(crate::value::to_json(single));
    }
    let schema = M::schema();
    let root = schema.as_root_unwrap();
    let mut out = crate::JsonMap::new();
    for (field, value) in root.primary_key_fields().zip(&key) {
        out.insert(field.name.app.clone().unwrap_or_default(), crate::value::to_json(value));
    }
    Ok(Json::Object(out))
}

// ---------------------------------------------------------------- outputs

/// What a resolver may return: an [`OutputType`], or rows of a model (`Post`,
/// `Option<Post>`, `Vec<Post>`), which the engine reads again through the
/// caller's abilities. `K` tells the kinds apart; it is inferred.
pub trait IntoOutput<K> {
    #[doc(hidden)]
    fn output(types: &mut crate::types::Types) -> crate::Output;
    #[doc(hidden)]
    fn into_json(self) -> Result<Json, Error>;
}

#[doc(hidden)]
pub struct AsType;
#[doc(hidden)]
pub struct AsRow;
#[doc(hidden)]
pub struct AsOptionalRow;
#[doc(hidden)]
pub struct AsRows;

impl<T: OutputType> IntoOutput<AsType> for T {
    fn output(types: &mut crate::types::Types) -> crate::Output {
        T::register(types);
        crate::Output::Type(T::type_ref())
    }
    fn into_json(self) -> Result<Json, Error> {
        OutputType::into_json(self)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsRow> for M {
    fn output(_: &mut crate::types::Types) -> crate::Output {
        crate::Output::Model { model: M::id(), list: false, nullable: false }
    }
    fn into_json(self) -> Result<Json, Error> {
        key_json(&self)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsOptionalRow> for Option<M> {
    fn output(_: &mut crate::types::Types) -> crate::Output {
        crate::Output::Model { model: M::id(), list: false, nullable: true }
    }
    fn into_json(self) -> Result<Json, Error> {
        self.as_ref().map_or(Ok(Json::Null), key_json)
    }
}

impl<M: Model + IntoExpr<M>> IntoOutput<AsRows> for Vec<M> {
    fn output(_: &mut crate::types::Types) -> crate::Output {
        crate::Output::Model { model: M::id(), list: true, nullable: false }
    }
    fn into_json(self) -> Result<Json, Error> {
        self.iter().map(key_json).collect::<Result<_, _>>().map(Json::Array)
    }
}

// ---------------------------------------------------------------- abilities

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
pub struct FromContextAsync<C, O, Fut>(PhantomData<fn(Arc<C>) -> (O, Fut)>);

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
            Box::pin(async move { Ok(f(downcast::<C>(ctx)?).await?.into()) })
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
    /// database can't do. Finish it with [`by`](FilterBuilder::by).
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
    ///
    /// ```ignore
    /// r.abilities::<User>().hide_columns_from_ai(["email"]);
    /// ```
    pub fn hide_columns_from_ai(&self, columns: impl IntoIterator<Item = impl Into<String>>) {
        let columns = columns.into_iter().map(Into::into).collect();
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
                Box::pin(async move { f(downcast::<C>(ctx)?).await })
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
        let filter: crate::AppFilter = Arc::new(move |ctx: Ctx, input: FilterRows| {
            let (by, prefetch) = (by.clone(), prefetch.clone());
            Box::pin(async move {
                let context = downcast::<C>(ctx.clone())?;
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
                let kept = by(FilterArgs { context, entities, prefetched }).await?;
                let mut keep = Vec::with_capacity(kept.len());
                for entity in &kept {
                    if let Some(i) = index.get(&crate::loader::hkey(&key_of(entity)?)) {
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

// ---------------------------------------------------------------- objects and queries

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
            b.schema.objects[self.index].name(name);
        });
        self
    }

    /// Searches only these columns (default: every text column).
    pub fn search<S: Into<String>>(self, columns: impl IntoIterator<Item = S>) -> Self {
        self.r.configure("search()", |b| {
            b.schema.objects[self.index].search(columns);
        });
        self
    }

    /// Leaves out the `search` argument for this type.
    pub fn no_search(self) -> Self {
        self.r.configure("no_search()", |b| {
            b.schema.objects[self.index].no_search();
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
            b.schema.queries[self.index].list_name(name);
        });
        self
    }

    /// Renames the single query (default: the singular, `post`).
    pub fn single_name(self, name: &str) -> Self {
        self.r.configure("single_name()", |b| {
            b.schema.queries[self.index].single_name(name);
        });
        self
    }

    /// The action the list query checks (default `read`).
    pub fn list_action(self, action: impl Action) -> Self {
        self.r.configure("list_action()", |b| {
            b.schema.queries[self.index].list_action(action);
        });
        self
    }

    /// The action the single query checks (default `read`).
    pub fn read_action(self, action: impl Action) -> Self {
        self.r.configure("read_action()", |b| {
            b.schema.queries[self.index].read_action(action);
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
            b.schema.counts[self.index].name(name);
        });
        self
    }

    /// The action whose rules decide what is counted (default `read`).
    pub fn list_action(self, action: impl Action) -> Self {
        self.r.configure("list_action()", |b| {
            b.schema.counts[self.index].list_action(action);
        });
        self
    }

    /// Lets only callers `allowed` approves count at all.
    ///
    /// ```ignore
    /// r.implement_count::<Post>().is_allowed(|me: &Me| me.admin);
    /// ```
    pub fn is_allowed<C: Send + Sync + 'static>(self, allowed: impl Fn(&C) -> bool + Send + Sync + 'static) -> Self {
        self.r.configure("is_allowed()", |b| {
            b.schema.counts[self.index].is_allowed(allowed);
        });
        self
    }
}

// ---------------------------------------------------------------- fields

/// Offers a mutation to AI agents as an MCP tool (see
/// [`FieldBuilder::mcp`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mcp {
    /// The agent calls it like any tool.
    Allow,
    /// The first call answers with a preview; the agent has to call again
    /// with `confirm: true`. For changes that reach people or can't be undone.
    Confirm,
}

/// Where a field lives, and what its resolver gets as `parent`.
pub trait FieldKind: 'static {
    /// The `parent` of the resolver: the row on object fields, `()` elsewhere.
    type Parent: Send + 'static;
    #[doc(hidden)]
    fn parent(session: &Session, row: Option<&Row>) -> Result<Self::Parent, Error>;
}

/// A field of the query type.
pub struct QueryField;
/// A field of the mutation type.
pub struct MutationField;
/// A field of the object type of `M`.
pub struct ObjectField<M>(PhantomData<fn() -> M>);

impl FieldKind for QueryField {
    type Parent = ();
    fn parent(_: &Session, _: Option<&Row>) -> Result<(), Error> {
        Ok(())
    }
}

impl FieldKind for MutationField {
    type Parent = ();
    fn parent(_: &Session, _: Option<&Row>) -> Result<(), Error> {
        Ok(())
    }
}

impl<M: Model + Send + 'static> FieldKind for ObjectField<M> {
    type Parent = M;
    fn parent(session: &Session, row: Option<&Row>) -> Result<M, Error> {
        let row = row.ok_or_else(|| Error::internal("an object field resolved without its row"))?;
        load_row::<M>(session.meta(), row)
    }
}

enum Place {
    Query,
    Mutation,
    Object(usize),
}

impl Place {
    fn what(&self) -> &'static str {
        match self {
            Place::Query => "query_field()",
            Place::Mutation => "mutation_field()",
            Place::Object(_) => "field()",
        }
    }
}

/// A custom field; finish it with [`resolve`](Self::resolve). Its arguments
/// and GraphQL type come from the resolver's types.
pub struct FieldBuilder<'r, K> {
    r: &'r Rumble,
    place: Place,
    name: String,
    output: Option<crate::Output>,
    args: Vec<(String, String)>,
    description: Option<String>,
    mcp: Option<McpTool>,
    _kind: PhantomData<fn() -> K>,
}

impl FieldBuilder<'_, MutationField> {
    /// Offers this mutation to AI agents as an MCP tool.
    ///
    /// ```ignore
    /// r.mutation_field("deleteOwnPosts").mcp(rumble::Mcp::Confirm).resolve(...);
    /// ```
    pub fn mcp(mut self, mcp: Mcp) -> Self {
        self.mcp = Some(McpTool { confirm: mcp == Mcp::Confirm });
        self
    }
}

impl<'r, K: FieldKind> FieldBuilder<'r, K> {
    fn new(r: &'r Rumble, place: Place, name: &str) -> Self {
        r.configure(place.what(), |_| ());
        Self {
            r,
            place,
            name: name.into(),
            output: None,
            args: vec![],
            description: None,
            mcp: None,
            _kind: PhantomData,
        }
    }

    /// Adds an argument by its GraphQL type, for [`Raw`](crate::Raw)
    /// arguments.
    ///
    /// ```ignore
    /// r.query_field("post").arg("id", "ID!").resolve(|r: Resolve<Me, Raw>| ...);
    /// ```
    pub fn arg(mut self, name: &str, ty: &str) -> Self {
        self.args.push((name.into(), ty.into()));
        self
    }

    /// Describes the field in the schema.
    pub fn description(mut self, text: &str) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Sets the GraphQL type by name instead of the resolver's type, for
    /// [`Raw`](crate::Raw) results.
    ///
    /// ```ignore
    /// r.query_field("ids").returns("[Int!]!").resolve(|_: Resolve<Me>| async { Ok(Raw(json!([1]))) });
    /// ```
    pub fn returns(mut self, ty: &str) -> Self {
        self.output = Some(crate::Output::Type(ty.into()));
        self
    }

    /// Resolves the field. The resolver gets a [`Resolve`] and returns the
    /// field's value; returning `Post`, `Option<Post>` or `Vec<Post>` makes
    /// a field of those rows, read through the caller's abilities.
    ///
    /// ```ignore
    /// r.query_field("postsOfAuthor").resolve(|r: Resolve<Me, AuthorArgs>| async move {
    ///     r.db.find_many(Post::filter_by_author_id(r.args.author_id)).await
    /// });
    /// ```
    pub fn resolve<C, A, O, OK, Fut>(self, f: impl Fn(Resolve<C, A, K::Parent>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: crate::Args + Send + 'static,
        O: IntoOutput<OK>,
        Fut: Future<Output = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        let resolve: crate::Resolver = Arc::new(move |p: ResolveParams| {
            let f = f.clone();
            Box::pin(async move {
                let context = downcast::<C>(p.session.ctx())?;
                let args = parse_args::<A>(p.args)?;
                let parent = K::parent(&p.session, p.row.as_deref())?;
                f(Resolve::new(context, args, parent, p.session)).await?.into_json()
            })
        });
        let Self { r, place, name, output, mut args, description, mcp, .. } = self;
        r.configure(place.what(), move |b| {
            let output = output.unwrap_or_else(|| O::output(&mut b.schema.types));
            A::register(&mut b.schema.types);
            for (name, ty) in A::args() {
                if !args.iter().any(|(n, _)| *n == name) {
                    args.push((name, ty));
                }
            }
            let field = crate::CustomField {
                name,
                output,
                args,
                arg_descriptions: A::arg_descriptions(),
                description,
                resolve,
                mcp,
            };
            match place {
                Place::Query => b.schema.query_fields.push(field),
                Place::Mutation => b.schema.mutation_fields.push(field),
                Place::Object(i) => b.schema.objects[i].fields.push(field),
            }
        });
    }
}

fn parse_args<A: crate::Args>(args: Json) -> Result<A, Error> {
    A::from_args(args).map_err(|e| Error::new(format!("invalid arguments: {}", e.message())))
}

/// A custom subscription field; finish it with [`stream`](Self::stream).
/// Arguments and type come from the stream's types.
pub struct SubscriptionBuilder<'r>(FieldBuilder<'r, QueryField>);

impl SubscriptionBuilder<'_> {
    /// Adds an argument by its GraphQL type, for [`Raw`](crate::Raw)
    /// arguments.
    pub fn arg(self, name: &str, ty: &str) -> Self {
        Self(self.0.arg(name, ty))
    }

    /// Describes the field in the schema.
    pub fn description(self, text: &str) -> Self {
        Self(self.0.description(text))
    }

    /// Sets the GraphQL type by name, for [`Raw`](crate::Raw) events.
    pub fn returns(self, ty: &str) -> Self {
        Self(self.0.returns(ty))
    }

    /// Streams the field's events. Rows of a model are read through the
    /// caller's abilities as they are at each event; an error ends the
    /// subscription.
    ///
    /// ```ignore
    /// r.subscription_field("ticks").stream(|_: Resolve<Me>| {
    ///     futures_util::stream::iter([Ok(1), Ok(2)])
    /// });
    /// ```
    pub fn stream<C, A, O, OK, S>(self, f: impl Fn(Resolve<C, A>) -> S + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: crate::Args + Send + 'static,
        O: IntoOutput<OK>,
        S: futures_util::Stream<Item = Result<O, Error>> + Send + 'static,
    {
        use futures_util::StreamExt;
        let f = Arc::new(f);
        let subscribe: crate::Subscriber = Arc::new(move |p: ResolveParams| {
            let started = downcast::<C>(p.session.ctx()).and_then(|c| Ok((c, parse_args::<A>(p.args)?)));
            match started {
                Ok((context, args)) => {
                    f(Resolve::new(context, args, (), p.session)).map(|item| item.and_then(O::into_json)).boxed()
                }
                Err(e) => futures_util::stream::once(async move { Err(e) }).boxed(),
            }
        });
        let FieldBuilder { r, name, output, args: mut field_args, description, .. } = self.0;
        r.configure("subscription_field()", move |b| {
            let output = output.unwrap_or_else(|| O::output(&mut b.schema.types));
            A::register(&mut b.schema.types);
            for (name, ty) in A::args() {
                if !field_args.iter().any(|(n, _)| *n == name) {
                    field_args.push((name, ty));
                }
            }
            b.schema.subscription_fields.push(crate::SubscriptionDef {
                name,
                output,
                args: field_args,
                arg_descriptions: A::arg_descriptions(),
                description,
                subscribe,
            });
        });
    }
}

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
            b.schema.objects.push(crate::ObjectConfig::new(M::id(), name));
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
            b.schema.queries.push(crate::QueryConfig::new(M::id()));
            b.schema.queries.len() - 1
        });
        QueryBuilder { r: self, index }
    }

    /// Adds the count query of a model: `postsCount(where)`.
    pub fn implement_count<M: Model>(&self) -> CountBuilder<'_> {
        let index = self.configure("implement_count()", |b| {
            b.schema.counts.push(crate::CountConfig {
                model: M::id(),
                name: None,
                is_allowed: None,
                list_action: None,
            });
            b.schema.counts.len() - 1
        });
        CountBuilder { r: self, index }
    }

    /// Adds a query field.
    ///
    /// ```ignore
    /// r.query_field("hello").resolve(|_: Resolve<Me>| async { Ok("hi".to_string()) });
    /// ```
    pub fn query_field(&self, name: &str) -> FieldBuilder<'_, QueryField> {
        FieldBuilder::new(self, Place::Query, name)
    }

    /// Adds a mutation field.
    ///
    /// ```ignore
    /// r.mutation_field("archive").resolve(|r: Resolve<Me, ArchiveArgs>| async move { ... });
    /// ```
    pub fn mutation_field(&self, name: &str) -> FieldBuilder<'_, MutationField> {
        FieldBuilder::new(self, Place::Mutation, name)
    }

    /// Adds a subscription field with its own stream of events.
    pub fn subscription_field(&self, name: &str) -> SubscriptionBuilder<'_> {
        self.configure("subscription_field()", |_| ());
        SubscriptionBuilder(FieldBuilder::new(self, Place::Query, name))
    }
}

// ---------------------------------------------------------------- resolvers

/// What a resolver gets.
///
/// ```ignore
/// r.query_field("mine").resolve(|r: Resolve<Me>| async move {
///     r.db.find_many(Post::filter_by_author_id(r.context.user_id)).await
/// });
/// ```
pub struct Resolve<C, A = (), P = ()> {
    /// The request context.
    pub context: Arc<C>,
    /// The arguments.
    pub args: A,
    /// The row of the object the field is on (`()` on queries and mutations).
    pub parent: P,
    /// Typed reads and writes through the caller's abilities.
    pub db: Db,
    /// The caller's ability filters, for your own Toasty queries.
    pub abilities: Abilities,
    /// The engine's request, the low-level way to read and write.
    pub session: Arc<Session>,
}

impl<C: Send + Sync + 'static, A, P> Resolve<C, A, P> {
    fn new(context: Arc<C>, args: A, parent: P, session: Arc<Session>) -> Self {
        Self {
            context,
            args,
            parent,
            db: Db { session: session.clone() },
            abilities: Abilities { session: session.clone() },
            session,
        }
    }

    /// Runs `f` in a transaction: rumble's reads and writes through `tx.db`
    /// and your own Toasty queries on `tx.toasty` share it. An `Err` rolls
    /// back, `Ok` commits.
    ///
    /// ```ignore
    /// r.transaction(|tx| async move {
    ///     tx.db.delete(Post::filter_by_author_id(tx.context.user_id)).await
    /// })
    /// .await
    /// ```
    pub async fn transaction<T, F, Fut>(&self, f: F) -> Result<T, Error>
    where
        F: FnOnce(Tx<C>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        let tx = self.session.begin().await?;
        let session = tx.session().clone();
        let tools = Tx {
            context: self.context.clone(),
            db: Db { session: session.clone() },
            abilities: Abilities { session },
            toasty: tx.db(),
        };
        match f(tools).await {
            Ok(value) => {
                tx.commit().await?;
                Ok(value)
            }
            Err(e) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(error = %rollback, "rolling back a transaction failed");
                }
                Err(e)
            }
        }
    }
}

/// What [`Resolve::transaction`] hands its function.
pub struct Tx<C> {
    /// The request context.
    pub context: Arc<C>,
    /// Typed reads and writes through the caller's abilities, in the transaction.
    pub db: Db,
    /// The caller's ability filters, for your own Toasty queries.
    pub abilities: Abilities,
    /// A Toasty handle in the transaction, for your own queries.
    pub toasty: toasty::Db,
}

/// The caller's ability filters, for your own Toasty queries.
#[derive(Clone)]
pub struct Abilities {
    session: Arc<Session>,
}

impl Abilities {
    /// The rows the caller may `action`, as a filter. Column masks and
    /// application filters are not part of it.
    ///
    /// ```ignore
    /// let mine = Post::filter(r.abilities.filter::<Post>("read").await?).exec(&mut db).await?;
    /// ```
    pub async fn filter<M: Model>(&self, action: impl Action) -> Result<toasty::stmt::Expr<bool>, Error> {
        let action = action.name().to_string();
        let resolved = self.session.ability(M::id(), &action).await?;
        let filter = if resolved.blocked { crate::filter::never() } else { resolved.filter.clone() };
        Ok(toasty::stmt::Expr::from_untyped(filter))
    }
}

// ---------------------------------------------------------------- db

/// Typed reads and writes through the caller's abilities. Each call takes
/// a Toasty query (`Post::all()`, `Post::filter(...)`,
/// `Post::filter_by_author_id(id)`, with `order_by`, `limit` and `offset`).
#[derive(Clone)]
pub struct Db {
    session: Arc<Session>,
}

type Run<T> = Box<dyn FnOnce(Arc<Session>, String) -> BoxFuture<Result<T, Error>> + Send>;

/// A pending [`Db`] call: `.await` it, or change its action first.
///
/// ```ignore
/// let drafts = r.db.find_many(Post::all()).action("edit").await?;
/// ```
pub struct DbRequest<T> {
    session: Arc<Session>,
    action: String,
    run: Run<T>,
}

impl<T> DbRequest<T> {
    /// Checks this action instead of the default (`read`, `create`,
    /// `update` or `delete`).
    pub fn action(mut self, action: impl Action) -> Self {
        self.action = action.name().to_string();
        self
    }
}

impl<T: Send + 'static> DbRequest<T> {
    /// The same call with its answer passed through `f`.
    fn then<U>(self, f: impl FnOnce(T) -> Result<U, Error> + Send + 'static) -> DbRequest<U> {
        let DbRequest { session, action, run } = self;
        DbRequest { session, action, run: Box::new(move |s, action| Box::pin(async move { f(run(s, action).await?) })) }
    }
}

/// The `NOT_FOUND` error of the `…_or_throw` calls.
fn not_found<M: Model>(what: &str) -> Error {
    let name = std::any::type_name::<M>().rsplit("::").next().unwrap_or("row");
    Error::not_found(format!("No matching `{name}` row to {what}."))
}

/// `rows`, or `NOT_FOUND` when there are none.
fn non_empty<M: Model>(rows: Vec<M>, what: &str) -> Result<Vec<M>, Error> {
    if rows.is_empty() { Err(not_found::<M>(what)) } else { Ok(rows) }
}

impl<T: 'static> IntoFuture for DbRequest<T> {
    type Output = Result<T, Error>;
    type IntoFuture = BoxFuture<Result<T, Error>>;

    fn into_future(self) -> Self::IntoFuture {
        (self.run)(self.session, self.action)
    }
}

/// The filter, order and page of a Toasty query on `model`.
fn list_args(model: toasty_core::schema::app::ModelId, statement: Statement) -> Result<ListArgs, Error> {
    let unsupported = |what: &str| Error::new(format!("rumble's db can't run {what}"));
    let Statement::Query(query) = statement else { return Err(unsupported("this statement")) };
    let ExprSet::Select(select) = query.body else { return Err(unsupported("this query")) };
    match &select.source {
        Source::Model(m) if m.id == model && m.via.is_none() => {}
        _ => return Err(unsupported("queries through a relation; filter by the foreign key instead")),
    }
    let order = query
        .order_by
        .map(|o| o.exprs.into_iter().map(|e| (e.expr, e.order.unwrap_or(Direction::Asc))).collect())
        .unwrap_or_default();
    let int = |e: CoreExpr| match e {
        CoreExpr::Value(Value::I64(n)) => Ok(n),
        CoreExpr::Value(Value::U64(n)) => Ok(n as i64),
        CoreExpr::Value(Value::I32(n)) => Ok(n as i64),
        CoreExpr::Value(Value::U32(n)) => Ok(n as i64),
        other => Err(Error::new(format!("rumble's db can't page by {other:?}"))),
    };
    let (limit, offset) = match query.limit {
        None => (None, None),
        Some(Limit::Offset(page)) => (Some(int(page.limit)?), page.offset.map(int).transpose()?),
        Some(Limit::Cursor(_)) => return Err(unsupported("cursor pagination")),
    };
    Ok(ListArgs { filter: select.filter.expr, order, limit, offset })
}

/// The rows of a Toasty insert, as the columns each sets.
fn insert_rows(
    meta: &Meta,
    model: toasty_core::schema::app::ModelId,
    statement: Statement,
) -> Result<Vec<Vec<(usize, CoreExpr)>>, Error> {
    let Statement::Insert(insert) = statement else { return Err(Error::new("expected an insert")) };
    let ExprSet::Values(values) = insert.source.body else {
        return Err(Error::new("rumble's db can't run this insert"));
    };
    let m = meta.model(model);
    values
        .rows
        .into_iter()
        .map(|row| {
            let CoreExpr::Record(record) = row else { return Err(Error::new("rumble's db can't run this insert")) };
            let mut fields = Vec::new();
            for (index, expr) in record.fields.into_iter().enumerate() {
                if matches!(expr, CoreExpr::Default | CoreExpr::Value(Value::Null)) {
                    continue;
                }
                if m.column_by_index(index).is_none() {
                    return Err(Error::new(format!(
                        "rumble's db inserts one model at a time: insert the related rows of `{}` on their own",
                        m.name
                    )));
                }
                fields.push((index, expr));
            }
            Ok(fields)
        })
        .collect()
}

fn load_rows<M: Model>(meta: &Meta, rows: &[impl std::ops::Deref<Target = Row>]) -> Result<Vec<M>, Error> {
    rows.iter().map(|r| load_row::<M>(meta, r)).collect()
}

impl Db {
    fn request<T>(&self, action: &str, run: Run<T>) -> DbRequest<T> {
        DbRequest { session: self.session.clone(), action: action.into(), run }
    }

    /// Reads the rows of a query the caller may read.
    ///
    /// ```ignore
    /// let posts = r.db.find_many(Post::filter_by_author_id(id)).await?;
    /// ```
    pub fn find_many<M, Q>(&self, query: Q) -> DbRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = list_args(M::id(), query.into_statement().into_untyped());
        self.request(
            "read",
            Box::new(move |s, action| {
                Box::pin(async move {
                    let rows = s.find_rows(M::id(), args?, &action).await?;
                    load_rows(s.meta(), &rows.iter().collect::<Vec<_>>())
                })
            }),
        )
    }

    /// Reads the first row of a query the caller may read.
    ///
    /// ```ignore
    /// let post = r.db.find_first(Post::filter_by_id(id)).await?;
    /// ```
    pub fn find_first<M, Q>(&self, query: Q) -> DbRequest<Option<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = list_args(M::id(), query.into_statement().into_untyped());
        self.request(
            "read",
            Box::new(move |s, action| {
                Box::pin(async move {
                    let args = ListArgs { limit: Some(1), ..args? };
                    let rows = s.find_rows(M::id(), args, &action).await?;
                    rows.first().map(|r| load_row::<M>(s.meta(), r)).transpose()
                })
            }),
        )
    }

    /// Like [`find_first`](Self::find_first), but fails with `NOT_FOUND`
    /// when the caller can't read a matching row.
    ///
    /// ```ignore
    /// let post = r.db.find_first_or_throw(Post::filter_by_id(id)).await?;
    /// ```
    pub fn find_first_or_throw<M, Q>(&self, query: Q) -> DbRequest<M>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.find_first(query).then(|row| row.ok_or_else(|| not_found::<M>("read")))
    }

    /// Counts the rows of a query the caller may read.
    ///
    /// ```ignore
    /// let n = r.db.count(Post::all()).await?;
    /// ```
    pub fn count<M, Q>(&self, query: Q) -> DbRequest<u64>
    where
        M: Model,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = list_args(M::id(), query.into_statement().into_untyped());
        let model = M::id();
        self.request(
            "read",
            Box::new(move |s, action| Box::pin(async move { s.count(model, args?.filter, Some(&action)).await })),
        )
    }

    /// Inserts a row the caller may create; returns it as the caller may
    /// read it (`None` when they may not).
    ///
    /// ```ignore
    /// let post = r.db.insert(Post::create().content("Hi")).await?;
    /// ```
    pub fn insert<I>(&self, create: I) -> DbRequest<Option<I::Model>>
    where
        I: IntoInsert,
        I::Model: Send + 'static,
    {
        let many = self.insert_many([create]);
        DbRequest {
            session: many.session,
            action: many.action,
            run: Box::new(move |s, action| {
                Box::pin(async move { Ok((many.run)(s, action).await?.into_iter().next()) })
            }),
        }
    }

    /// Inserts rows the caller may create; returns those the caller may read.
    pub fn insert_many<I>(&self, creates: impl IntoIterator<Item = I>) -> DbRequest<Vec<I::Model>>
    where
        I: IntoInsert,
        I::Model: Send + 'static,
    {
        let statements: Vec<Statement> =
            creates.into_iter().map(|c| toasty::Statement::from(c.into_insert()).into_untyped()).collect();
        let model = <I::Model as Model>::id();
        self.request(
            "create",
            Box::new(move |s, action| {
                Box::pin(async move {
                    let mut rows = Vec::new();
                    for statement in statements {
                        rows.extend(insert_rows(s.meta(), model, statement)?);
                    }
                    let inserted = s.insert_rows(model, rows, &action).await?;
                    load_rows(s.meta(), &inserted)
                })
            }),
        )
    }

    /// Updates the rows of a query the caller may update; `set` gets the
    /// model's update builder. Returns the rows as the caller may read them.
    ///
    /// ```ignore
    /// let users = r.db.update(User::filter_by_id(id), |u| u.name("Ada")).await?;
    /// ```
    pub fn update<M, Q, F>(&self, query: Q, set: F) -> DbRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
    {
        let args = list_args(M::id(), query.into_statement().into_untyped());
        let builder = set(M::UpdateQuery::from(toasty::stmt::Query::<List<M>>::all()));
        let assignments = match builder.into_statement().into_untyped() {
            Statement::Update(update) => update
                .assignments
                .into_iter()
                .map(|(projection, assignment)| match (projection.as_ref(), assignment) {
                    ([index], toasty_core::stmt::Assignment::Set(expr)) => Ok((*index, expr)),
                    _ => Err(Error::new("rumble's db only sets whole columns")),
                })
                .collect::<Result<Vec<_>, _>>(),
            _ => Err(Error::new("expected an update")),
        };
        self.request(
            "update",
            Box::new(move |s, action| {
                Box::pin(async move {
                    let filter = args?.filter.unwrap_or_else(crate::filter::always);
                    let rows = s.update_rows(M::id(), filter, assignments?, &action).await?;
                    load_rows(s.meta(), &rows)
                })
            }),
        )
    }

    /// Like [`update`](Self::update), but fails with `NOT_FOUND` when no
    /// row the caller may update matches.
    ///
    /// ```ignore
    /// let users = r.db.update_or_throw(User::filter_by_id(id), |u| u.name("Ada")).await?;
    /// ```
    pub fn update_or_throw<M, Q, F>(&self, query: Q, set: F) -> DbRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
    {
        self.update(query, set).then(|rows| non_empty(rows, "update"))
    }

    /// Like [`delete`](Self::delete), but fails with `NOT_FOUND` when no
    /// row the caller may delete matches.
    pub fn delete_or_throw<M, Q>(&self, query: Q) -> DbRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.delete(query).then(|rows| non_empty(rows, "delete"))
    }

    /// Deletes the rows of a query the caller may delete; returns them as
    /// the caller could read them before.
    ///
    /// ```ignore
    /// let deleted = r.db.delete(Post::filter_by_id(id)).await?;
    /// ```
    pub fn delete<M, Q>(&self, query: Q) -> DbRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = list_args(M::id(), query.into_statement().into_untyped());
        self.request(
            "delete",
            Box::new(move |s, action| {
                Box::pin(async move {
                    let filter = args?.filter.unwrap_or_else(crate::filter::always);
                    let rows = s.delete_rows(M::id(), filter, &action).await?;
                    load_rows(s.meta(), &rows)
                })
            }),
        )
    }
}
