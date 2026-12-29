//! What can be read. Each model gets a list (`posts`) and a single row
//! (`post(id: …)`), both also as subscriptions that send the result again
//! whenever it changes.

use rumble::{Error, Resolve, Rumble};

use crate::context::Caller;
use crate::models::{Comment, Post, User};
use crate::scalars::Slug;

/// How a user's posts do.
#[derive(rumble::Output)]
struct Statistics {
    published: i32,
    drafts: i32,
    mood: Mood,
}

#[derive(rumble::Args)]
struct Linked {
    slug: Slug,
}

#[derive(rumble::Enum)]
enum Mood {
    Quiet,
    Busy,
}

pub fn expose(r: &Rumble) {
    r.implement_query::<User>();
    r.implement_query::<Post>();
    r.implement_query::<Comment>();
    // `postsCount`
    r.implement_count::<Post>();

    // a query of your own; `guarded` reads through the caller's abilities
    r.query_field("myPosts").resolve(|r: Resolve<Caller>| async move {
        r.guarded.find_many(Post::filter_by_author_id(r.context.signed_in()?)).await
    });

    // `linkTo(slug: "Hello World")` answers "/posts/hello-world"
    r.query_field("linkTo")
        .resolve(|r: Resolve<Caller, Linked>| async move { Ok::<_, Error>(format!("/posts/{}", r.args.slug)) });

    // a field may return types of your own instead of a model
    r.query_field("myStatistics").resolve(|r: Resolve<Caller>| async move {
        let posts = r.guarded.find_many(Post::filter_by_author_id(r.context.signed_in()?)).await?;
        let published = posts.iter().filter(|post| post.published).count() as i32;
        let mood = if posts.len() > 2 { Mood::Busy } else { Mood::Quiet };
        Ok(Statistics { published, drafts: posts.len() as i32 - published, mood })
    });
}
