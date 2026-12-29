//! Who may do what. Nothing is allowed until a rule allows it, and every read
//! and write of the API goes through these rules.

use std::sync::Arc;

use rumble::Rumble;

use crate::context::Caller;
use crate::models::{Comment, Post, User};

pub fn define(r: &Rumble) {
    // everyone reads the names of users
    r.abilities::<User>().allow("read").columns(|user| (user.id(), user.name()));

    // a condition limits a rule to some rows: users read all of themselves, and
    // update themselves; `None` grants nothing
    r.abilities::<User>()
        .allow(["read", "update"])
        .when(|caller: &Caller| caller.user_id.map(|id| User::fields().id().eq(id)));

    // AI agents (everyone who calls over MCP) never get to see the addresses
    r.abilities::<User>().hide_columns_from_ai(|user| user.email());

    // several rules for an action add up: published posts, and one's own
    r.abilities::<Post>().allow("read").when(Post::fields().published().eq(true));
    r.abilities::<Post>()
        .allow(["read", "create", "update", "delete"])
        .when(|caller: &Caller| caller.user_id.map(|id| Post::fields().author_id().eq(id)));

    // a condition may follow relations
    r.abilities::<Comment>().allow("read").when(Comment::fields().post().published().eq(true));

    // a filter on app level, for what the database can't decide; it runs on the rows
    // a read returned
    r.abilities::<Comment>()
        .filter("read")
        .prefetch(|_: Arc<Caller>| async { Ok(blocked_words()) })
        .keep(|_, comment, words| !words.iter().any(|word| comment.text.contains(word)));
}

/// Stands for something loaded once per read, say from another service.
fn blocked_words() -> Vec<&'static str> {
    vec!["spam"]
}
