//! The object types: a model's columns and relations, and fields of your own.

use rumble::{Error, Resolve, Rumble};

use crate::context::Caller;
use crate::models::{Comment, Post, User};

/// Doc comments describe the arguments in the schema.
#[derive(rumble::Args)]
struct Greeting {
    /// How to greet, `Hello` by default.
    word: Option<String>,
}

pub fn expose(r: &Rumble) {
    // `search` picks the columns the fuzzy search looks at, all texts by default.
    // `name` would give the type another name than the model
    let user = r.implement_object::<User>().search(|user| user.name());

    user.field("greeting").resolve(|r: Resolve<Caller, Greeting, User>| async move {
        let word = r.args.word.as_deref().unwrap_or("Hello");
        Ok::<_, Error>(format!("{word} {}", r.parent.name))
    });

    // a field that returns rows: callers only get what they may read of them.
    // `None` if there is no such post
    user.field("latestPost").resolve(|r: Resolve<Caller, (), User>| async move {
        let posts = Post::filter_by_author_id(r.parent.id);
        r.guarded.find_first(posts.order_by(Post::fields().id().desc())).await
    });

    r.implement_object::<Post>();
    // no `search` argument on lists of comments
    r.implement_object::<Comment>().no_search();
}
