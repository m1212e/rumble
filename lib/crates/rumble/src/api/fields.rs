//! Your own query, mutation, subscription and object fields.

use std::marker::PhantomData;
use std::sync::Arc;

use crate::engine::loader::Row;
use crate::engine::types::TypedName;
use crate::engine::{Builder, CustomField, Output, ResolveParams, Resolver, Subscriber, SubscriptionDef};
use futures_util::{Stream, StreamExt, stream};
use toasty::schema::Model;

use crate::api::output::IntoOutput;
use crate::api::rows::load_row;
use crate::api::{Args, Error, Resolve, Rumble, Session, context};

impl Rumble {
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

pub(crate) enum Place {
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
    output: Option<Output>,
    args: Vec<TypedName>,
    description: Option<String>,
    mcp: bool,
    _kind: PhantomData<fn() -> K>,
}

impl FieldBuilder<'_, MutationField> {
    /// Offers this mutation to AI agents as an MCP tool.
    ///
    /// ```ignore
    /// r.mutation_field("deleteOwnPosts").mcp().resolve(...);
    /// ```
    pub fn mcp(mut self) -> Self {
        self.mcp = true;
        self
    }
}

impl<'r, K: FieldKind> FieldBuilder<'r, K> {
    pub(crate) fn new(r: &'r Rumble, place: Place, name: &str) -> Self {
        r.configure(place.what(), |_| ());

        Self {
            r,
            place,
            name: name.into(),
            output: None,
            args: vec![],
            description: None,
            mcp: false,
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
        self.args.push(TypedName::new(name, ty));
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
        self.output = Some(Output::Type(ty.into()));
        self
    }

    /// Resolves the field. The resolver gets a [`Resolve`] and returns the
    /// field's value; returning `Post`, `Option<Post>` or `Vec<Post>` makes
    /// a field of those rows, read through the caller's abilities.
    ///
    /// ```ignore
    /// r.query_field("postsOfAuthor").resolve(|r: Resolve<Me, AuthorArgs>| async move {
    ///     r.guarded.find_many(Post::filter_by_author_id(r.args.author_id)).await
    /// });
    /// ```
    pub fn resolve<C, A, O, OK, Fut>(self, f: impl Fn(Resolve<C, A, K::Parent>) -> Fut + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: Args + Send + 'static,
        O: IntoOutput<OK>,
        Fut: Future<Output = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        let resolve: Resolver = Arc::new(move |p: ResolveParams| {
            let f = f.clone();

            Box::pin(async move {
                let parent = K::parent(&p.session, p.row.as_deref())?;
                f(resolve_with(p, parent)?).await?.into_json().map(Into::into)
            })
        });

        let Self { r, place, name, output, args, description, mcp, .. } = self;
        r.configure(place.what(), move |b| {
            let (output, args) = signature::<A, O, OK>(b, output, args);
            let field = CustomField { name, output, args, description, resolve, mcp };

            match place {
                Place::Query => b.schema.query_fields.push(field),
                Place::Mutation => b.schema.mutation_fields.push(field),
                Place::Object(i) => b.schema.objects[i].fields.push(field),
            }
        });
    }
}

/// The type and arguments of a field: those set by hand first, the rest from
/// the resolver's types, which are registered.
fn signature<A: Args, O: IntoOutput<OK>, OK>(
    b: &mut Builder,
    output: Option<Output>,
    mut args: Vec<TypedName>,
) -> (Output, Vec<TypedName>) {
    let output = output.unwrap_or_else(|| O::output(&mut b.schema.types));
    A::register(&mut b.schema.types);

    for arg in A::args() {
        match args.iter_mut().find(|by_hand| by_hand.name == arg.name) {
            Some(by_hand) => by_hand.description = arg.description,
            None => args.push(arg),
        }
    }

    (output, args)
}

/// What a resolver gets for a request.
fn resolve_with<C, A, P>(params: ResolveParams, parent: P) -> Result<Resolve<C, A, P>, Error>
where
    C: Send + Sync + 'static,
    A: Args,
{
    let context = context::downcast::<C>(params.session.ctx())?;
    let args = A::from_args(params.args).map_err(|e| Error::new(format!("invalid arguments: {}", e.message())))?;

    Ok(Resolve::new(context, args, parent, params.selection, params.session))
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
    /// subscription. `guarded` goes by the abilities at the time of each call,
    /// while `context` stays the one the subscription started with.
    ///
    /// ```ignore
    /// r.subscription_field("ticks").stream(|_: Resolve<Me>| {
    ///     futures_util::stream::iter([Ok(1), Ok(2)])
    /// });
    /// ```
    pub fn stream<C, A, O, OK, S>(self, f: impl Fn(Resolve<C, A>) -> S + Send + Sync + 'static)
    where
        C: Send + Sync + 'static,
        A: Args + Send + 'static,
        O: IntoOutput<OK>,
        S: Stream<Item = Result<O, Error>> + Send + 'static,
    {
        let f = Arc::new(f);
        let subscribe: Subscriber = Arc::new(move |p: ResolveParams| match resolve_with(p, ()) {
            Ok(resolve) => f(resolve).map(|event| event.and_then(O::into_json).map(Into::into)).boxed(),
            Err(e) => stream::once(async move { Err(e) }).boxed(),
        });

        let FieldBuilder { r, name, output, args, description, .. } = self.0;
        r.configure("subscription_field()", move |b| {
            let (output, args) = signature::<A, O, OK>(b, output, args);
            let field = SubscriptionDef { name, output, args, description, subscribe };
            b.schema.subscription_fields.push(field);
        });
    }
}
