//! Who may read tables made at runtime, and who learns of them: every way in
//! shows what the rule grants and nothing else. Against Postgres: DATABASE_URL or
//! the local dev database.

#[path = "support/runtime.rs"]
mod runtime;
mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumble::{Rumble, RuntimeSchema, RuntimeTables, TableGrant, async_graphql};
use runtime::{LEAD, Me, SALES, TABLES, call, error, me, next, permit, rows, start};
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

/// Sales over a region in a country, and something nobody may know of.
const REPORTS: &str = "
    create type reports.mood as enum ('good', 'bad');
    create type reports.verdict as enum ('guilty', 'free');
    create table reports.countries (id int primary key, code text, verdict reports.verdict);
    create table reports.regions (id int primary key, name text, country_id int references reports.countries);
    create table reports.sales (id int primary key, title text, salary int, mood reports.mood,
        region_id int references reports.regions, author_id int references users);
    create table reports.secret (id int primary key, sale_id int references reports.sales);
    insert into reports.countries values (1, 'DE'), (2, 'FR');
    insert into reports.regions values (1, 'north', 1), (2, 'south', 2);
    insert into reports.sales values (1, 'first', 100, 'good', 1, 1), (2, 'second', 200, 'bad', 2, 2),
        (3, 'third', 300, 'bad', null, 2);";

const INTROSPECTION: &str = "{ __schema { types { name fields { name } inputFields { name } enumValues { name } } } }";

async fn schema_of(app: &axum::Router, tables: &str) -> String {
    call(app, "POST", &format!("/graphql?tables={tables}"), json!({ "query": INTROSPECTION })).await.1.to_string()
}

/// The app answers over HTTP as a lead, always.
#[tokio::test(flavor = "multi_thread")]
async fn schemas_show_what_the_caller_may_read() {
    let (database, r) = start("views", REPORTS).await;
    let app = rumble::axum::router(r.clone());
    let all = "sales,regions,countries,secret,nothing";
    let base = schema_of(&app, "").await;
    assert_eq!(schema_of(&app, all).await, base, "nothing is readable, and nothing tells of it");

    permit(
        &database,
        "sales",
        "lead",
        Some("title,region_id"),
        Some(r#"{"region_id":{"country_id":{"code":{"eq":"DE"}}}}"#),
    );
    permit(&database, "regions", "lead", Some("name"), None);
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    for (view, text) in [
        ("GraphQL", schema_of(&app, all).await),
        ("OpenAPI", call(&app, "GET", &format!("/api/openapi.json?tables={all}"), Json::Null).await.1.to_string()),
        ("MCP", call(&app, "POST", &format!("/mcp?tables={all}"), list).await.1.to_string()),
    ] {
        for shown in ["sales", "title", "regionId", "regions"] {
            assert!(text.contains(shown), "{view} lacks {shown}: {text}");
        }

        for hidden in ["salary", "ood", "author", "ountr", "code", "erdict", "guilty", "secret", "__sal", "__reg"] {
            assert!(!text.contains(hidden), "{view} tells of {hidden}: {text}");
        }
    }

    // a body that looks like a document changes nothing where rumble chooses the fields
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "query": "x" });
    for (method, path, body) in [
        ("GET", "/api/sales", json!({ "query": "x" })),
        ("GET", "/api/openapi.json?tables=sales", json!({ "query": "x" })),
        ("POST", "/mcp?tables=sales", list),
    ] {
        let text = call(&app, method, path, body).await.1.to_string();
        assert!(text.contains("title") && !text.contains("salary") && !text.contains("ood"), "{path}: {text}");
    }

    // what REST and MCP choose themselves has no hidden field, not even an empty one;
    // the key is there for who has it, but this caller may not read it
    let (_, found) = call(&app, "GET", "/api/sales", Json::Null).await;
    assert_eq!(found[0].as_object().unwrap().keys().collect::<Vec<_>>(), ["title", "regionId", "region"], "{found}");
    assert_eq!(found[0]["region"], json!(null), "it may not read the key there either");
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    let (status, secret) = call(&app, "GET", "/api/secret", Json::Null).await;
    let (_, nothing) = call(&app, "GET", "/api/nothing", Json::Null).await;
    assert_eq!((status, secret.to_string()), (404, nothing.to_string().replace("nothing", "secret")));
}

