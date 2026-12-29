//! An MCP server, so AI agents can use the API. They get a tool for every query,
//! and the same abilities apply. Add `http://localhost:3000/mcp` to your agent.

use rumble::{Ctx, McpCall, McpConfig};

use crate::context::Caller;

pub fn config() -> McpConfig {
    // To let agents sign in with OAuth, set `oauth`, too. Check the token in your
    // `context` function
    //
    // McpConfig { oauth: Some(McpOAuth { resource, authorization_servers, .. }), ..config }
    McpConfig::default()
        .name("blog", env!("CARGO_PKG_VERSION"))
        .instructions("A small blog with users and their posts.")
    // offers all mutations. By default only those marked with `mcp()` are available
    // .mutations()
}

/// Keeps a log of what the agents do.
pub fn log(call: McpCall, context: &Ctx) {
    let user = context.downcast_ref::<Caller>().and_then(|caller| caller.user_id);
    let outcome = call.error.as_deref().unwrap_or("ok");
    println!("User {user:?} called {}: {outcome}", call.tool);
}
