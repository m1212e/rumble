//! A small blog API with rumble: users, their posts and comments.
//!
//! - [`models`]: the tables, as Toasty models
//! - [`context`]: who is calling
//! - [`abilities`]: who may do what
//! - [`scalars`]: a type of our own that checks its values
//! - [`objects`], [`queries`], [`mutations`], [`subscriptions`]: the API
//! - [`database`]: migrates the database and adds example data

mod abilities;
mod context;
mod database;
mod models;
mod mutations;
mod objects;
mod queries;
mod scalars;
mod subscriptions;

use rumble::Rumble;
use toasty_driver_postgresql::PostgreSQL;

use crate::models::{Comment, Post, User};

type AnyError = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    // rumble reports its work as `tracing` spans and events; set RUST_LOG to see more
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();

    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    database::prepare(&url).await?;

    let rumble = api(&url).await?;
    let app = axum::Router::new().merge(rumble::axum::router(rumble));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("GraphiQL: http://localhost:3000/graphql");
    println!("REST:     http://localhost:3000/api");
    println!("MCP:      http://localhost:3000/mcp");
    axum::serve(listener, app).with_graceful_shutdown(stopped()).await?;
    Ok(())
}

/// The API on the database at `url`.
async fn api(url: &str) -> Result<Rumble, AnyError> {
    let rumble = rumble::rumble()
        .models(toasty::models!(User, Post, Comment))
        .driver(PostgreSQL::new(url)?)
        .context(context::caller)
        .rest(true)
        .mcp(true)
        // adds a fuzzy search to the lists: `users(search: { term: "ada" })`
        .search(true)
        // GraphiQL, the REST explorer and introspection
        .api_docs(true)
        .connect()
        .await?;

    abilities::define(&rumble);
    objects::expose(&rumble);
    queries::expose(&rumble);
    mutations::expose(&rumble);
    subscriptions::expose(&rumble);

    // builds the schema now, so a mistake shows at the start and not at the first request
    rumble.build()?;
    Ok(rumble)
}

/// Resolves on Ctrl+C.
async fn stopped() {
    let _ = tokio::signal::ctrl_c().await;
}
