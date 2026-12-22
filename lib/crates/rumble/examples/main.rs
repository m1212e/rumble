//! example/src/main.ts in Rust: the same API, block by block. Run it with
//! `cargo run --example main --features axum` against the example database
//! (`bun run dev:example:seed`).

use std::sync::Arc;

use rumble::{Outcome, RequestHead, Resolve};
use toasty_driver_postgresql::PostgreSQL;

/*

  Models are Toasty models (instead of a Drizzle schema).

*/

#[derive(Debug, toasty::Model)]
#[table = "users_table"]
struct User {
    #[key]
    #[auto]
    id: i32,
    name: String,
    #[has_many(pair = author)]
    posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "posts_table"]
struct Post {
    #[key]
    #[auto]
    id: i32,
    content: String,
    #[index]
    author_id: Option<i32>,
    #[belongs_to(key = author_id, references = id)]
    author: toasty::Deferred<Option<User>>,
}

#[derive(Debug, toasty::Model)]
#[table = "comments_table"]
struct Comment {
    #[key]
    #[auto]
    id: i32,
    text: String,
    #[index]
    post_id: Option<i32>,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Option<Post>>,
    owner_id: Option<i32>,
}

/// What abilities and resolvers know about the caller.
struct Me {
    user_id: i32,
}

/// The arguments of `greeting`.
#[derive(rumble::Args)]
struct GreetingArgs {
    /// abc
    amount: Option<i32>,
}

#[derive(rumble::Args)]
struct AuthorArgs {
    author_id: i32,
}

#[derive(rumble::Args)]
struct UpdateUsername {
    user_id: i32,
    new_name: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /*

      Next, we create a rumble instance.

    */

    let r = rumble::rumble()
        .models(toasty::models!(User, Post, Comment))
        .driver(PostgreSQL::new("postgres://postgres:postgres@localhost:5432/postgres")?)
        // the context gets the request and returns what your abilities and
        // resolvers need to know about the caller
        .context(|_request: RequestHead| async move {
            // for this example we mock a signed in user
            Ok(Me { user_id: 2 })
        })
        // GraphiQL, introspection and the REST explorer
        .api_docs(true)
        .build()
        .await?;

    /*

      Abilities are things callers are allowed to do: an action and, optionally, a condition.

    */

    // users can see and edit themselves
    r.abilities::<User>().allow(["read", "update", "delete"]).when(|me: &Me| User::fields().id().eq(me.user_id));

    // everyone can read posts
    r.abilities::<Post>().allow("read");

    // only the author can update or delete a post
    r.abilities::<Post>().allow(["update", "delete"]).when(|me: &Me| Post::fields().author_id().eq(me.user_id));

    // a condition can decide more elaborately: a filter, everything, or nothing
    r.abilities::<Comment>().allow("read").when(|me: &Me| match me.user_id {
        1 => Outcome::Allow,
        2 => Comment::fields().post().author_id().eq(me.user_id).into(),
        _ => Outcome::Deny,
    });

    // you can also grant only some columns, for every row or per condition
    // r.abilities::<User>().allow("read").when(rumble::Grant::all().columns(["id", "name"]));

    // application level filters run after the database query, for checks SQL can't do
    r.abilities::<Post>().filter("read").prefetch(|_me: Arc<Me>| async move { Ok("some prefetch data") }).by(
        |f: rumble::FilterArgs<Me, Post, &str>| async move {
            // we could do some filtering based on what f.prefetched contains
            Ok(f.entities)
        },
    );

    /*

      Objects: `implement_object` exposes the model's columns and relations.
      Custom fields go next to them.

    */

    r.implement_object::<User>().field("greeting").resolve(|r: Resolve<Me, GreetingArgs, User>| async move {
        Ok(format!("Hello {}, you have provided the number: {:?}", r.parent.name, r.args.amount))
    });
    r.implement_object::<Post>();
    r.implement_object::<Comment>();

    /*

      Queries: a list and a single row query per model, and their subscription twins.

    */

    r.implement_query::<User>();
    r.implement_query::<Post>();
    r.implement_query::<Comment>();
    r.implement_count::<Post>();

    // your own queries read through the caller's abilities with `guarded`
    r.query_field("postsOfAuthor").resolve(|r: Resolve<Me, AuthorArgs>| async move {
        r.guarded.find_many(Post::filter_by_author_id(r.args.author_id)).await
    });

    /*

      Mutations: writes through `guarded` check the caller's abilities too.

    */

    r.mutation_field("updateUsername").resolve(|r: Resolve<Me, UpdateUsername>| async move {
        // NOT_FOUND when the caller can't update that user
        let mut users =
            r.guarded.update_or_throw(User::filter_by_id(r.args.user_id), |u| u.name(r.args.new_name)).await?;
        Ok(users.remove(0))
    });

    // your own Toasty queries and rumble's writes can share one transaction
    r.mutation_field("deleteOwnPosts").mcp(rumble::Mcp::Confirm).resolve(|r: Resolve<Me>| async move {
        r.transaction(|tx| async move {
            // the caller's ability as a Toasty filter
            let can_delete = tx.guarded.filter::<Post>("delete").await?;
            let mut db = tx.toasty.clone();
            let own: Vec<Post> =
                Post::filter(Post::fields().author_id().eq(tx.context.user_id).and(can_delete)).exec(&mut db).await?;
            let ids: Vec<i32> = own.iter().map(|p| p.id).collect();
            let deleted = tx.guarded.delete(Post::filter(Post::fields().id().in_list(ids))).await?;
            Ok(deleted.len() as i32)
        })
        .await
    });

    // after raw SQL that bypasses rumble, announce the change
    // r.inserted("posts", [id]);

    /*

      Serving: GraphQL, SSE, WebSockets, GraphiQL, REST and MCP.

    */

    let app = axum::Router::new().merge(rumble::axum::router(r));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("Visit http://localhost:3000/graphql (REST at /api)");
    axum::serve(listener, app).await?;
    Ok(())
}