/// A document gets null for a column without a grant, and an error must not list these.
#[tokio::test(flavor = "multi_thread")]
async fn no_error_suggests_a_hidden_column() {
    let (database, r) = start("suggested", REPORTS).await;
    permit(&database, "sales", "lead", Some("id,title"), None);
    for document in ["{ sales { salar } }", "{ sales { moo } }", "{ sales { titl } }"] {
        let message = error(&r, me(LEAD), document).await;
        assert!(message.contains("Unknown field") && !message.contains("Did you mean"), "{message}");
    }

    // those of the app's own models are still helped with
    let message = error(&r, me(LEAD), "{ users { nam } }").await;
    assert!(message.contains(r#"Did you mean "name""#), "{message}");
}

/// Rows that rumble chooses the fields of show what they reference, when it is readable.
#[tokio::test(flavor = "multi_thread")]
async fn rows_show_the_tables_they_reference() {
    let (database, r) = start("related", REPORTS).await;
    let app = rumble::axum::router(r.clone());
    permit(&database, "sales", "lead", Some("id,region_id"), None);
    let read = r#"{ readRuntimeTable(name: "sales", arguments: { where: { id: { eq: 1 } } }) }"#;
    let (_, sales) = call(&app, "GET", "/api/sales", Json::Null).await;
    assert!(sales[0].get("region").is_none(), "{sales}");

    permit(&database, "regions", "lead", Some("id,name,country_id"), None);
    let (_, sales) = call(&app, "GET", "/api/sales", Json::Null).await;
    assert_eq!(sales[0]["region"], json!({ "id": "1" }), "{sales}");
    let region = data(&r, me(LEAD), read).await["readRuntimeTable"][0]["region"].clone();
    assert!(region["name"] == "north" && region.get("country").is_none(), "{region}");

    permit(&database, "countries", "lead", Some("id"), None);
    let region = data(&r, me(LEAD), read).await["readRuntimeTable"][0]["region"].clone();
    assert_eq!(region["country"], json!({ "id": "1" }), "{region}");

    // one that can't be read does not show by what it references
    permit(&database, "secret", "sales", None, None);
    let (status, secret) = call(&app, "GET", "/api/secret", Json::Null).await;
    let (_, nothing) = call(&app, "GET", "/api/nothing", Json::Null).await;
    assert_eq!((status, secret.to_string()), (404, nothing.to_string().replace("nothing", "secret")));
}

/// What a caller can't read looks like what does not exist, wherever it is named.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_tells_a_hidden_table_from_none() {
    let (database, r) = start("unknown", REPORTS).await;
    permit(&database, "sales", "lead", None, None);
    for document in [
        "{ secret { id } }",
        "{ secretByKey(id: 1) { id } }",
        "{ secretCount }",
        "{ sales { secret { id } } }",
        "{ sales(where: { secret: { id: { eq: 1 } } }) { id } }",
        "{ sales { id ... on Secret { id } } }",
        r#"{ readRuntimeTable(name: "secret") }"#,
        r#"{ readRuntimeTable(name: "sales", arguments: { where: { secret: { id: { eq: 1 } } } }) }"#,
        "subscription { secret { id } }",
    ] {
        let hidden = answer(&r, document).await;
        let none = answer(&r, &document.replace("secret", "nobody").replace("Secret", "Nobody")).await;
        assert!(!hidden.1.is_empty(), "{document}");
        assert_eq!(hidden.0, none.0, "{document}");
        assert_eq!(hidden.1.replace("secret", "nobody").replace("Secret", "Nobody"), none.1, "{document}");
    }

    let described = data(&r, me(LEAD), r#"{ describeRuntimeTables(names: ["sales", "secret", "regions"]) }"#).await;
    let described = described["describeRuntimeTables"].as_array().unwrap();
    assert_eq!(described.len(), 1);
    let names: Vec<_> = described[0]["relations"].as_array().unwrap().iter().map(|r| r["name"].clone()).collect();
    assert_eq!(names, ["author"]);
    assert_eq!(data(&r, me(LEAD), "{ runtimeTables }").await["runtimeTables"]["names"], json!(["sales"]));
}

async fn answer(r: &Rumble, document: &str) -> (Option<async_graphql::Value>, String) {
    let mut events = r.execute_stream(r.session(me(LEAD)), document);
    let response = next(&mut events).await.unwrap();
    let errors: Vec<_> = response.errors.iter().map(|e| (&e.message, &e.extensions)).collect();
    (Some(response.data.clone()), if errors.is_empty() { String::new() } else { format!("{errors:?}") })
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_follow_relations() {
    let (database, r) = start("over", REPORTS).await;
    let ids = async |who: Me| {
        let found = data(&r, me(who), "{ sales(orderBy: { id: asc }) { id } }").await;
        found["sales"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };

    for (rows, expected) in [
        (r#"{"region_id":{"name":{"eq":"north"}}}"#, vec!["1"]),
        (r#"{"region_id":{"country_id":{"code":{"eq":"FR"}}}}"#, vec!["2"]),
        (r#"{"NOT":{"region_id":{"country_id":{"code":{"eq":"FR"}}}}}"#, vec!["1", "3"]),
        (r#"{"OR":[{"region_id":{"name":{"eq":"south"}}},{"id":{"eq":3}}]}"#, vec!["2", "3"]),
        // to the app's own models, and back from there
        (r#"{"author_id":{"name":{"eq":"Bob"}}}"#, vec!["2", "3"]),
        (r#"{"author_id":{"sales":{"mood":{"eq":"good"}}}}"#, vec!["1"]),
        (r#"{"secret":{"id":{"gte":1}}}"#, vec![]),
        (r#"{"region_id":{"country_id":{"eq":1}},"author_id":{"eq":1}}"#, vec!["1"]),
    ] {
        database.sql("delete from permissions");
        permit(&database, "sales", "lead", None, Some(rows));
        assert_eq!(ids(LEAD).await, expected, "{rows}");
        // what the rule looks at is as unknown as before
        error(&r, me(LEAD), "{ sales { region { name } } }").await;
    }

    // several requests with the same rights use one API
    assert!(r.runtime_tables().1 < 16);

    // gone: the rule can't say any more what it was meant to, so nothing is shown
    database.sql("delete from permissions");
    permit(&database, "sales", "lead", None, Some(r#"{"region_id":{"country_id":{"code":{"eq":"DE"}}}}"#));
    permit(&database, "regions", "lead", None, None);
    assert_eq!(ids(LEAD).await, ["1"]);
    database.sql("alter table reports.countries drop column code");
    r.refresh_tables(["countries"]).await.unwrap();
    let message = error(&r, me(LEAD), "{ sales { id } }").await;
    assert!(message.contains("\"code\", which `countries` does not have"), "{message}");
    data(&r, me(LEAD), "{ regions { id } }").await;

    database.sql("drop table reports.countries cascade");
    r.refresh_schema().await.unwrap();
    let message = error(&r, me(LEAD), "{ sales { id } }").await;
    assert!(message.contains("\"country_id\", which leads to none"), "{message}");
}

/// A change of a right takes hold in an open subscription, also when it looks at
/// a table that the subscription did not need before.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_subscription_gets_new_rights() {
    let (database, r) = start("renewed", REPORTS).await;
    permit(&database, "sales", "lead", None, None);
    permit(&database, "sales", "sales", None, Some(r#"{"region_id":{"name":{"eq":"$department"}}}"#));
    let ask = "subscription { sales(orderBy: { id: asc }) { id } }";
    let mut lead = r.execute_stream(r.session(me(LEAD)), ask);
    let mut sales = r.execute_stream(r.session(me(SALES)), ask);
    assert_eq!(rows(next(&mut lead).await)["sales"].as_array().unwrap().len(), 3);
    assert_eq!(rows(next(&mut sales).await), json!({ "sales": [{ "id": "1" }] }));
    assert_eq!(r.active_subscriptions(), 2, "those of small APIs count as well");

    // a row that only the rule looks at
    database.sql("update reports.regions set name = 'north' where id = 2");
    r.updated("regions", [2]);
    assert_eq!(rows(next(&mut sales).await), json!({ "sales": [{ "id": "1" }, { "id": "2" }] }));

    database.sql(r#"update permissions set rows = '{"region_id":{"name":{"eq":"north"}}}' where role = 'lead'"#);
    r.updated("sales", [1]);
    let last = next(&mut lead).await.unwrap();
    let code = last.errors[0].extensions.as_ref().and_then(|e| e.get("code")).cloned();
    assert_eq!(code, Some("SCHEMA_CHANGED".into()), "{last:?}");
    assert!(next(&mut lead).await.is_none());
    let mut lead = r.execute_stream(r.session(me(LEAD)), ask);
    assert_eq!(rows(next(&mut lead).await)["sales"].as_array().unwrap().len(), 2);
}

/// The rule is asked once for a request, for all of its tables, and never for one
/// that nobody named.
#[tokio::test(flavor = "multi_thread")]
async fn the_rule_is_asked_once() {
    let database = Database::new("runtime_asked", &format!("{TABLES}{REPORTS}"));
    let asked: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let contexts = Arc::new(AtomicUsize::new(0));
    let (log, count) = (asked.clone(), contexts.clone());
    let schema = RuntimeSchema::new("reports", move |_: Arc<Me>, tables: RuntimeTables| {
        log.lock().unwrap().push(tables.names().to_vec());
        async move { Ok(tables.names().iter().map(TableGrant::read).chain([TableGrant::read("secret")]).collect()) }
    });

    let r = rumble::rumble()
        .models(toasty::models!())
        .driver(PostgreSQL::new(&database.url).unwrap())
        .context(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Ok(LEAD) }
        })
        .runtime_schema(schema)
        .connect()
        .await
        .unwrap();

    let took = || std::mem::take(&mut *asked.lock().unwrap());
    data(&r, me(LEAD), "{ sales { region { country { code } } } again: sales { id } salesCount }").await;
    assert_eq!(took(), [["countries", "regions", "sales"]]);

    let app = rumble::axum::router(r.clone());
    call(&app, "POST", "/graphql", json!({ "query": "{ sales { id } }" })).await;
    assert_eq!((took(), contexts.swap(0, Ordering::SeqCst)), (vec![vec!["sales".to_owned()]], 1));

    // refused before anyone is asked who it is
    let request = axum::http::Request::post("/graphql").header("content-type", "text/plain");
    let request = request.body(axum::body::Body::from(r#"{"query":"{ sales { id } }"}"#)).unwrap();
    assert_eq!(tower::ServiceExt::oneshot(app, request).await.unwrap().status(), 415);
    assert_eq!((took().len(), contexts.load(Ordering::SeqCst)), (0, 0));

    // a grant for a table that was not asked about is nothing
    error(&r, me(LEAD), "{ sales { secret { nothing } } }").await;
}

/// Names and references without a foreign key.
#[tokio::test(flavor = "multi_thread")]
async fn comments_name_tables_columns_and_references() {
    let sql = "
        create table reports.t5 (id bigint primary key, f1 text);
        create table reports.t2 (id int primary key, f3 text, f7 int, f8 int, f9 int references users);
        insert into reports.t5 values (1, 'T1'), (2, 'T2');
        insert into reports.t2 values (1, 'a', 1, 2, 1), (2, 'b', 2, null, 2), (3, 'c', 77, null, null);
        comment on table reports.t2 is 'What happened. @name report';
        comment on column reports.t2.f3 is '@name title';
        comment on column reports.t2.f7 is '@name site @references reports.t5';
        comment on column reports.t2.f8 is '@references t5';
        comment on column reports.t2.f9 is '@name author @references public.users';
        comment on table reports.t5 is '@name place';
        comment on column reports.t5.f1 is '@name terminal';";
    let database = Database::new("runtime_comments", &format!("{TABLES}{sql}"));
    let r = runtime::start_with(&database, |schema| schema).await;
    permit(&database, "t2", "lead", None, None);
    permit(&database, "t5", "lead", None, None);

    // the column has a foreign key already
    error(&r, me(LEAD), "{ report { id } }").await;
    database.sql("comment on column reports.t2.f9 is '@name author'");
    assert!(r.refresh_schema().await.unwrap().changed, "a comment is a change");
    let found = data(
        &r,
        me(LEAD),
        r#"{ report(orderBy: { title: asc }) { title siteId site { terminal } place { terminal } author { name } }
             placeByKey(id: 1) { report { id } reportByPlace { id } } users(orderBy: { id: asc }) { report { title } }
             over: report(where: { site: { terminal: { eq: "T2" } } }) { id } }"#,
    )
    .await;
    assert_eq!(
        found,
        json!({
            "report": [
                { "title": "a", "siteId": "1", "site": { "terminal": "T1" }, "place": { "terminal": "T2" },
                  "author": { "name": "Ada" } },
                { "title": "b", "siteId": "2", "site": { "terminal": "T2" }, "place": null, "author": { "name": "Bob" } },
                // nothing checks that there is such a row
                { "title": "c", "siteId": "77", "site": null, "place": null, "author": null },
            ],
            "placeByKey": { "report": [{ "id": "1" }], "reportByPlace": [] },
            "users": [{ "report": [{ "title": "a" }] }, { "report": [{ "title": "b" }] }],
            "over": [{ "id": "2" }],
        })
    );

    // a client made from one schema fits every other
    for tables in [&["report"][..], &["report", "place"]] {
        let sdl = r.sdl_with(tables.iter().copied()).await.unwrap();
        assert!(sdl.contains("siteId: ID\n"), "{sdl}");
    }

    // rules know only the names in the database
    for (columns, condition) in [
        ("id,f3", r#"{"f7":{"terminal":{"eq":"T1"}}}"#),
        ("id,f3", r#"{"site":{"f1":{"eq":"T1"}}}"#),
        ("id,f3", r#"{"siteId":{"eq":1}}"#),
    ] {
        database.sql("delete from permissions");
        permit(&database, "t2", "lead", Some(columns), Some(condition));
        let message = error(&r, me(LEAD), "{ report { title } }").await;
        assert!(message.contains("does not have in the database"), "{columns} {condition}: {message}");
    }

    for condition in [r#"{"f7":{"f1":{"eq":"T1"}}}"#, r#"{"f7":{"eq":1}}"#] {
        database.sql("delete from permissions");
        permit(&database, "t2", "lead", Some("f3,f7"), Some(condition));
        assert_eq!(data(&r, me(LEAD), "{ report { title } }").await, json!({ "report": [{ "title": "a" }] }));
    }

    // two references lead from it: which one is meant?
    database.sql("delete from permissions");
    permit(&database, "t5", "lead", None, Some(r#"{"t2":{"id":{"eq":1}}}"#));
    assert!(error(&r, me(LEAD), "{ place { id } }").await.contains("several"));
    database.sql("delete from permissions");
    permit(&database, "t2", "lead", Some("f3,f7"), Some(r#"{"f7":{"eq":1}}"#));

    let app = rumble::axum::router(r.clone());
    assert_eq!(call(&app, "GET", "/api/report", Json::Null).await.1, json!([{ "title": "a", "siteId": "1" }]));

    database.sql("comment on table reports.t2 is '@name incident'");
    r.refresh_tables(["t2"]).await.unwrap();
    error(&r, me(LEAD), "{ report { title } }").await;
    data(&r, me(LEAD), "{ incident { title } }").await;
}

/// Who designs a table can name its columns, but that gives nothing away.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_moves_no_right() {
    let sql = "
        create table reports.visits (id int primary key, guest text, phone text);
        insert into reports.visits values (1, 'Cleo', 'secret'), (2, 'Dan', 'hidden');";
    let (database, r) = start("renamed", sql).await;
    permit(&database, "visits", "lead", Some("id,guest"), Some(r#"{"guest":{"eq":"Cleo"}}"#));
    assert_eq!(data(&r, me(LEAD), "{ visits { guest } }").await, json!({ "visits": [{ "guest": "Cleo" }] }));

    database.sql(
        "comment on column reports.visits.guest is '@name visitor'; comment on column reports.visits.phone is '@name guest'",
    );
    r.refresh_tables(["visits"]).await.unwrap();
    assert_eq!(
        data(&r, me(LEAD), "{ visits { visitor guest } }").await,
        json!({ "visits": [{ "visitor": "Cleo", "guest": null }] })
    );
}

/// What someone searches for may be called like a table.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_names_no_table() {
    let tables: String = (0..60).map(|n| format!("create table reports.r{n} (id int primary key);")).collect();
    let (database, r) = start("values", &tables).await;
    (0..60).for_each(|n| permit(&database, &format!("r{n}"), "lead", None, None));
    let text = (0..60).map(|n| format!("r{n}")).collect::<Vec<_>>().join(" ");
    let inline = format!(r#"{{ users(where: {{ name: {{ eq: "{text}" }} }}) {{ id }} }}"#);
    assert_eq!(data(&r, me(LEAD), &inline).await, json!({ "users": [] }));

    let app = rumble::axum::router(r.clone());
    let query = "query ($text: String!) { r1: users(where: { name: { ne: $text } }) { id } }";
    let asked = json!({ "query": query, "variables": { "text": text } });
    assert_eq!(call(&app, "POST", "/graphql", asked).await.1["data"]["r1"].as_array().unwrap().len(), 2);

    let (_, found) =
        call(&app, "GET", r#"/api/users?where=%7B%22name%22:%7B%22eq%22:%22r1%20r2%22%7D%7D"#, Json::Null).await;
    assert_eq!(found, json!([]));
    assert_eq!(r.runtime_tables(), (60, 0), "none of these needs a table made at runtime");
}

#[tokio::test(flavor = "multi_thread")]
async fn mistakes_in_comments_are_told() {
    let sql = "
        create table reports.a (id int primary key, x text, y int);
        create table reports.b (id int primary key);
        create table reports.pair (a int, b int, primary key (a, b));";
    let database = Database::new("runtime_mistakes", &format!("{TABLES}{sql}"));
    let r = runtime::start_with(&database, |schema| schema).await;
    r.build().unwrap();
    for (comment, problem) in [
        ("table reports.a is '@name b'", "its name `b` in the API is taken by \"b\""),
        ("table reports.a is '@name users'", "its name `users` in the API is taken by the app"),
        ("table reports.a is '@name user'", "its name `user` in the API is taken by the app"),
        ("table reports.a is '@name runtimeTables'", "taken by the app"),
        ("table reports.a is '@name bCount'", "taken by \"b\""),
        ("table reports.a is '@name Big'", "has to begin with a small letter"),
        ("table reports.a is '@name __schema'", "GraphQL can't have the name `__schema`"),
        ("column reports.a.x is '@name a b @name c'", "has `@name` twice"),
        ("column reports.a.x is '@name y'", "the column \"y\" has the name `y` like another one"),
        ("column reports.a.y is '@references nothing'", "references \"reports.nothing\", which the API does not have"),
        ("column reports.a.x is '@references b'", "column \"x\" is text, but \"id\" it references is a whole number"),
        ("column reports.a.y is '@references pair'", "whose primary key has several columns"),
    ] {
        database.sql(&format!("comment on {comment}"));
        let skipped = r.refresh_schema().await.unwrap().skipped;
        assert!(skipped.iter().any(|told| told.contains(problem)), "{comment}: {skipped:#?}");
        let object = comment.split(" is ").next().unwrap();
        database.sql(&format!("comment on {object} is null"));
        assert_eq!(r.refresh_schema().await.unwrap().skipped, Vec::<String>::new());
    }
}

/// The names of the app are only known once it has set its API up, after the
/// tables were found.
#[tokio::test(flavor = "multi_thread")]
async fn the_app_keeps_its_names() {
    let sql = "create table reports.users (id int primary key); create table reports.fine (id int primary key);";
    let database = Database::new("runtime_app_names", &format!("{TABLES}{sql}"));
    let r = runtime::start_with(&database, |schema| schema).await;
    permit(&database, "users", "lead", None, None);
    assert_eq!(r.runtime_tables().0, 2);

    r.build().unwrap();
    assert_eq!(r.runtime_tables().0, 1);
    assert_eq!(data(&r, me(LEAD), "{ users { name } }").await["users"][0]["name"], "Ada");

    let refreshed = r.refresh_tables(["users"]).await.unwrap();
    assert!(!refreshed.changed && refreshed.skipped[0].contains("taken by the app"), "{refreshed:?}");
}

/// A table that gets a type some API has would fail every request that needs both.
#[tokio::test(flavor = "multi_thread")]
async fn types_of_rumble_are_taken() {
    let names = ["string", "boolean", "id", "query", "mutation", "subscription", "date", "a_where_input_argument"];
    let tables: String =
        names.iter().map(|name| format!("create table reports.{name} (id int primary key);")).collect();
    let (_database, r) = start("types", &tables).await;
    let skipped = r.refresh_schema().await.unwrap().skipped;
    for name in names.into_iter().filter(|name| *name != "id") {
        let told = format!("\"{name}\" is left out");
        assert!(
            skipped.iter().any(|problem| problem.contains(&told) && problem.contains("taken by")),
            "{name}: {skipped:?}"
        );
    }
}

/// Rows that go with those they reference, written past rumble.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_tells_of_cascades() {
    let sql = "
        create table reports.parents (id int primary key);
        create table reports.children (id int primary key, parent_id int references reports.parents on delete cascade);
        insert into reports.parents values (1);
        insert into reports.children values (1, 1);";
    let database = Database::new("runtime_cascade", &format!("{TABLES}{sql}"));
    let feed = rumble::change_feed::ChangeFeed {
        slot: "rumble_runtime_cascade".into(),
        interval: Duration::from_millis(20),
        schema: None,
    };
    let r = runtime::start_following(&database, |schema| schema, Some(feed)).await;
    permit(&database, "children", "lead", None, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut events = r.execute_stream(r.session(me(LEAD)), "subscription { children { id } }");
    assert_eq!(rows(next(&mut events).await), json!({ "children": [{ "id": "1" }] }));
    database.sql("delete from reports.parents");
    assert_eq!(rows(next(&mut events).await), json!({ "children": [] }));

    drop((events, r));
    tokio::time::sleep(Duration::from_millis(100)).await;
    database.sql("select pg_drop_replication_slot('rumble_runtime_cascade')");
}
