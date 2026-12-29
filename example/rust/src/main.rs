//! A small blog API with rumble: users, their posts and comments.
//!
//! - [`models`], [`profile`]: the tables, as Toasty models, and the types in them
//! - [`context`]: who is calling
//! - [`abilities`]: who may do what
//! - [`objects`], [`queries`], [`mutations`], [`subscriptions`]: the API
//! - [`scalars`]: a type of our own that checks its values
//! - [`mcp`], [`webhooks`]: for AI agents and other servers
//! - [`settings`]: limits, CORS and logs
//! - [`jobs`]: work outside of a request
//! - [`database`]: migrates the database and adds example data
//! - `tests`: how to test all of it
//!
//! Start it with `cargo run -p rumble-example`. `cargo run -p rumble-example -- schema`
//! prints the GraphQL schema instead, for tools that need it as a file.

mod abilities;
mod context;
mod database;
mod jobs;
mod mcp;
mod models;
mod mutations;
mod objects;
mod profile;
mod queries;
mod scalars;
mod settings;
mod subscriptions;
#[cfg(test)]
mod tests;
mod webhooks;

use std::time::Duration;

use axum::routing::post;
use rumble::pubsub::PostgresPubSub;
use rumble::{RestConfig, Rumble, Search};
use toasty_driver_postgresql::PostgreSQL;

use crate::context::Caller;
use crate::models::{Comment, Post, User};

type AnyError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    // rumble reports its work as `tracing` spans and events; set RUST_LOG to see more
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();

    let url = database_url();
    let db = database::prepare(&url).await?;
    let rumble = api(&url).await?;
    if std::env::args().nth(1).as_deref() == Some("schema") {
        println!("{}", rumble.sdl());
        return Ok(());
    }

    tokio::spawn(jobs::clean_up(rumble.clone(), db));

    // for other servers than axum there is `rumble::tower::service`, with the feature
    // `tower`. It has no WebSockets, subscriptions work over server-sent events there
    let app = axum::Router::new().route("/target", post(webhooks::receive)).merge(rumble::axum::router(rumble.clone()));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("GraphiQL: http://localhost:3000/graphql");
    println!("REST:     http://localhost:3000/api");
    println!("MCP:      http://localhost:3000/mcp");
    axum::serve(listener, app).with_graceful_shutdown(stopped(rumble)).await?;
    Ok(())
}

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

/// The API on the database at `url`.
async fn api(url: &str) -> Result<Rumble, AnyError> {
    let rumble = rumble::rumble()
        .models(toasty::models!(User, Post, Comment))
        .driver(PostgreSQL::new(url)?)
        .context(context::caller)
        // callers over MCP always count as AI. This tells rumble about others
        .is_ai(|caller: &Caller| caller.is_bot)
        // related rows only contain their id by default. With 1 you get them in full, but
        // not the ones related to them
        .rest(RestConfig::default().relation_depth(1).webhooks(webhooks::config()))
        .mcp(mcp::config())
        .on_mcp_call(mcp::log)
        // adds a fuzzy search to the lists: `users(search: { term: "ada" })`. With a lower
        // threshold (0.3 by default) more rows match. `true` turns it on as well
        .search(Search::threshold(0.2))
        // only needed if you run several instances of your server: it lets them hear of each
        // other's changes. `RedisPubSub` does the same through Redis
        .pubsub(PostgresPubSub::connect(url).await?)
        // ends subscriptions after a while, so clients have to start them again
        .max_subscription_lifetime(Duration::from_secs(60 * 60))
        // changes within this time cause only one update
        .subscription_debounce(Duration::from_millis(100))
        // also notices writes which other programs make. Needs `wal_level = logical` in Postgres.
        // If you turn it off again, drop its replication slot, otherwise Postgres keeps the
        // changes forever
        .change_feed(false)
        // GraphiQL, the REST explorer and introspection. Off by default
        .api_docs(true)
        // shows clients the messages of unexpected errors, in debug builds only
        .expose_errors(cfg!(debug_assertions))
        .on_error(settings::report)
        // the most rows a list returns, no matter what the client asks for
        .default_limit(100)
        .limits(settings::limits())
        .cors(settings::cors())
        .telemetry(settings::telemetry())
        // turn this off if a proxy in front of your server already does it
        .compression(true)
        // logs a warning on startup if an index for a relation is missing
        .missing_index_warnings(true)
        // there are a few more, let your editor guide you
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

/// Waits for Ctrl+C.
async fn stopped(rumble: Rumble) {
    let _ = tokio::signal::ctrl_c().await;
    // tells the targets of webhooks that they have to subscribe again
    rumble.close().await;

    // the server now waits for open requests, but a subscription could stay open for hours
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        std::process::exit(0);
    });
}
