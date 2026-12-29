//! Who may do what. Nothing is allowed until a rule allows it, and every read
//! and write of the API goes through these rules.

use std::sync::Arc;

use rumble::{Action, Error, FilterArgs, Grant, Outcome, Rumble};

use crate::context::Caller;
use crate::models::{Comment, Post, User};
use crate::profile::Role;

/// `read`, `create`, `update` and `delete` are checked by themselves. For
/// anything else, make up your own actions (see `removeComment` in `mutations`).
/// A text like `"moderate"` works, too.
pub struct Moderate;

impl Action for Moderate {
    fn name(&self) -> &str {
        "moderate"
    }
}

pub fn define(r: &Rumble) {
    users(r);
    posts(r);
    comments(r);
}

fn users(r: &Rumble) {
    // everyone reads the names of users. `limit` replaces the `default_limit`
    // for lists, `unlimited()` lifts it
    r.abilities::<User>()
        .allow("read")
        .columns(|user| (user.id(), user.name(), rumble::column(user.role())))
        .when(Grant::all().limit(500));

    // a condition limits a rule to some rows: users read all of themselves, and
    // update themselves; `None` grants nothing
    r.abilities::<User>()
        .allow(["read", "update"])
        .when(|caller: &Caller| caller.user_id.map(|id| User::fields().id().eq(id)));

    // everyone reads the address of moderators. A condition can use embedded types and
    // their fields; in `columns`, wrap them with `rumble::column`
    r.abilities::<User>()
        .allow("read")
        .columns(|user| (user.id(), rumble::column(user.address())))
        .when(User::fields().role().eq(Role::Moderator));

    // AI agents (everyone who calls over MCP) never get to see how to reach somebody.
    // `hide_from_ai()` hides the whole table from them
    r.abilities::<User>()
        .hide_columns_from_ai(|user| (user.email(), rumble::column(user.address()), rumble::column(user.contact())));
}

fn posts(r: &Rumble) {
    // several rules for an action add up: published posts, and one's own
    r.abilities::<Post>().allow("read").when(Post::fields().published().eq(true));
    r.abilities::<Post>()
        .allow(["read", "create", "update"])
        .when(|caller: &Caller| caller.user_id.map(|id| Post::fields().author_id().eq(id)));

    // the second argument says whether an AI agent is calling: they may only
    // delete drafts
    r.abilities::<Post>().allow("delete").when(|caller: &Caller, is_ai: bool| {
        let own = Post::fields().author_id().eq(caller.user_id?);
        Some(if is_ai { own.and(Post::fields().published().eq(false)) } else { own })
    });
}

fn comments(r: &Rumble) {
    // a condition may follow relations
    r.abilities::<Comment>().allow("read").when(Comment::fields().post().published().eq(true));

    // a rule may be async, and answer with an `Outcome`: `Allow` grants
    // everything, `Deny` nothing. An `Err` fails the request
    r.abilities::<Comment>().allow(Moderate).when(|caller: Arc<Caller>| async move {
        let may_moderate = is_moderator(caller.user_id).await?;
        Ok::<_, Error>(if may_moderate { Outcome::Allow } else { Outcome::Deny })
    });

    // a filter on app level, for what the database can't decide; it runs on the rows
    // a read returned. `prefetch` loads something once per read
    r.abilities::<Comment>()
        .filter("read")
        .prefetch(|_: Arc<Caller>| async { Ok(blocked_words()) })
        .keep(|_, comment, words| !words.iter().any(|word| comment.text.contains(word)));

    // `by` gets all rows at once and may be async, for example to ask another
    // service about them in one go
    r.abilities::<Comment>().filter("read").by(|f: FilterArgs<Caller, Comment>| async move {
        let too_long = |comment: &Comment| f.is_ai && comment.text.len() > 10_000;
        Ok(f.entities.into_iter().filter(|comment| !too_long(comment)).collect())
    });
}

/// Stands for a question to another service. Ada, the first user, moderates.
async fn is_moderator(user_id: Option<i32>) -> Result<bool, Error> {
    Ok(user_id == Some(1))
}

/// Stands for something loaded once per read, say from another service.
fn blocked_words() -> Vec<&'static str> {
    vec!["spam"]
}
