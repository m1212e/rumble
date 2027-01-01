//! Tables that are made, changed and dropped while the app runs, with their
//! permissions in a table of the app. Against Postgres: DATABASE_URL or the
//! local dev database.

mod support;

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rumble::change_feed::ChangeFeed;
use rumble::pubsub::PostgresPubSub;
use rumble::{Access, Ctx, Error, Grant, McpConfig, Resolve, Rumble, RuntimeSchema, Toggle};
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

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
    action: String,

    /// Every column without.
    columns: Option<String>,

    /// Conditions as JSON; every row without. `$department` is the caller's.
    rows: Option<String>,
}

#[derive(Clone, Debug)]
struct Me {
    role: &'static str,
    department: &'static str,
}

const SALES: Me = Me { role: "sales", department: "north" };
const LEAD: Me = Me { role: "lead", department: "south" };

fn me(me: Me) -> Ctx {
    Arc::new(me)
}

const TABLES: &str = "
    create table users (id int primary key, name text not null);
    insert into users values (1, 'Ada'), (2, 'Bob');
    create table permissions (id serial primary key, report text not null, role text not null, action text not null,
        columns text, rows text);
    create schema reports;";

const SALES_REPORT: &str = "
    create table reports.sales_q1 (
        id int primary key, title text not null, net_revenue numeric, department text, author_id int references users);
    insert into reports.sales_q1 values (1, 'first', 10.50, 'north', 1), (2, 'second', 20, 'south', 2),
        (3, 'third', 30, 'north', 2);";

/// The only rule for tables made at runtime: looks the permissions up.
async fn rules(db: toasty::Db, me: Arc<Me>, access: Access) -> Result<Vec<Grant>, Error> {
    let mut db = db;
    let of_table = Permission::fields().report().eq(access.table());
    let of_caller = Permission::fields().role().eq(me.role).and(Permission::fields().action().eq(access.action()));
    let permissions = Permission::filter(of_table.and(of_caller)).exec(&mut db).await?;
    permissions.iter().map(|permission| grant(permission, &me, &access)).collect()
}

fn grant(permission: &Permission, me: &Me, access: &Access) -> Result<Grant, Error> {
    let grant = match &permission.rows {
        None => access.all(),
        Some(rows) => {
            let rows = rows.replace("$department", me.department);
            access.rows(&serde_json::from_str(&rows).map_err(|e| Error::new(e.to_string()))?)?
        }
    };

    match &permission.columns {
        None => Ok(grant),
        Some(columns) => access.columns(grant, columns.split(',')),
    }
}

async fn start_with(database: &Database, schema: RuntimeSchema) -> Rumble {
    start_following(database, schema, None).await
}

async fn start_following(database: &Database, schema: RuntimeSchema, feed: Option<ChangeFeed>) -> Rumble {
    let feed = feed.map_or(Toggle::from(false), Toggle::from);
    let db = toasty::Db::builder()
        .models(toasty::models!(Permission))
        .max_pool_size(4)
        .build(PostgreSQL::new(&database.url).unwrap())
        .await
        .unwrap();

    rumble::rumble()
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
        .runtime_schema(schema.rules(move |me: Arc<Me>, access| rules(db.clone(), me, access)))
        .configure(|r| {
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
        })
        .connect()
        .await
        .unwrap()
}

/// An instance that looks for changes only when told.
async fn start(name: &str, sql: &str) -> (Database, Rumble) {
    let database = Database::new(&format!("runtime_{name}"), &format!("{TABLES}{sql}"));
    let r = start_with(&database, RuntimeSchema::new("reports").every(None)).await;
    (database, r)
}

fn permit(database: &Database, report: &str, role: &str, columns: Option<&str>, rows: Option<&str>) {
    let text = |text: Option<&str>| text.map_or("null".to_owned(), |text| format!("'{text}'"));
    database.sql(&format!(
        "insert into permissions (report, role, action, columns, rows)
         values ('{report}', '{role}', 'read', {}, {})",
        text(columns),
        text(rows)
    ));
}

