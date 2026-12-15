//! rumble: a GraphQL API with row and column level abilities, generated from
//! your Toasty models.
//!
//! One engine serves the Rust crate and, compiled to wasm, the TypeScript
//! package. Hosts supply the database driver, the request context and their
//! own resolvers; rumble builds the schema, resolves abilities and runs every
//! query through Toasty.

pub mod abilities;
pub mod catalog;
mod error;
mod errors_ext;
pub mod filter;
pub mod graphql;
pub mod http;
pub mod loader;
pub mod meta;
mod session;
pub mod types;
pub mod sql_bridge;
pub mod value;
pub mod where_input;

use std::collections::HashMap;
use std::sync::Arc;

use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelId;

pub use abilities::{AppFilter, BoxFuture, Ctx, Grant, Outcome, Registry, Rule, RuleId};
pub use catalog::Catalog;
pub use error::Error;
pub use graphql::{
    CountConfig, CustomField, ErrorConfig, Limits, ObjectConfig, Search, SearchColumns, Output, QueryConfig, ResolveParams, Resolver,
    SchemaConfig,
};
pub use http::{Cors, HttpConfig, HttpRequest, HttpResponse};
pub use meta::Meta;
pub use session::Session;
pub use toasty_core::stmt::{Expr, Value};

use abilities::Compiled;
use session::Inner;

/// Collects models, abilities and fields before the schema is built.
pub struct Builder {
    db: toasty::Db,
    meta: Arc<Meta>,
    pub abilities: Registry,
    pub schema: SchemaConfig,
    pub default_limit: Option<i64>,
    pub read_action: String,
}

impl Builder {
    /// Starts from a connected Toasty database. `names` overrides the names
    /// models are addressed by (see [`Meta::from_schema`]).
    pub fn new(db: toasty::Db, names: &HashMap<ModelId, String>) -> Result<Self, Error> {
        Self::with_hints(db, names, &meta::ColumnHints::default())
    }

    fn with_hints(db: toasty::Db, names: &HashMap<ModelId, String>, hints: &meta::ColumnHints) -> Result<Self, Error> {
        let meta = Meta::from_schema(&db.schema().app, names, hints)?;
        Ok(Self {
            db,
            meta: Arc::new(meta),
            abilities: Registry::default(),
            schema: SchemaConfig::default(),
            default_limit: None,
            read_action: "read".into(),
        })
    }

    /// Connects through `driver` to the models described by a catalog.
    pub async fn from_catalog(catalog: &Catalog, driver: impl Driver) -> Result<Self, Error> {
        let (models, names, hints) = catalog.build()?;
        let mut builder = toasty::Db::builder();
        builder
            .models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            .max_pool_size(1);
        let db = builder.build(sql_bridge::Bridge(driver)).await?;
        Self::with_hints(db, &names, &hints)
    }

    pub fn meta(&self) -> &Arc<Meta> {
        &self.meta
    }

    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        Ok(self.meta.by_name(name)?.id)
    }

    pub fn build(self) -> Result<Rumble, Error> {
        let schema = graphql::build(self.meta.clone(), &self.schema)?;
        let errors = self.schema.errors.clone();
        let search = graphql::search_columns(&self.meta, &self.schema)?;
        if let Some(t) = self.schema.search.as_ref().and_then(|s| s.threshold) {
            if !(0.0..=1.0).contains(&t) {
                return Err(Error::new("the search threshold must be between 0 and 1"));
            }
        }
        let inner = Arc::new(Inner {
            db: self.db,
            meta: self.meta,
            abilities: Arc::new(Compiled {
                access: self.abilities.compile(),
                app_filters: self.abilities.compile_app_filters(),
            }),
            default_limit: self.default_limit,
            read_action: self.read_action,
            search,
            search_threshold: self.schema.search.as_ref().and_then(|s| s.threshold),
            search_ready: Default::default(),
        });
        Ok(Rumble { inner, schema, errors })
    }
}

/// A built engine, ready to serve requests.
#[derive(Clone)]
pub struct Rumble {
    inner: Arc<Inner>,
    schema: async_graphql::dynamic::Schema,
    errors: graphql::ErrorConfig,
}

impl Rumble {
    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// The schema in SDL.
    pub fn sdl(&self) -> String {
        self.schema.sdl()
    }

    /// Starts a request for the caller described by `ctx`.
    pub fn session(&self, ctx: Ctx) -> Arc<Session> {
        Arc::new(Session::new(self.inner.clone(), ctx))
    }

    /// Executes a GraphQL request.
    pub async fn execute(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> async_graphql::Response {
        let trace = session.errors.clone();
        let mut response = self.schema.execute(request.into().data(session)).await;
        if !response.errors.is_empty() {
            errors_ext::propagate(&trace, &mut response.data, &mut response.errors);
            for e in &mut response.errors {
                let internal = match e.extensions.as_mut() {
                    Some(ext) if ext.get(graphql::INTERNAL).is_some() => {
                        ext.unset(graphql::INTERNAL);
                        true
                    }
                    _ => false,
                };
                if internal {
                    if let Some(report) = &self.errors.report {
                        report(&Error::internal(e.message.clone()));
                    }
                    if self.errors.mask {
                        e.message = "Unexpected error.".into();
                    }
                }
            }
        }
        response
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.inner.db.clone();
        Ok(toasty::sql::statement(sql).exec(&mut db).await?)
    }
}
