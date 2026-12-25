//! Who may do what. Nothing is allowed until a rule allows it, and every read
//! and write of the API goes through these rules.

use std::sync::Arc;

use rumble::{FilterArgs, Grant, Outcome, Rumble};

use crate::context::Caller;
use crate::models::{Comment, Post, User};

pub fn define(r: &Rumble) {
    // everyone reads the names of users
    r.abilities::<User>().allow("read").when(Grant::all().columns(["id", "name"]));

    // a condition limits a rule to some rows: users read all of themselves, and
    // update themselves
    r.abilities::<User>().allow(["read", "update"]).when(|caller: &Caller| match caller.user_id {
        Some(id) => User::fields().id().eq(id).into(),
        None => Outcome::Deny,
    });

    // several rules for an action add up: published posts, and one's own
    r.abilities::<Post>().allow("read").when(Post::fields().published().eq(true));
    r.abilities::<Post>().allow(["read", "create", "update", "delete"]).when(|caller: &Caller| match caller.user_id {
        Some(id) => Post::fields().author_id().eq(id).into(),
        None => Outcome::Deny,
    });

    // a condition may follow relations
    r.abilities::<Comment>().allow("read").when(Comment::fields().post().published().eq(true));

    // a filter in Rust, for what the database can't decide; it runs on the rows
    // a read returned
    r.abilities::<Comment>().filter("read").prefetch(|_: Arc<Caller>| async { Ok(blocked_words()) }).by(
        |f: FilterArgs<Caller, Comment, Vec<&str>>| async move {
            let clean = |comment: &Comment| !f.prefetched.iter().any(|word| comment.text.contains(word));
            Ok(f.entities.into_iter().filter(clean).collect())
        },
    );
}

/// Stands for something loaded once per read, say from another service.
fn blocked_words() -> Vec<&'static str> {
    vec!["spam"]
}