async fn error(r: &Rumble, context: Ctx, document: &str) -> String {
    let res = r.execute(r.session(context), document).await;
    assert!(!res.errors.is_empty(), "{document}: {:?}", res.data);
    res.errors[0].message.clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_made_while_it_runs() {
    let (database, r) = start("made", "").await;
    error(&r, me(LEAD), "{ salesQ1 { id } }").await;

    database.sql(SALES_REPORT);
    permit(&database, "sales_q1", "lead", None, None);
    assert!(r.refresh_schema().await.unwrap().changed);
    assert!(!r.refresh_schema().await.unwrap().changed, "nothing changed since");

    let found = data(
        &r,
        me(LEAD),
        r#"{
            salesQ1(where: { netRevenue: { gte: "20" } }, orderBy: { netRevenue: desc }) { id netRevenue author { name } }
            salesQ1ByKey(id: 1) { title }
            salesQ1Count
            users(orderBy: { id: asc }) { name salesQ1(orderBy: { id: asc }) { id } }
        }"#,
    )
    .await;

    assert_eq!(
        found,
        json!({
            "salesQ1": [
                { "id": "3", "netRevenue": "30", "author": { "name": "Bob" } },
                { "id": "2", "netRevenue": "20", "author": { "name": "Bob" } },
            ],
            "salesQ1ByKey": { "title": "first" },
            "salesQ1Count": 3,
            "users": [
                { "name": "Ada", "salesQ1": [{ "id": "1" }] },
                { "name": "Bob", "salesQ1": [{ "id": "2" }, { "id": "3" }] },
            ],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn columns_and_tables_change() {
    let (database, r) = start("change", SALES_REPORT).await;
    permit(&database, "sales_q1", "lead", None, None);
    data(&r, me(LEAD), "{ salesQ1 { title } }").await;

    database.sql("alter table reports.sales_q1 add column note text default 'new'");
    r.refresh_schema().await.unwrap();
    assert_eq!(data(&r, me(LEAD), "{ salesQ1ByKey(id: 1) { note } }").await["salesQ1ByKey"]["note"], "new");

    database.sql("alter table reports.sales_q1 rename column title to headline");
    // until it is noticed, the old field is there and fails
    let message = error(&r, me(LEAD), "{ salesQ1 { title } }").await;
    assert!(message.contains("title"), "{message}");
    r.refresh_schema().await.unwrap();
    assert_eq!(data(&r, me(LEAD), "{ salesQ1ByKey(id: 1) { headline } }").await["salesQ1ByKey"]["headline"], "first");
    error(&r, me(LEAD), "{ salesQ1 { title } }").await;

    database.sql("alter table reports.sales_q1 drop column note");
    r.refresh_schema().await.unwrap();
    error(&r, me(LEAD), "{ salesQ1 { note } }").await;

    database.sql("drop table reports.sales_q1");
    r.refresh_schema().await.unwrap();
    error(&r, me(LEAD), "{ salesQ1 { headline } }").await;
    data(&r, me(LEAD), "{ users { name } }").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permissions_are_data() {
    let (database, r) = start("permissions", SALES_REPORT).await;
    let all = "{ salesQ1(orderBy: { id: asc }) { id title netRevenue } }";

    // nobody gets any row without a permission
    assert_eq!(data(&r, me(LEAD), all).await, json!({ "salesQ1": [] }));

    // sales sees the revenue of its own department, and every title
    permit(
        &database,
        "sales_q1",
        "sales",
        Some("id,title,net_revenue"),
        Some(r#"{"department":{"eq":"$department"}}"#),
    );
    permit(&database, "sales_q1", "sales", Some("id,title"), None);
    permit(&database, "sales_q1", "lead", None, None);

    let res = data(&r, me(SALES), all).await;
    assert_eq!(
        res["salesQ1"],
        json!([
            { "id": "1", "title": "first", "netRevenue": "10.50" },
            { "id": "2", "title": "second", "netRevenue": null },
            { "id": "3", "title": "third", "netRevenue": "30" },
        ])
    );
    assert_eq!(data(&r, me(LEAD), all).await["salesQ1"][1]["netRevenue"], "20");

    // a hidden value can't be found by filtering either
    let guess = r#"{ salesQ1(where: { netRevenue: { eq: "20" } }) { id } }"#;
    assert_eq!(data(&r, me(SALES), guess).await, json!({ "salesQ1": [] }));

    // over a relation as well
    let over = "{ users(orderBy: { id: asc }) { salesQ1(orderBy: { id: asc }) { id netRevenue } } }";
    let res = data(&r, me(SALES), over).await;
    assert_eq!(res["users"][1]["salesQ1"][0]["netRevenue"], Json::Null, "{res}");

    // taken away: holds for the next request, nothing is built again
    database.sql("delete from permissions where role = 'sales'");
    assert_eq!(data(&r, me(SALES), all).await, json!({ "salesQ1": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_permission_fails_closed() {
    let (database, r) = start("broken", SALES_REPORT).await;
    permit(&database, "sales_q1", "sales", None, Some(r#"{"department":{"eq":"$department"}}"#));
    assert_eq!(data(&r, me(SALES), "{ salesQ1 { id } }").await["salesQ1"].as_array().unwrap().len(), 2);

    database.sql("alter table reports.sales_q1 drop column department");
    r.refresh_schema().await.unwrap();
    let message = error(&r, me(SALES), "{ salesQ1 { id } }").await;
    assert!(message.contains("unknown column \"department\""), "{message}");

    for rows in [
        "{}",
        r#"{"title":{}}"#,
        r#"{"OR":[]}"#,
        r#"{"AND":[]}"#,
        r#"{"OR":[{}]}"#,
        r#"{"title":null}"#,
        "[]",
        r#"{"id":{"eq":"x"}}"#,
    ] {
        database.sql("delete from permissions");
        permit(&database, "sales_q1", "sales", None, Some(rows));
        let res = r.execute(r.session(me(SALES)), "{ salesQ1 { id } }").await;
        assert!(res.errors.first().is_some_and(|e| e.message.contains("sales_q1")), "{rows}: {res:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tables_it_cannot_serve_are_left_out() {
    let (database, r) = start("skipped", "").await;
    database.sql(
        r#"create table reports.no_key (a int);
           create table reports.odd (id int primary key, area point);
           create table reports."Umsatz (€)" (id int primary key);
           create table reports.odd_column (id int primary key, "Umsatz in €" int);
           create table reports.twice (id int primary key, a_b int, "aB" int);
           create table reports.users (id int primary key);
           create table reports.fine (id int primary key);"#,
    );

    let refreshed = r.refresh_schema().await.unwrap();
    assert!(refreshed.changed);
    assert_eq!(refreshed.skipped.len(), 6, "{:#?}", refreshed.skipped);
    println!("{:#?}", refreshed.skipped);
    assert!(r.sdl_with(["fine"]).await.unwrap().contains("type Fine"));
}

#[tokio::test(flavor = "multi_thread")]
async fn every_type_is_read_and_filtered() {
    let (database, r) = start(
        "types",
        "create type reports.mood as enum ('good', 'bad');
         create domain reports.short as text;
         create table reports.kinds (id uuid primary key, t text, v varchar(20), i int, s smallint, b bigint, r real,
            d double precision, f boolean, n numeric(30, 4), at timestamptz, local timestamp, day date, doc jsonb,
            j json, tags text[], days date[], mood reports.mood, short reports.short, ids uuid[]);
         insert into reports.kinds values ('00000000-0000-0000-0000-000000000001', 'a', 'b', 1, 2, 9007199254740993,
            1.5, 2.5, true, 12345678901234567890.1234, '2026-01-02T03:04:05.123456Z', '2026-01-02T03:04:05',
            '2026-01-02', '{\"a\": [1]}', '{\"b\": 2}', '{x,y}', '{2026-01-01}', 'good', 'kurz',
            '{00000000-0000-0000-0000-000000000002}');
         insert into reports.kinds (id) values ('00000000-0000-0000-0000-000000000009');",
    )
    .await;

    permit(&database, "kinds", "lead", None, None);
    let fields = "id t v i s b r d f n at local day doc j tags days mood short ids";
    let filter = r#"where: { id: { eq: "00000000-0000-0000-0000-000000000001" }, n: { gt: "12345678901234567890" },
        at: { gte: "2026-01-02T00:00:00Z" }, local: { lt: "2026-01-03T00:00:00Z" }, day: { eq: "2026-01-02" }, mood: { eq: good },
        b: { eq: "9007199254740993" }, short: { like: "ku%" } }, orderBy: { at: desc, n: asc, day: asc }"#;
    let res = data(&r, me(LEAD), &format!("{{ kinds({filter}) {{ {fields} }} }}")).await;
    assert_eq!(
        res["kinds"],
        json!([{
            "id": "00000000-0000-0000-0000-000000000001", "t": "a", "v": "b", "i": 1, "s": 2, "b": "9007199254740993",
            "r": 1.5, "d": 2.5, "f": true, "n": "12345678901234567890.1234", "at": "2026-01-02T03:04:05.123Z",
            "local": "2026-01-02T03:04:05.000Z", "day": "2026-01-02", "doc": { "a": [1] }, "j": { "b": 2 },
            "tags": ["x", "y"], "days": ["2026-01-01"], "mood": "good", "short": "kurz",
            "ids": ["00000000-0000-0000-0000-000000000002"],
        }])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_and_mcp_follow() {
    let (database, r) = start("transports", "").await;
    let app = rumble::axum::router(r.clone());
    database.sql(SALES_REPORT);
    permit(&database, "sales_q1", "lead", Some("id,title"), Some(r#"{"id":{"lte":2}}"#));
    r.refresh_schema().await.unwrap();

    let (status, body) = call(&app, "GET", "/api/salesQ1", Json::Null).await;
    println!("REST {status}: {body}");
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 2);
    assert_eq!(body[0]["netRevenue"], Json::Null);

    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (status, body) = call(&app, "POST", "/mcp?tables=salesQ1", list).await;
    assert_eq!(status, 200, "{body}");
    let names: Vec<&str> =
        body["result"]["tools"].as_array().unwrap().iter().filter_map(|tool| tool["name"].as_str()).collect();
    println!("MCP {names:?}");
    assert!(names.contains(&"salesQ1"));

    let run =
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "salesQ1", "arguments": {} } });
    let (_, body) = call(&app, "POST", "/mcp", run).await;
    let text = body.to_string();
    assert!(text.contains("second") && !text.contains("third") && !text.contains("10.50"), "{text}");
}

async fn call(app: &axum::Router, method: &str, path: &str, body: Json) -> (u16, Json) {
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

type Events = futures_util::stream::BoxStream<'static, async_graphql::Response>;
use rumble::async_graphql;

async fn next(events: &mut Events) -> Option<async_graphql::Response> {
    tokio::time::timeout(Duration::from_secs(3), events.next()).await.ok().flatten()
}

fn rows(response: Option<async_graphql::Response>) -> Json {
    let response = response.expect("an event");
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    response.data.into_json().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_over_a_swap() {
    let (database, r) = start("live", SALES_REPORT).await;
    permit(&database, "sales_q1", "lead", None, None);
    permit(&database, "sales_q1", "sales", None, Some(r#"{"department":{"eq":"$department"}}"#));
    let mut old = r.execute_stream(r.session(me(SALES)), "subscription { salesQ1(orderBy: { id: asc }) { id title } }");
    assert_eq!(rows(next(&mut old).await)["salesQ1"].as_array().unwrap().len(), 2);

    // another table comes: the old subscription goes on and hears of changes
    database.sql("create table reports.other (id int primary key)");
    r.refresh_schema().await.unwrap();
    database.sql("update reports.sales_q1 set title = 'changed' where id = 1");
    r.updated("sales_q1", [1]);
    assert_eq!(rows(next(&mut old).await)["salesQ1"][0]["title"], "changed");

    // and what another instance changes
    let second = start_with(&database, RuntimeSchema::new("reports").every(None)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    database.sql("update reports.sales_q1 set title = 'elsewhere' where id = 1");
    second.updated("sales_q1", [1]);
    assert_eq!(rows(next(&mut old).await)["salesQ1"][0]["title"], "elsewhere");

    // a right taken away holds at the next change, on both instances at once
    database.sql("delete from permissions where role = 'sales'");
    assert_eq!(data(&second, me(SALES), "{ salesQ1 { id } }").await, json!({ "salesQ1": [] }));
    second.updated("sales_q1", [1]);
    assert_eq!(rows(next(&mut old).await), json!({ "salesQ1": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_whose_table_changes() {
    let (database, r) = start("live_change", SALES_REPORT).await;
    permit(&database, "sales_q1", "lead", None, None);
    let mut old = r.execute_stream(r.session(me(LEAD)), "subscription { salesQ1 { id title } }");
    rows(next(&mut old).await);

    database.sql("alter table reports.sales_q1 rename column title to headline");
    r.refresh_schema().await.unwrap();
    r.updated("sales_q1", [1]);
    let last = next(&mut old).await.unwrap();
    let code = last.errors[0].extensions.as_ref().and_then(|e| e.get("code")).cloned();
    assert_eq!(code, Some("SCHEMA_CHANGED".into()), "{last:?}");
    assert!(old.next().await.is_none());
    // subscribed again, it has the new columns
    let mut new = r.execute_stream(r.session(me(LEAD)), "subscription { salesQ1 { id headline } }");
    rows(next(&mut new).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn noticed_by_itself() {
    let database = Database::new("runtime_notice", TABLES);
    permit(&database, "sales_q1", "lead", None, None);
    let polled = start_with(&database, RuntimeSchema::new("reports").every(Duration::from_millis(100))).await;
    let told = start_with(&database, RuntimeSchema::new("reports").every(None).listen(&database.url)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let start = std::time::Instant::now();
    database.sql(&format!("begin; {SALES_REPORT} notify rumble_schema, 'sales_q1'; commit;"));
    for (name, r) in [("told", &told), ("polled", &polled)] {
        while !r.sdl_with(["salesQ1"]).await.unwrap().contains("SalesQ1") {
            assert!(start.elapsed() < Duration::from_secs(5), "{name}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        println!("{name}: {:?}", start.elapsed());
        assert_eq!(data(r, me(LEAD), "{ salesQ1Count }").await["salesQ1Count"], 3);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_run_while_tables_change() {
    let (database, r) = start("load", SALES_REPORT).await;
    permit(&database, "sales_q1", "lead", None, None);
    let connections = || database.sql("select count(*) from pg_stat_activity where datname = current_database()");
    data(&r, me(LEAD), "{ salesQ1 { id } }").await;
    println!("connections before: {}", connections());

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = rumble::axum::router(r.clone());
    let workers: Vec<_> = (0..8)
        .map(|i| {
            let (r, stop, app) = (r.clone(), stop.clone(), app.clone());
            tokio::spawn(async move {
                let mut done = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let query = "{ salesQ1 { id author { name } } users { salesQ1 { id } } }";
                    let found = match i % 2 {
                        0 => data(&r, me(LEAD), query).await,
                        _ => call(&app, "POST", "/graphql", json!({ "query": query })).await.1["data"].clone(),
                    };

                    assert_eq!(found["salesQ1"].as_array().unwrap().len(), 3);
                    done += 1;
                }

                done
            })
        })
        .collect();

    let mut most = 0;
    for i in 0..50 {
        database.sql(&format!("create table reports.extra_{i} (id int primary key)"));
        assert!(r.refresh_schema().await.unwrap().changed);
        most = most.max(connections().parse::<i32>().unwrap());
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut done = 0;
    for worker in workers {
        done += worker.await.unwrap();
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    println!("{done} requests during 50 changes; most connections: {most}, after: {}", connections());
}

/// A derived model has a field more than its struct once a table references it.
#[tokio::test(flavor = "multi_thread")]
async fn a_referenced_model_is_still_written() {
    let (_database, r) = start("written", SALES_REPORT).await;
    let wrote = data(&r, me(LEAD), "mutation { write }").await;
    println!("{wrote}");
    assert_eq!(wrote["write"]["all"], json!(["Ada", "Bob", "Clea"]));
    assert_eq!(wrote["write"]["gone"], "Clea");
}

/// Rows written past rumble, as an import does.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_follows_new_tables() {
    let database = Database::new("runtime_feed", TABLES);
    let feed = ChangeFeed { slot: "rumble_runtime_feed".into(), interval: Duration::from_millis(20), schema: None };
    let r = start_following(&database, RuntimeSchema::new("reports").every(None), Some(feed)).await;
    permit(&database, "sales_q1", "lead", None, None);
    tokio::time::sleep(Duration::from_millis(200)).await;

    database.sql(SALES_REPORT);
    r.refresh_schema().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut events = r.execute_stream(r.session(me(LEAD)), "subscription { salesQ1(where: { id: { eq: 9 } }) { id } }");
    assert_eq!(rows(next(&mut events).await), json!({ "salesQ1": [] }));
    database.sql("insert into reports.sales_q1 (id, title) values (9, 'imported')");
    assert_eq!(rows(next(&mut events).await), json!({ "salesQ1": [{ "id": "9" }] }));

    drop((events, r));
    tokio::time::sleep(Duration::from_millis(100)).await;
    database.sql("select pg_drop_replication_slot('rumble_runtime_feed')");
}

/// A socket that was open before finds new tables.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_socket() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    let (database, r) = start("socket", "").await;
    permit(&database, "sales_q1", "lead", None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/graphql", listener.local_addr().unwrap());
    let app = rumble::axum::router(r.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert("sec-websocket-protocol", "graphql-transport-ws".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket.send(Message::text(r#"{"type":"connection_init"}"#)).await.unwrap();
    socket.next().await.unwrap().unwrap();

    database.sql(SALES_REPORT);
    r.refresh_schema().await.unwrap();
    let ask = r#"{"type":"subscribe","id":"1","payload":{"query":"{ salesQ1Count }"}}"#;
    socket.send(Message::text(ask)).await.unwrap();
    let answer = socket.next().await.unwrap().unwrap().to_string();
    assert!(answer.contains(r#""salesQ1Count":3"#), "{answer}");
}

/// Tables that are only reached by a field of another one.
#[tokio::test(flavor = "multi_thread")]
async fn tables_over_relations_and_filters() {
    let (database, r) = start(
        "slices",
        "create table reports.countries (id int primary key, name text);
         create table reports.regions (id int primary key, name text, country_id int references reports.countries);
         create table reports.sales (id int primary key, region_id int references reports.regions,
            other_id int references reports.regions);
         insert into reports.countries values (1, 'DE'), (2, 'FR');
         insert into reports.regions values (1, 'north', 1), (2, 'south', 2);
         insert into reports.sales values (1, 1, 2), (2, 2, 1);",
    )
    .await;

    for table in ["countries", "regions", "sales"] {
        permit(&database, table, "lead", None, None);
    }

    let found = data(&r, me(LEAD), "{ sales(orderBy: { id: asc }) { id region { country { name } } } }").await;
    assert_eq!(found["sales"][1]["region"]["country"]["name"], "FR");
    let french = r#"{ sales(where: { region: { country: { name: { eq: "FR" } } } }) { id } }"#;
    assert_eq!(data(&r, me(LEAD), french).await, json!({ "sales": [{ "id": "2" }] }));
    let back = "{ regionsByKey(id: 1) { salesByRegion { id } sales { id } } }";
    assert_eq!(
        data(&r, me(LEAD), back).await,
        json!({ "regionsByKey": { "salesByRegion": [{ "id": "1" }], "sales": [{ "id": "2" }] } })
    );

    // in the variables only
    let filter = json!({ "where": { "region": { "country": { "name": { "eq": "FR" } } } } });
    let request =
        async_graphql::Request::new("query ($where: SalesWhereInputArgument) { sales(where: $where) { id } }")
            .variables(async_graphql::Variables::from_json(filter));
    let response = r.execute(r.session(me(LEAD)), request).await;
    assert_eq!(rows(Some(response)), json!({ "sales": [{ "id": "2" }] }));

    // a permission means the same in every small API
    database.sql("delete from permissions where report = 'regions'");
    assert_eq!(data(&r, me(LEAD), "{ sales { region { name } } }").await["sales"][0]["region"], Json::Null);
    assert_eq!(data(&r, me(LEAD), "{ regions { name } countries { id } }").await["regions"], json!([]));
}

/// A change only reaches the subscriptions that read the table.
#[tokio::test(flavor = "multi_thread")]
async fn other_subscriptions_go_on() {
    let sql =
        (0..40).map(|i| format!("create table reports.r{i} (id int primary key, name text);")).collect::<String>();
    let database = Database::new("runtime_others", &format!("{TABLES}{sql}"));
    // most are not kept, and their subscriptions have to go on and to end as well
    let r = start_with(&database, RuntimeSchema::new("reports").every(None).keep(5)).await;
    let mut events = Vec::new();
    for i in 0..40 {
        permit(&database, &format!("r{i}"), "lead", None, None);
        let ask = format!("subscription {{ r{i} {{ id }} }}");
        let mut of_table = r.execute_stream(r.session(me(LEAD)), ask);
        rows(next(&mut of_table).await);
        events.push(of_table);
    }

    assert_eq!(r.runtime_tables(), (40, 5));
    database.sql("alter table reports.r3 add column more int; insert into reports.r7 values (1, 'x')");
    assert!(r.refresh_tables(["r3"]).await.unwrap().changed);
    r.inserted("r7", [1]);
    assert!(!next(&mut events[3]).await.unwrap().errors.is_empty());
    assert!(events[3].next().await.is_none());
    assert_eq!(rows(next(&mut events[7]).await), json!({ "r7": [{ "id": "1" }] }));
    for i in [0, 4, 39] {
        assert!(tokio::time::timeout(Duration::from_millis(50), events[i].next()).await.is_err(), "{i} got something");
    }
}

/// How a client learns which tables there are and what is in them.
#[tokio::test(flavor = "multi_thread")]
async fn clients_learn_of_the_tables() {
    let (database, r) = start("lookup", SALES_REPORT).await;
    database
        .sql("create table reports.sales_q2 (id int primary key); create table reports.secret (id int primary key)");
    r.refresh_schema().await.unwrap();
    permit(&database, "sales_q1", "sales", Some("id,title"), Some(r#"{"department":{"eq":"$department"}}"#));
    permit(&database, "sales_q2", "sales", None, None);

    let page = |args: &str| format!("{{ runtimeTables{args} }}");
    let all = data(&r, me(SALES), &page("")).await;
    assert_eq!(all["runtimeTables"], json!({ "names": ["salesQ1", "salesQ2"], "next": null }));
    let first = data(&r, me(SALES), &page(r#"(search: "sales", limit: 1)"#)).await;
    assert_eq!(first["runtimeTables"], json!({ "names": ["salesQ1"], "next": "salesQ1" }));
    let second = data(&r, me(SALES), &page(r#"(search: "sales", limit: 1, after: "salesQ1")"#)).await;
    assert_eq!(second["runtimeTables"]["names"], json!(["salesQ2"]));

    // neither secret tables nor hidden columns
    let describe = r#"{ describeRuntimeTables(names: ["salesQ1", "secret", "nothing"]) }"#;
    let described = data(&r, me(SALES), describe).await["describeRuntimeTables"].clone();
    println!("{described:#}");
    assert_eq!(described.as_array().unwrap().len(), 1);
    assert_eq!(described[0]["fields"].as_array().unwrap().len(), 2);

    let read = r#"{ readRuntimeTable(name: "salesQ1", arguments: { where: { title: { like: "th%" } } }) }"#;
    let found = data(&r, me(SALES), read).await["readRuntimeTable"].clone();
    assert_eq!(found[0]["title"], "third", "{found}");
    assert_eq!(found.as_array().unwrap().len(), 1);
    error(&r, me(SALES), r#"{ readRuntimeTable(name: "nothing") }"#).await;
}

/// The tables in the address are in the schema that tools load.
#[tokio::test(flavor = "multi_thread")]
async fn a_schema_with_the_tables_asked_for() {
    let (database, r) = start("docs", SALES_REPORT).await;
    permit(&database, "sales_q1", "lead", None, None);
    let app = rumble::axum::router(r.clone());
    let types = json!({ "query": "{ __schema { types { name } } }" });
    for (path, has) in [("/graphql", false), ("/graphql?tables=salesQ1", true)] {
        let (_, body) = call(&app, "POST", path, types.clone()).await;
        assert_eq!(body.to_string().contains("\"SalesQ1\""), has, "{path}: {body}");
    }

    for (path, has) in [("/api/openapi.json", false), ("/api/openapi.json?tables=salesQ1", true)] {
        let (_, body) = call(&app, "GET", path, Json::Null).await;
        assert_eq!(body["paths"].to_string().contains("/salesQ1"), has, "{path}");
    }

    let ask = |name: &str, arguments: Json| json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": name, "arguments": arguments } });
    for (tool, arguments, expected) in [
        ("runtimeTables", json!({ "search": "sales" }), "salesQ1"),
        ("describeRuntimeTables", json!({ "names": ["salesQ1"] }), "netRevenue"),
        ("readRuntimeTable", json!({ "name": "salesQ1", "arguments": { "limit": 1 } }), "first"),
    ] {
        let (_, body) = call(&app, "POST", "/mcp", ask(tool, arguments)).await;
        assert!(body["result"]["isError"] != true && body.to_string().contains(expected), "{tool}: {body}");
    }
}
