# rumble

A GraphQL API with row and column level abilities, generated from your
[Toasty](https://docs.rs/toasty) models. You say who may do what on which rows.
rumble builds the schema from your models and runs every read and write through
those rules, over HTTP, WebSockets, REST and MCP. It needs Postgres.

```toml
[dependencies]
rumble = { package = "rumble-rs", version = "0.0.0", features = ["axum"] }
toasty = { version = "0.12", default-features = false }
toasty-driver-postgresql = "0.12"
```

```rust,ignore
#[derive(Debug, toasty::Model)]
struct Post {
    #[key]
    #[auto]
    id: i32,
    title: String,
    #[index]
    author_id: i32,
}

/// What your rules and resolvers know about the caller.
struct Me {
    user_id: i32,
}

let r = rumble::rumble()
    .models(toasty::models!(Post))
    .driver(PostgreSQL::new(url)?)
    .context(|req: RequestHead| async move { Ok(Me { user_id: user_from(&req.headers)? }) })
    .connect()
    .await?;

r.abilities::<Post>().allow("read");
r.abilities::<Post>().allow("update").when(|me: &Me| Post::fields().author_id().eq(me.user_id));
r.implement_object::<Post>();
r.implement_query::<Post>();

let app = axum::Router::new().merge(rumble::axum::router(r));
```

Names in the API are camelCase: `author_id` is `authorId`.

The repository has a [complete example](https://github.com/m1212e/rumble/tree/main/example/rust).

| Feature        | What it adds                                          |
| -------------- | ----------------------------------------------------- |
| `ui` (default) | GraphiQL and the API reference, compiled in (2 MB)    |
| `axum`         | A router with WebSockets                              |
| `tower`        | A `tower::Service` over plain `http` types            |
| `postgres`     | Shares changes between instances with `LISTEN/NOTIFY` |
| `redis`        | Shares changes between instances through Redis        |
