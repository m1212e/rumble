//! Tables that are made while the app runs, and permissions that are rows.
//! PROTOTYPE, needs the feature `runtime-schema`.
//!
//! Start it with `cargo run -p rumble-example --example runtime_tables`, then
//! make a table in another terminal (`psql $DATABASE_URL`):
//!
//! ```sql
//! begin;
//! create table reports.sales (id int primary key, title text, region text, author_id int references app_users);
//! insert into reports.sales values (1, 'Q1', 'north', 1), (2, 'Q1', 'south', 1);
//! notify rumble_schema, 'sales';
//! commit;
//! ```
//!
//! It is in the API now, but nobody may read it until a row says so:
//!
//! ```sql
//! insert into report_permissions (report, role, columns, rows)
//!   values ('sales', 'north', '{id,title,author_id}', '{"region": {"eq": "north"}}');
//! ```
//!
//! ```sh
//! curl localhost:3000/graphql -H 'content-type: application/json' -H 'x-role: north' \
//!   -d '{"query": "{ sales(orderBy: { id: asc }) { id title author { name } } }"}'
//! ```
//!
//! There may be a hundred thousand of them, so no schema lists them all. Clients
//! search with `{ runtimeTables(search: "sal") }`, and tools load the schema with
//! the tables they need: GraphiQL from <http://localhost:3000/graphql?tables=sales>,
//! a code generator from the same address.

use std::sync::Arc;

use rumble::{Access, Error, Grant, RequestHead, RuntimeSchema};
use toasty::Db;
use toasty_driver_postgresql::PostgreSQL;

type AnyError = Box<dyn std::error::Error + Send + Sync>;

const TABLES: &str = r#"
do $$ begin
    create table if not exists app_users (id int primary key, name text not null);
    insert into app_users values (1, 'Ada') on conflict do nothing;
    create table if not exists report_permissions (
        id serial primary key, report text not null, role text not null, columns text[] not null, rows text not null);
    create schema if not exists reports;
end $$"#;

/// A model as in every app: its table comes from a migration.
#[derive(Debug, toasty::Model)]
#[table = "app_users"]
struct User {
    #[key]
    id: i32,
    name: String,
}

/// Lets a role read some columns and rows of a report. This table is not in
/// the API: whoever can write it can read everything.
#[derive(Debug, toasty::Model)]
#[table = "report_permissions"]
struct Permission {
    #[key]
    id: i32,
    report: String,
    role: String,
    columns: Vec<String>,

    /// A filter in the form clients write it in `where`.
    rows: String,
}

struct Caller {
    role: String,
}

/// A real server would check a session or a token here.
async fn caller(request: RequestHead) -> Result<Caller, Error> {
    let role = request.headers.get("x-role").and_then(|role| role.to_str().ok());
    Ok(Caller { role: role.unwrap_or("nobody").to_owned() })
}

/// Asked at every request for each of the runtime tables it reads, so a new
/// permission counts at once. No permission, no access.
async fn permissions(mut db: Db, caller: Arc<Caller>, access: Access) -> Result<Vec<Grant>, Error> {
    // these permissions are only about reading
    if access.action() != "read" {
        return Ok(Vec::new());
    }

    let of_report = Permission::fields().report().eq(access.table());
    let of_role = Permission::fields().role().eq(&caller.role);
    let found = Permission::filter(of_report.and(of_role)).exec(&mut db).await?;
    found.iter().map(|permission| grant(permission, &access)).collect()
}

/// An error if the permission names a column that is gone.
fn grant(permission: &Permission, access: &Access) -> Result<Grant, Error> {
    let rows = serde_json::from_str(&permission.rows).map_err(|e| Error::new(e.to_string()))?;
    access.columns(access.rows(&rows)?, permission.columns.iter().map(String::as_str))
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    let mut db = Db::builder().models(toasty::models!(Permission)).build(PostgreSQL::new(url.as_str())?).await?;
    toasty::sql::statement(TABLES).exec(&mut db).await?;

    // looks at a table at once after `notify rumble_schema, 'a_table'`, and at all every minute
    let reports = RuntimeSchema::new("reports")
        .listen(&url)
        .rules(move |caller: Arc<Caller>, access| permissions(db.clone(), caller, access));

    let rumble = rumble::rumble()
        .models(toasty::models!(User))
        .driver(PostgreSQL::new(url.as_str())?)
        .context(caller)
        .rest(true)
        .mcp(true)
        .api_docs(true)
        .runtime_schema(reports)
        // what the app defines itself. It runs again for each of the small APIs
        .configure(|r| {
            r.abilities::<User>().allow("read");
            r.implement_object::<User>();
            r.implement_query::<User>();
        })
        .connect()
        .await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("GraphiQL: http://localhost:3000/graphql");
    axum::serve(listener, rumble::axum::router(rumble)).await?;
    Ok(())
}
