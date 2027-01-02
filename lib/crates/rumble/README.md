# rumble

rumble is a combined ability and GraphQL builder for your [Toasty](https://docs.rs/toasty) models. You define who may do what, and rumble gives you an api which applies this to everything it reads and writes. Besides GraphQL it speaks REST and MCP, and offers strong support for real time data via subscriptions. It only works with Postgres.

The [example](https://github.com/m1212e/rumble/tree/main/example/rust) is a complete project that shows everything rumble can do, with comments. Start it with `cargo run -p rumble-example`.

## Getting started

```toml
[dependencies]
rumble = { package = "rumble-graphql", version = "1.2.0-rc.1", features = ["axum"] }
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

/// What your abilities and resolvers know about the caller.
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
r.implement_object::<Post>();
r.implement_query::<Post>();

let app = axum::Router::new().merge(rumble::axum::router(r));
```

Configure everything before the first request, later changes panic. Call `r.build()?` to find mistakes at the start.

Names in the api are camelCase: `author_id` becomes `authorId`.

## Abilities

Nothing is allowed until an ability allows it. A condition which returns `None` allows nothing.

```rust,ignore
// everyone can read the names
r.abilities::<User>().allow("read").columns(|u| (u.id(), u.name()));

// only the author can update posts
r.abilities::<Post>().allow("update").when(|me: &Me| Post::fields().author_id().eq(me.user_id));

// checks the database can't do
r.abilities::<Post>().filter("read").keep(|me: &Me, post| me.may_see(&post.title));
```

A field which an ability may hide has to be an `Option`.

## Your own fields

The arguments and the result are taken from your types. Derive `rumble::Args` for arguments, and `rumble::Output`, `rumble::Input`, `rumble::Enum` or `rumble::Scalar` for types of your own. Doc comments end up in the schema.

```rust,ignore
#[derive(rumble::Args)]
struct GreetingArgs {
    /// How often to greet.
    times: Option<i32>,
}

r.implement_object::<User>().field("greeting").resolve(|r: Resolve<Me, GreetingArgs, User>| async move {
    Ok(format!("Hello {}", r.parent.name).repeat(r.args.times.unwrap_or(1) as usize))
});
```

If you return a model, the caller only gets what they may read of it.

If you only learn at the start of your app what a type looks like, describe it with `r.object_type`, `r.input_type` or `r.enum_type` and name it in `.arg(..)` and `.returns(..)`. `r.selection` tells a resolver which fields the client wants, so it can leave out work for the others. Both are in [`queries.rs`](https://github.com/m1212e/rumble/blob/main/example/rust/src/queries.rs) of the example.

## Reading and writing

`r.guarded` reads and writes with the abilities of the caller, and notifies the subscriptions:

```rust,ignore
r.mutation_field("publish").resolve(|r: Resolve<Me, PublishArgs>| async move {
    r.guarded.update_one(Post::filter_by_id(r.args.id), |post| post.published(true)).await
});
```

- `update_one` and `delete_one` change exactly one row. If there is none the caller may change, they fail with `NOT_FOUND`.
- `update_count` and `delete_count` only return the number of rows. Use them for many rows.
- `r.transaction(|tx| ...)` gives you `tx.guarded` and `tx.toasty` for your own queries. An `Err` rolls everything back.
- `include` and queries through a relation (`user.posts()`) are not supported, use the foreign key.

Toasty does not create foreign keys yet, so add them to a migration yourself. Without them, deleting a user leaves their posts behind:

```sql
ALTER TABLE "posts"
    ADD FOREIGN KEY ("author_id") REFERENCES "users" ("id") ON DELETE CASCADE;
```

Toasty's own `delete` ignores `ON DELETE`. It deletes the rows of a required relation and clears the key of an optional one.

## Embedded types

Types with `#[derive(toasty::Embed)]` come along with their model:

| Type                               | In the api                                                                                         |
| ---------------------------------- | -------------------------------------------------------------------------------------------------- |
| a struct                           | an object. Filter and sort by its fields: `where: { address: { city: { eq: "Bonn" } } }`           |
| a newtype (`struct Email(String)`) | the value inside, or a scalar of its own with `rumble::Scalar`                                     |
| an enum                            | an enum                                                                                            |
| an enum with data                  | an object with `variant` and a field for each variant with data. Can only be filtered by `variant` |

Abilities can use their fields, too:

```rust,ignore
r.abilities::<User>().allow("read").when(|_: &Me| User::fields().address().city().eq("Bonn"));
```

To name an embedded struct in `columns`, wrap it: `rumble::column(u.address())`. You can't compare an enum with data as a whole, ask for one of its variants instead (`contact().is_none()`).

`rumble::EmailAddress`, `PhoneNumber` and `PersonName` are built in and check their values.

## Tables made at runtime

If your users design their own tables, for example for reports, keep them in a Postgres schema of their own. rumble finds them while the app runs, and clients can read, filter and subscribe to them like your models. There may be tens of thousands of them.

```rust,ignore
// who may read what comes from your own table of rights
async fn rights(me: Arc<Me>, tables: RuntimeTables, stored: Stored<Right>) -> Result<Vec<TableGrant>, Error> {
    let of_tables = Right::fields().table_name().in_list(tables.names().to_vec());
    let own = stored.filter(of_tables.and(Right::fields().user_id().eq(me.user_id))).await?;
    Ok(own.into_iter().map(Right::grant).collect())
}

let r = rumble::rumble()
    .models(toasty::models!(Post))
    .driver(PostgreSQL::new(url)?)
    .runtime_schema(RuntimeSchema::new("reports", rights))
    .connect()
    .await?;

// after a table was created or changed
r.refresh_tables(["sales"]).await?;
```

With a `pubsub`, `refresh_tables` tells your other instances as well. Changes that nobody told of are found within a minute.

A rule returns what the caller may read, by the names in the database. A table without a grant does not exist for the caller.

```rust,ignore
// the sales in the north, without the other columns
TableGrant::read("sales").columns(["id", "title"]).when(field("region_id").to("name").eq("north"))

// a condition that you keep in the database, where people manage the rights
let rows: Condition = serde_json::from_str(r#"{ "region_id": { "name": { "eq": "north" } } }"#)?;
TableGrant::read("sales").when(rows)
```

A condition with a mistake fails every read of its table, and a column that no longer exists is left out. Call `r.check_grant(&grant)` before you store a grant, it tells of both. rumble doesn't start when your api shows everyone the table that `stored` reads: its abilities need a `when`. If the rights are in your code, leave that argument out.

Comments in the database can give tables and columns other names and connect them, see [`RuntimeSchema`](https://docs.rs/rumble-graphql/latest/rumble/struct.RuntimeSchema.html).

The [example](https://github.com/m1212e/rumble/blob/main/example/rust/examples/runtime_tables.rs) shows how clients find the tables, and how people give each other rights. Writing to these tables through the api is not supported yet.

### Data from elsewhere

Clients can query what is in no table of yours in the same way, such as flights that another service has. Say what an entity looks like when a request names it, and read its rows yourself:

```rust,ignore
/// Only what the caller may see: the rest does not exist for them.
async fn describe(me: Arc<Me>, asked: EntityNames) -> Result<Vec<Entity>, Error> {
    let flight = Entity::new("Flight").field("number", "String").field("seats", "Int").relation("aircraft", "Aircraft");
    let aircraft = Entity::new("Aircraft").field("maker", "String");
    Ok(vec![flight, aircraft])
}

/// `r.args` has the filter, the order and the limit, `r.selection` the fields.
async fn load(r: Resolve<Me, EntityQuery>) -> Result<Raw, Error> {
    Ok(Raw(r.context.flights.search(&r.args, &r.selection).await?))
}

RuntimeSchema::new("reports", rights).entities(describe, load)
```

```graphql
{
  flight(
    where: { aircraft: { maker: { eq: "Boeing" } } }
    orderBy: { seats: desc }
    limit: 10
  ) {
    number
  }
  flightCount
}
```

There can be any number of entities, as rumble asks only for those that a request names. The [example](https://github.com/m1212e/rumble/blob/main/example/rust/examples/entities.rs) has all of it.

## Features

| Feature          | What it adds                                          |
| ---------------- | ----------------------------------------------------- |
| `ui` (default)   | GraphiQL and the API reference, compiled in (2 MB)    |
| `axum`           | A router with WebSockets                              |
| `tower`          | A `tower::Service` over plain `http` types            |
| `postgres`       | Shares changes between instances with `LISTEN/NOTIFY` |
| `redis`          | Shares changes between instances through Redis        |
| `runtime-schema` | Tables that are made while the app runs               |

REST, MCP and fuzzy search are options: `.rest(true)`, `.mcp(true)` and `.search(true)`.
