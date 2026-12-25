# rumble in Rust: an example

A small blog API with users, posts and comments, served over GraphQL, REST and
MCP. It needs a Postgres database, by default the one of this repository:

```sh
bun run dev:docker                 # or set DATABASE_URL to a database of yours
cargo run -p rumble-example
```

The first run creates and fills three tables (`rust_example_…`). Then open
GraphiQL at <http://localhost:3000/graphql> or the REST docs at
<http://localhost:3000/api>.

The header `x-user-id` says who is calling: `1` is Ada, `2` is Bob, without it
you are not signed in. Try this as different callers:

```graphql
{
  posts {
    title
    published
    author {
      name
      email
    }
    comments {
      text
    }
  }
}
```

Only Ada sees her draft, and everyone sees only their own email address.

| File                   | What it shows                                                    |
| ---------------------- | ---------------------------------------------------------------- |
| `src/main.rs`          | Setting up rumble and serving it with axum                       |
| `src/models.rs`        | The tables as Toasty models                                      |
| `src/context.rs`       | Finding out who is calling                                       |
| `src/abilities.rs`     | Rules for rows, columns and relations, and filters in Rust       |
| `src/objects.rs`       | Exposing models, with a field of your own                        |
| `src/queries.rs`       | Generated queries, your own queries, your own output types       |
| `src/mutations.rs`     | Writes through the caller's abilities, transactions, MCP tools   |
| `src/subscriptions.rs` | Streaming your own events                                        |
| `src/database.rs`      | The example's tables and rows; your project would use migrations |
