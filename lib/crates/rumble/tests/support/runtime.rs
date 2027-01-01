//! An app with a schema of tables made at runtime, whose permissions are rows of
//! a table.

// every test file uses a part of it
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rumble::change_feed::ChangeFeed;
use rumble::pubsub::PostgresPubSub;
use rumble::{Ctx, Error, McpConfig, Resolve, Rumble, RuntimeSchema, RuntimeTables, TableGrant, Toggle, async_graphql};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

use crate::support::Database;

#[derive(Debug, toasty::Model)]
#[table = "users"]
struct User {
    #[key]
    id: i32,
    name: String,
}

/// What a role may do with a table, as the app stores it.
#[derive(Debug, toasty::Model)]
#[table = "permissions"]
struct Permission {
    #[key]
    id: i32,
    report: String,
    role: String,

    /// Every column without.
    columns: Option<String>,

    /// Conditions as JSON; every row without. `$department` is the caller's.
    rows: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Me {
    pub role: &'static str,
    pub department: &'static str,
}

pub const SALES: Me = Me { role: "sales", department: "north" };
pub const LEAD: Me = Me { role: "lead", department: "south" };

pub fn me(me: Me) -> Ctx {
    Arc::new(me)
}

pub const TABLES: &str = "
    create table users (id int primary key, name text not null);
    insert into users values (1, 'Ada'), (2, 'Bob');
    create table permissions (id serial primary key, report text not null, role text not null, columns text, rows text);
    create schema reports;";

pub const SALES_REPORT: &str = "
    create table reports.sales_q1 (
        id int primary key, title text not null, net_revenue numeric, department text, author_id int references users);
    insert into reports.sales_q1 values (1, 'first', 10.50, 'north', 1), (2, 'second', 20, 'south', 2),
        (3, 'third', 30, 'north', 2);";

/// The only rule for tables made at runtime: looks the permissions up.
async fn rules(mut db: toasty::Db, me: Arc<Me>, tables: RuntimeTables) -> Result<Vec<TableGrant>, Error> {
    let of_tables = Permission::fields().report().in_list(tables.names().to_vec());
    let of_caller = Permission::fields().role().eq(me.role);
    let permissions = Permission::filter(of_tables.and(of_caller)).exec(&mut db).await?;
    permissions.iter().map(|permission| grant(permission, &me)).collect()
}

fn grant(permission: &Permission, me: &Me) -> Result<TableGrant, Error> {
    let grant = match &permission.rows {
        None => TableGrant::all(&permission.report),
        Some(rows) => {
            let rows = rows.replace("$department", me.department);
            TableGrant::rows(&permission.report, serde_json::from_str(&rows).map_err(|e| Error::new(e.to_string()))?)
        }
    };

    Ok(match &permission.columns {
        None => grant,
        Some(columns) => grant.columns(columns.split(',')),
    })
}

/// Starts an instance that looks for changes only when told, unless `change` has
/// it look by itself.
pub async fn start_with(database: &Database, change: fn(RuntimeSchema) -> RuntimeSchema) -> Rumble {
    start_following(database, change, None).await
}

pub async fn start_following(
    database: &Database,
    change: fn(RuntimeSchema) -> RuntimeSchema,
    feed: Option<ChangeFeed>,
) -> Rumble {
    let feed = feed.map_or(Toggle::from(false), Toggle::from);
    let db = toasty::Db::builder()
        .models(toasty::models!(Permission))
        .max_pool_size(4)
        .build(PostgreSQL::new(&database.url).unwrap())
        .await
        .unwrap();

    let rule = move |me: Arc<Me>, tables| rules(db.clone(), me, tables);
    let r = rumble::rumble()
        .models(toasty::models!(User))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .context(|_| async { Ok(LEAD) })
        .pubsub(PostgresPubSub::connect(&database.url).await.unwrap())
        .subscription_debounce(Duration::from_millis(10))
        .expose_errors(true)
        .api_docs(true)
        .rest(true)
        .mcp(McpConfig::default())
        .change_feed(feed)
        .runtime_schema(change(RuntimeSchema::new("reports", rule).every(None)))
        .connect()
        .await
        .unwrap();

    r.abilities::<User>().allow(["read", "create", "update", "delete"]);
    r.implement_object::<User>();
    r.implement_query::<User>();
    r.mutation_field("write").returns("JSON").resolve(|r: Resolve<Me>| async move {
        let id = |id: i32| User::filter(User::fields().id().eq(id));
        let added = r.guarded.insert(User::create().id(3).name("Cleo")).await?.map(|user| user.name);
        let renamed = r.guarded.update_one(id(3), |user| user.name("Clea")).await?.name;
        let all = r.guarded.find_many(User::all().order_by(User::fields().id().asc())).await?;
        let used = r.guarded.delete_one(id(1)).await.map(|user| user.name);
        let gone = r.guarded.delete_one(id(3)).await?.name;
        let all: Vec<_> = all.into_iter().map(|user| user.name).collect();
        let used = used.map_err(|e| e.message().to_owned());
        Ok(json!({ "added": added, "renamed": renamed, "all": all, "used": format!("{used:?}"), "gone": gone }))
    });

    r
}

pub async fn start(name: &str, sql: &str) -> (Database, Rumble) {
    let database = Database::new(&format!("runtime_{name}"), &format!("{TABLES}{sql}"));
    let r = start_with(&database, |schema| schema).await;
    r.build().unwrap();
    (database, r)
}

pub fn permit(database: &Database, report: &str, role: &str, columns: Option<&str>, rows: Option<&str>) {
    let text = |text: Option<&str>| text.map_or("null".to_owned(), |text| format!("'{text}'"));
    database.sql(&format!(
        "insert into permissions (report, role, columns, rows)
         values ('{report}', '{role}', {}, {})",
        text(columns),
        text(rows)
    ));
}

pub async fn error(r: &Rumble, context: Ctx, document: &str) -> String {
    let res = r.execute(r.session(context), document).await;
    assert!(!res.errors.is_empty(), "{document}: {:?}", res.data);
    res.errors[0].message.clone()
}

pub async fn call(app: &axum::Router, method: &str, path: &str, body: Json) -> (u16, Json) {
    use tower::ServiceExt;

    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(axum::body::Body::from(if body.is_null() { String::new() } else { body.to_string() }))
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into()))
}

pub type Events = futures_util::stream::BoxStream<'static, async_graphql::Response>;

pub async fn next(events: &mut Events) -> Option<async_graphql::Response> {
    tokio::time::timeout(Duration::from_secs(3), events.next()).await.ok().flatten()
}

pub fn rows(response: Option<async_graphql::Response>) -> Json {
    let response = response.expect("an event");
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    response.data.into_json().unwrap()
}
