//! Data that is in no table of this database, such as what another service has: the
//! app describes its kinds when a request names them, and reads them itself.

use std::sync::Arc;

use serde_json::{Value as Json, json};

use crate::api::signature::Raw;
use crate::api::{BoxFuture, Error, Resolve, context};
use crate::engine::{Caller, ResolveParams};

/// A kind of data that the app reads itself, for
/// [`RuntimeSchema::entities`](super::RuntimeSchema::entities).
///
/// ```ignore
/// Entity::new("Flight")
///     .field("number", "String")
///     .field("seats", "Int")
///     .relation("aircraft", "Aircraft")
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entity {
    pub(super) name: String,
    pub(super) about: Option<String>,
    pub(super) fields: Vec<EntityField>,
    pub(super) relations: Vec<EntityRelation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct EntityField {
    pub name: String,

    /// Its GraphQL type, such as `Int` or `[String!]`.
    pub ty: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct EntityRelation {
    pub name: String,

    /// The name of the entity it leads to.
    pub target: String,
}

impl Entity {
    /// `Flight` has the type `Flight` and the queries `flight` and `flightCount`.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), about: None, fields: vec![], relations: vec![] }
    }

    /// What it is, for people who read the schema.
    pub fn description(mut self, about: impl Into<String>) -> Self {
        self.about = Some(about.into());
        self
    }

    /// A field of one of the types `String`, `Int`, `BigInt`, `Float`, `Decimal`,
    /// `Boolean`, `JSON`, `DateTime` and `Date`, or a list such as `[String!]`. Clients
    /// can filter and sort by it, except for lists. Leave out what the caller may not see.
    pub fn field(mut self, name: impl Into<String>, ty: impl Into<String>) -> Self {
        self.fields.push(EntityField { name: name.into(), ty: ty.into() });
        self
    }

    /// Leads to one or no row of the entity `target`. A caller whom that one is not
    /// described to doesn't see the relation.
    pub fn relation(mut self, name: impl Into<String>, target: impl Into<String>) -> Self {
        self.relations.push(EntityRelation { name: name.into(), target: target.into() });
        self
    }
}

/// The entities that a request may mean.
#[derive(Debug, Clone)]
pub struct EntityNames {
    pub(super) names: Vec<String>,
    pub(super) is_ai: bool,
}

impl EntityNames {
    /// Each name as a request has it and as a type is called, such as `flight` and
    /// `Flight`. Any word that a client sent can be among them.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Whether `name` is one of them.
    pub fn has(&self, name: &str) -> bool {
        self.names.iter().any(|one| one == name)
    }

    /// An AI agent is calling.
    pub fn is_ai(&self) -> bool {
        self.is_ai
    }
}

/// What a client wants of an entity. The fields it selected are in
/// [`Resolve::selection`](crate::Resolve::selection).
#[derive(Debug, Clone, PartialEq)]
pub struct EntityQuery {
    /// As it was described.
    pub entity: String,

    /// Answer with the number of rows that match, not with a list of them.
    pub count: bool,

    /// The `where` of the request, such as `{"aircraft": {"maker": {"eq": "Boeing"}}}`,
    /// or null. It names nothing that was not described.
    pub filter: Json,

    /// What to sort by, the first one first.
    pub order_by: Vec<EntityOrder>,

    /// How many rows at most. Without one of the client, it is the `default_limit`.
    pub limit: Option<u64>,
    pub offset: u64,
}

/// A field to sort by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityOrder {
    pub field: String,
    pub descending: bool,
}

type Describe = dyn Fn(Caller, EntityNames) -> BoxFuture<Result<Vec<Entity>, Error>> + Send + Sync;
type Load = dyn Fn(ResolveParams, EntityQuery) -> BoxFuture<Result<Json, Error>> + Send + Sync;

/// What the app says about its entities, for any context.
#[derive(Clone)]
pub(super) struct Entities {
    describe: Arc<Describe>,
    load: Arc<Load>,
}

impl Entities {
    pub fn new<C, D, Described, L, Loaded>(describe: D, load: L) -> Self
    where
        C: Send + Sync + 'static,
        D: Fn(Arc<C>, EntityNames) -> Described + Send + Sync + 'static,
        Described: Future<Output = Result<Vec<Entity>, Error>> + Send + 'static,
        L: Fn(Resolve<C, EntityQuery>) -> Loaded + Send + Sync + 'static,
        Loaded: Future<Output = Result<Raw, Error>> + Send + 'static,
    {
        let describe = move |caller: Caller, names| -> BoxFuture<Result<Vec<Entity>, Error>> {
            match context::downcast::<C>(caller.ctx) {
                Ok(caller) => Box::pin(describe(caller, names)),
                Err(e) => Box::pin(async { Err(e) }),
            }
        };

        let load = move |params: ResolveParams, query| -> BoxFuture<Result<Json, Error>> {
            match context::downcast::<C>(params.session.ctx()) {
                Ok(caller) => {
                    let rows = load(Resolve::new(caller, query, (), params.selection, params.session));
                    Box::pin(async move { Ok(rows.await?.0) })
                }
                Err(e) => Box::pin(async { Err(e) }),
            }
        };

        Self { describe: Arc::new(describe), load: Arc::new(load) }
    }

    pub async fn describe(&self, caller: &Caller, names: Vec<String>) -> Result<Vec<Entity>, Error> {
        (self.describe)(caller.clone(), EntityNames { names, is_ai: caller.is_ai }).await
    }

    pub async fn load(&self, params: ResolveParams, query: EntityQuery) -> Result<Json, Error> {
        let count = query.count;
        let found = (self.load)(params, query).await?;
        // a mistake in the app, which GraphQL would tell in words of its own
        if count && !found.is_u64() {
            return Err(Error::internal(format!("the count of an entity is a number, `load` answered {found}")));
        }

        Ok(if found.is_null() { json!([]) } else { found })
    }
}
