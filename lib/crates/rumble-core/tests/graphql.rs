//! Runs GraphQL against Postgres: DATABASE_URL or the local dev database.
//! The change feed test needs `wal_level = logical` (dev.docker-compose.yml, CI).

mod common;
#[path = "common/json_rows.rs"]
mod json_rows;

use std::sync::Arc;

use json_rows::JsonRows;
use rumble_core::pubsub::ChangeKind;
use rumble_core::{Builder, CountConfig, Grant, ObjectConfig, QueryConfig, Rule, filter};
use rumble_wasm::catalog::Catalog;
use rumble_wasm::filter_path;
use toasty_driver_postgresql::PostgreSQL;

const CATALOG: &str = r#"{"models":[
 {"name":"users","table":"users","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"firstName","column":"first_name","type":"string","nullable":true},
   {"name":"email","type":"string"},
   {"name":"posts","hasMany":{"target":"posts","pair":"author"}}]},
 {"name":"posts","table":"posts","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"title","type":"string","nullable":true},
   {"name":"published","type":"bool"},
   {"name":"ownerId","column":"owner_id","type":"string","nullable":true},
   {"name":"author","belongsTo":{"target":"users","key":["ownerId"],"references":["id"]}}]}
]}"#;

/// The test database: DATABASE_URL, or the local one from dev.docker-compose.yml
/// (as the TS tests use). Without a database the tests fail instead of passing empty.
fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

async fn setup(name: &str) -> rumble_core::Builder {
    setup_with(
        name,
        CATALOG,
        "create table users (id text primary key, first_name text, email text not null);
        create table posts (id text primary key, title text, published bool not null, owner_id text references users(id));
        insert into users values ('u1','Ada','ada@x'),('u2','Bob','bob@x');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',true,'u2');",
    )
    .await
}

/// A fresh database with the tables `sql` creates and `catalog` describes.
async fn setup_with(name: &str, catalog: &str, sql: &str) -> rumble_core::Builder {
    let url = database_url();
    let admin = tokio_postgres_url(&url);
    let db = format!("rumble_rs_test_{name}");
    let _ =
        std::process::Command::new("psql").arg(&admin).arg("-c").arg(format!("drop database if exists {db}")).output();

    std::process::Command::new("psql").arg(&admin).arg("-c").arg(format!("create database {db}")).output().unwrap();

    let url = replace_db(&url, &db);
    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let driver = PostgreSQL::new(&url).unwrap();
    let catalog = Catalog::from_json(catalog).unwrap();
    catalog.connect(driver, common::runtime()).await.unwrap()
}

fn tokio_postgres_url(url: &str) -> String {
    url.to_string()
}

fn replace_db(url: &str, db: &str) -> String {
    let i = url.rfind('/').unwrap();
    format!("{}/{db}", &url[..i])
}

fn expose(b: &mut Builder) {
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.objects.push(ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(QueryConfig::new(users));
    b.schema.queries.push(QueryConfig::new(posts));
    b.schema.counts.push(CountConfig::new(posts));
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_with_abilities() {
    let mut b = setup("reads").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);

    let r = b.abilities.allow(posts, vec!["read".into()]);
    let (p, _) = filter_path::resolve(b.meta(), posts, &["published"]).unwrap();
    b.abilities.set(
        r,
        Rule::Static(Grant {
            filter: Some(filter::compare(p, filter::Op::Eq, toasty_core::stmt::Value::Bool(true))),
            ..Default::default()
        }),
    );

    let rumble = b.finish().unwrap();
    let s = rumble.session(Arc::new(()));
    let res = rumble
        .execute(s, r#"{ users(orderBy: {id: asc}) { id firstName posts { id title } } postsCount post(id: "p3") { title author { email } } }"#)
        .await;

    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["postsCount"], 2);
    assert_eq!(json["data"]["users"][0]["posts"].as_array().unwrap().len(), 1);
    assert_eq!(json["data"]["post"]["author"]["email"], "bob@x");

    let s = rumble.session(Arc::new(()));
    let res = rumble
        .execute(s, r#"{ users(where: {posts: {title: {eq: "B1"}}}) { id } posts(where: {author: {firstName: {ilike: "ad%"}}}) { id } }"#)
        .await;

    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["users"][0]["id"], "u2");
    assert_eq!(json["data"]["posts"][0]["id"], "p1");
}

#[tokio::test(flavor = "multi_thread")]
async fn masks_columns_per_row() {
    let mut b = setup("masks").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    // every user shows id and firstName; only u1 shows its email
    let r = b.abilities.allow(users, vec!["read".into()]);
    b.abilities
        .set(r, Rule::Static(Grant { columns: Some(vec!["id".into(), "firstName".into()]), ..Default::default() }));

    let r = b.abilities.allow(users, vec!["read".into()]);
    let (p, _) = filter_path::resolve(b.meta(), users, &["id"]).unwrap();
    b.abilities.set(
        r,
        Rule::Static(Grant {
            filter: Some(filter::compare(p, filter::Op::Eq, toasty_core::stmt::Value::String("u1".into()))),
            ..Default::default()
        }),
    );

    let rumble = b.finish().unwrap();
    let res =
        rumble.execute(rumble.session(Arc::new(())), r#"{ users(orderBy: {id: asc}) { id firstName email } }"#).await;

    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert_eq!(res.errors.len(), 1, "{:?}", res.errors);
    assert_eq!(serde_json::to_value(&res.errors[0].path).unwrap(), serde_json::json!(["users", 1, "email"]));
    // email is non-null, so the error nulls the row, the list and the data
    assert_eq!(json["data"], serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_with_trigrams() {
    let mut b = setup("search").await;
    expose(&mut b);
    b.schema.search = Some(rumble_core::Search::default());

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    rumble.raw("create extension if not exists pg_trgm").await.unwrap();

    let res = rumble
        .execute(
            rumble.session(Arc::new(())),
            r#"{ users(search: {term: "Ada"}) { id posts(search: {term: "A2", fields: [title]}) { id } } }"#,
        )
        .await;

    let json = serde_json::to_value(&res).unwrap();
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["users"], serde_json::json!([{ "id": "u1", "posts": [{ "id": "p2" }] }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn query_subscriptions_follow_changes() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let mut b = setup("live").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into(), "update".into()]);

    let forwarded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let f = forwarded.clone();
    b.on_change = Some(Arc::new(move |t: &str| f.lock().unwrap().push(t.to_string())));

    let rumble = b.finish().unwrap();
    assert!(rumble.sdl().contains("type Subscription"));

    let mut stream = rumble.execute_stream(
        rumble.session(Arc::new(())),
        r#"subscription { user(id: "u1") { firstName posts(orderBy: {id: asc}) { title } } }"#,
    );

    async fn next(
        s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>,
    ) -> Option<async_graphql::Response> {
        tokio::time::timeout(Duration::from_millis(500), s.next()).await.ok().flatten()
    }

    let first = next(&mut stream).await.expect("initial result");
    assert!(first.errors.is_empty(), "{:?}", first.errors);

    let json = serde_json::to_value(&first.data).unwrap();
    assert_eq!(json["user"]["posts"][0]["title"], "A1");

    // a write through the engine reaches the subscription and is forwarded
    let session = rumble.session(Arc::new(()));
    let (p, _) = filter_path::resolve(rumble.meta(), posts, &["id"]).unwrap();
    let mut set = serde_json::Map::new();
    set.insert("title".into(), "changed".into());

    session
        .update(
            posts,
            filter::compare(p.clone(), filter::Op::Eq, toasty_core::stmt::Value::String("p1".into())),
            &set,
            "update",
        )
        .await
        .unwrap();

    let second = next(&mut stream).await.expect("result after update");
    assert_eq!(serde_json::to_value(&second.data).unwrap()["user"]["posts"][0]["title"], "changed");
    // with the rows it wrote, so other instances re-run only what holds them
    assert_eq!(forwarded.lock().unwrap().as_slice(), [r#"posts;update;["p1"]"#]);

    // writes that leave the result alone emit nothing
    rumble.notify("posts");
    assert!(next(&mut stream).await.is_none());

    // raw writes are announced by the host
    rumble.raw("update users set first_name = 'Ada L' where id = 'u1'").await.unwrap();
    rumble.changed("users");

    let third = next(&mut stream).await.expect("result after raw write");
    assert_eq!(serde_json::to_value(&third.data).unwrap()["user"]["firstName"], "Ada L");

    // a filtered list: an update that lets a row in shows up, one that
    // concerns no row of it does not
    let mut list = rumble.execute_stream(
        rumble.session(Arc::new(())),
        r#"subscription { posts(where: {title: {eq: "picked"}}, orderBy: {id: asc}) { id } }"#,
    );

    let empty = next(&mut list).await.expect("initial list");
    assert_eq!(serde_json::to_value(&empty.data).unwrap()["posts"], serde_json::json!([]));
    rumble.raw("update posts set title = 'picked' where id = 'p2'").await.unwrap();
    rumble.changed_rows("posts", ChangeKind::Update, ["p2"]);

    let entered = next(&mut list).await.expect("the row entered");
    assert_eq!(serde_json::to_value(&entered.data).unwrap()["posts"], serde_json::json!([{ "id": "p2" }]));
    // equal query subscriptions share one run per change; a run still waiting
    // out its debounce window settles first
    assert_eq!(rumble.shared_subscription_groups(), 2); // the user and the list
    tokio::time::sleep(Duration::from_millis(300)).await;
    rumble.raw("update posts set title = 'picked' where id = 'p3'").await.unwrap();
    rumble.changed_rows("posts", ChangeKind::Delete, ["p3"]); // not held: nothing to do
    assert!(next(&mut list).await.is_none());
    rumble.changed_rows("posts", ChangeKind::Update, ["p3"]); // now it can enter

    let more = next(&mut list).await.expect("the second row entered");
    assert_eq!(serde_json::to_value(&more.data).unwrap()["posts"], serde_json::json!([{ "id": "p2" }, { "id": "p3" }]));
    rumble.raw("update posts set title = 'gone' where id = 'p2'").await.unwrap();
    rumble.changed_rows("posts", ChangeKind::Update, ["p2"]); // held: runs again, and the row leaves

    let left = next(&mut list).await.expect("the row left");
    assert_eq!(serde_json::to_value(&left.data).unwrap()["posts"], serde_json::json!([{ "id": "p3" }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_runs_again_when_one_of_the_changed_keys_is_unreadable() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let catalog = r#"{"models":[{"name":"notes","table":"notes","fields":[
        {"name":"id","type":"i32","primaryKey":true},
        {"name":"title","type":"string"}]}]}"#;
    let sql = "create table notes (id int primary key, title text not null);
        insert into notes values (1, 'one'), (2, 'two');";

    let mut b = setup_with("unreadable_key", catalog, sql).await;
    // a group reads once more after it formed, which could hide a missed run
    b.multiplex_subscriptions = false;

    let notes = b.model("notes").unwrap();
    b.schema.objects.push(ObjectConfig::new(notes, "Note"));
    b.schema.queries.push(QueryConfig::new(notes));
    b.abilities.allow(notes, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    let mut list = rumble.execute_stream(
        rumble.session(Arc::new(())),
        r#"subscription { notes(where: {title: {eq: "picked"}}) { id } }"#,
    );
    let mut next = async || {
        let response = tokio::time::timeout(Duration::from_secs(2), list.next()).await.ok().flatten()?;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        Some(serde_json::to_value(&response.data).unwrap()["notes"].clone())
    };

    assert_eq!(next().await, Some(serde_json::json!([])));

    // note 1 stays out of the list, and the other key doesn't tell which row it means
    rumble.raw("update notes set title = 'picked' where id = 2").await.unwrap();
    rumble.changed_rows("notes", ChangeKind::Update, ["1", "not a number"]);
    assert_eq!(next().await, Some(serde_json::json!([{ "id": "2" }])));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_websocket_keeps_a_subscription_to_a_missing_row() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let mut b = setup("ws_missing").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
    let mut out = rumble.websocket(rx, |_| async { Ok(Arc::new(()) as rumble_core::Ctx) });
    let mut recv = async || match tokio::time::timeout(Duration::from_secs(3), out.next()).await {
        Ok(Some(rumble_core::WsOutput::Text(t))) => serde_json::from_str::<serde_json::Value>(&t).unwrap(),
        other => panic!("{other:?}"),
    };

    tx.unbounded_send(r#"{"type":"connection_init"}"#.into()).unwrap();
    assert_eq!(recv().await["type"], "connection_ack");

    let query = r#"subscription { user(id: \"u9\") { firstName } }"#;
    tx.unbounded_send(format!(r#"{{"type":"subscribe","id":"1","payload":{{"query":"{query}"}}}}"#)).unwrap();

    let missing = recv().await;
    assert_eq!(missing["type"], "next", "{missing}");
    assert_eq!(missing["payload"]["errors"][0]["extensions"]["code"], "NOT_FOUND");
    rumble.raw("insert into users values ('u9', 'Eve', 'eve@x')").await.unwrap();
    rumble.changed("users");
    assert_eq!(recv().await["payload"]["data"]["user"]["firstName"], "Eve");
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_over_sse_and_websocket() {
    use futures_util::StreamExt;
    use rumble_core::{Body, HttpRequest, WsOutput};
    use std::time::Duration;

    let mut b = setup("transports").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    let query = r#"{"query":"subscription { users(orderBy: {id: asc}) { firstName } }"}"#;

    // SSE
    let request = |accept: &str| HttpRequest {
        method: "POST".into(),
        url: "/graphql".into(),
        headers: vec![("content-type".into(), "application/json".into()), ("accept".into(), accept.into())],
        body: query.as_bytes().to_vec(),
    };

    let res = rumble.handle(request("application/json"), |_| async { Ok(Arc::new(()) as rumble_core::Ctx) }).await;
    assert_eq!(res.status, 406);

    let res = rumble.handle(request("text/event-stream"), |_| async { Ok(Arc::new(()) as rumble_core::Ctx) }).await;
    assert_eq!(res.status, 200);

    let Body::Stream(mut events) = res.body else { panic!("expected a stream") };
    let first = String::from_utf8(events.next().await.unwrap()).unwrap();
    assert!(first.starts_with("event: next\ndata: {\"data\":{\"users\":[{\"firstName\":\"Ada\"}"), "{first}");
    rumble.raw("update users set first_name = 'Bobby' where id = 'u2'").await.unwrap();
    rumble.changed("users");

    let second = String::from_utf8(events.next().await.unwrap()).unwrap();
    assert!(second.contains("Bobby"), "{second}");

    // WebSocket
    let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let r = revoked.clone();
    let mut out = rumble.websocket(rx, move |payload| {
        let revoked = r.load(std::sync::atomic::Ordering::SeqCst);

        async move {
            if payload["token"] == "secret" && !revoked {
                Ok(Arc::new(()) as rumble_core::Ctx)
            } else {
                Err(rumble_core::Error::new("token revoked"))
            }
        }
    });

    async fn recv(s: &mut futures_util::stream::BoxStream<'static, WsOutput>) -> serde_json::Value {
        match tokio::time::timeout(Duration::from_millis(1000), s.next()).await.unwrap().unwrap() {
            WsOutput::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    tx.unbounded_send(r#"{"type":"connection_init","payload":{"token":"secret"}}"#.into()).unwrap();
    assert_eq!(recv(&mut out).await["type"], "connection_ack");
    tx.unbounded_send(format!(r#"{{"type":"subscribe","id":"1","payload":{query}}}"#)).unwrap();

    let next = recv(&mut out).await;
    assert_eq!(next["type"], "next");
    assert_eq!(next["payload"]["data"]["users"][1]["firstName"], "Bobby");
    tx.unbounded_send(r#"{"type":"subscribe","id":"2","payload":{"query":"{ nope }"}}"#.into()).unwrap();

    let err = recv(&mut out).await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["id"], "2");
    tx.unbounded_send(r#"{"type":"subscribe","id":"3","payload":{"query":"{ postsCount }"}}"#.into()).unwrap();
    assert_eq!(recv(&mut out).await["payload"]["data"]["postsCount"], 3);
    assert_eq!(recv(&mut out).await, serde_json::json!({"type":"complete","id":"3"}));
    rumble.raw("update users set first_name = 'Ada L' where id = 'u1'").await.unwrap();
    rumble.changed("users");
    assert_eq!(recv(&mut out).await["payload"]["data"]["users"][0]["firstName"], "Ada L");
    tx.unbounded_send(r#"{"type":"ping"}"#.into()).unwrap();
    assert_eq!(recv(&mut out).await["type"], "pong");
    tx.unbounded_send(r#"{"type":"complete","id":"1"}"#.into()).unwrap();
    rumble.changed("users");
    assert!(tokio::time::timeout(Duration::from_millis(300), out.next()).await.is_err());
    // the context is built again before each run: a revoked token ends it
    tx.unbounded_send(format!(r#"{{"type":"subscribe","id":"4","payload":{query}}}"#)).unwrap();
    assert_eq!(recv(&mut out).await["type"], "next");
    revoked.store(true, std::sync::atomic::Ordering::SeqCst);
    rumble.changed("users");

    let ended = recv(&mut out).await;
    assert_eq!((ended["type"].as_str(), ended["id"].as_str()), (Some("error"), Some("4")), "{ended}");
    drop(tx);
    assert!(out.next().await.is_none());

    // refused init closes the socket
    let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
    let mut out = rumble.websocket(rx, |_| async { Err::<rumble_core::Ctx, _>(rumble_core::Error::new("no")) });
    tx.unbounded_send(r#"{"type":"connection_init"}"#.into()).unwrap();
    assert_eq!(out.next().await, Some(WsOutput::Close(4403, "Forbidden".into())));
    assert!(out.next().await.is_none());
}

/// Records every span of the process (the global subscriber), so a test
/// picks its operation's tree out by name.
mod recorder {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    #[derive(Debug, Clone)]
    pub struct Span {
        pub seq: u64,
        pub parent: Option<u64>,
        pub name: &'static str,
        pub fields: HashMap<String, String>,
        pub closed: bool,
    }

    #[derive(Default, Clone)]
    pub struct Recorder(Arc<Mutex<Vec<Span>>>);

    struct Seq(u64);
    struct Fields<'a>(&'a mut HashMap<String, String>);

    impl Visit for Fields<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Recorder {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let span = ctx.span(id).unwrap();
            let parent = span.parent().and_then(|p| p.extensions().get::<Seq>().map(|s| s.0));
            let mut spans = self.0.lock().unwrap();
            let seq = spans.len() as u64;
            let mut fields = HashMap::new();
            attrs.record(&mut Fields(&mut fields));
            spans.push(Span { seq, parent, name: attrs.metadata().name(), fields, closed: false });
            span.extensions_mut().insert(Seq(seq));
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            let seq = ctx.span(id).unwrap().extensions().get::<Seq>().unwrap().0;
            values.record(&mut Fields(&mut self.0.lock().unwrap()[seq as usize].fields));
        }

        fn on_close(&self, id: Id, ctx: Context<'_, S>) {
            let seq = ctx.span(&id).unwrap().extensions().get::<Seq>().unwrap().0;
            self.0.lock().unwrap()[seq as usize].closed = true;
        }
    }

    pub fn global() -> &'static Recorder {
        static RECORDER: OnceLock<Recorder> = OnceLock::new();

        RECORDER.get_or_init(|| {
            let recorder = Recorder::default();
            let subscriber = tracing_subscriber::registry().with(recorder.clone());
            tracing::subscriber::set_global_default(subscriber).unwrap();
            recorder
        })
    }

    impl Recorder {
        /// The span with this field value and everything below it.
        pub fn tree(&self, field: &str, value: &str) -> Vec<Span> {
            let spans = self.0.lock().unwrap();
            let Some(root) = spans.iter().rev().find(|s| s.fields.get(field).map(String::as_str) == Some(value)) else {
                return vec![];
            };

            let mut out = vec![root.clone()];
            for s in spans.iter().skip(root.seq as usize + 1) {
                if s.parent.is_some_and(|p| out.iter().any(|o| o.seq == p)) {
                    out.push(s.clone());
                }
            }

            out
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_spans() {
    let recorder = recorder::global();
    let mut b = setup("telemetry").await;
    expose(&mut b);
    // a count next to an application filter needs `is_allowed`
    b.schema.counts.clear();

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    b.abilities.app_filter(
        posts,
        vec!["read".into()],
        Arc::new(|_ctx, rows: rumble_core::FilterRows| {
            Box::pin(async move { Ok((0..rows.rows.len()).filter(|i| i % 2 == 0).collect()) })
        }),
    );

    b.telemetry = rumble_core::TelemetryConfig::default().redact(|mut v| {
        v.as_object_mut()?.remove("secret");
        Some(v)
    });

    // reports run inside the operation's span (e.g. to read its trace id)
    let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = reported.clone();
    b.schema.errors.report = Some(Arc::new(move |e: &rumble_core::Error| {
        let span = tracing::Span::current();
        seen.lock().unwrap().push((e.message().to_owned(), span.metadata().map(|m| m.name())));
    }));

    b.schema.errors.mask = true;

    b.schema.query_fields.push(rumble_core::CustomField {
        name: "boom".into(),
        output: rumble_core::Output::Type("String".into()),
        args: vec![],
        description: None,
        resolve: Arc::new(|_| Box::pin(async { Err(rumble_core::Error::internal("disk on fire")) })),
        mcp: false,
    });

    let rumble = b.finish().unwrap();
    let request = async_graphql::Request::new(
        "query Named($id: ID!, $secret: String) { user(id: $id) { posts(where: { title: { ne: $secret } }) { id } } }",
    )
    .variables(async_graphql::Variables::from_json(serde_json::json!({ "id": "u1", "secret": "x" })));

    let res = rumble.execute(rumble.session(Arc::new(())), request).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let spans = recorder.tree("graphql.operation.name", "Named");
    let op = &spans[0];
    assert_eq!(op.name, "graphql.execute");

    let field = |s: &recorder::Span, k: &str| s.fields.get(k).cloned();
    assert_eq!(field(op, "graphql.operation.type").as_deref(), Some("query"));
    assert_eq!(field(op, "rumble.transport").as_deref(), Some("direct"));
    assert_eq!(field(op, "graphql.variables").as_deref(), Some(r#"{"id":"u1"}"#));

    let named = |n: &str| spans.iter().filter(|s| s.name == n).collect::<Vec<_>>();
    let abilities = named("rumble.abilities.prepare");
    assert_eq!(abilities.len(), 2);
    assert!(abilities.iter().all(|s| s.parent == Some(op.seq)), "children of the operation");
    assert_eq!(field(abilities[0], "rumble.table").as_deref(), Some("users"));
    assert_eq!(field(abilities[1], "rumble.abilities.status").as_deref(), Some("granted"));

    let filters = named("rumble.filters.apply")[0];
    assert_eq!(field(filters, "rumble.filters.total").as_deref(), Some("2"));
    assert_eq!(field(filters, "rumble.filters.allowed").as_deref(), Some("1"));

    let queries = named("db.query");
    assert!(!queries.is_empty(), "SQL statements report below the operation");
    assert!(queries.iter().all(|q| field(q, "db.system.name").as_deref() == Some("postgresql")));
    assert_eq!(field(queries[0], "otel.name").as_deref(), Some("SELECT"));
    assert!(field(queries[0], "db.query.text").is_some_and(|t| t.contains("posts")));
    assert!(spans.iter().all(|s| s.closed && !s.fields.contains_key("otel.status_code")), "all ended without error");

    // failures mark the operation span with the real message
    let _ = rumble.execute(rumble.session(Arc::new(())), r#"query Missing { user(id: "nope") { id } }"#).await;
    let op = &recorder.tree("graphql.operation.name", "Missing")[0];
    assert_eq!(field(op, "otel.status_code").as_deref(), Some("ERROR"));
    assert_eq!(field(op, "otel.status_message").as_deref(), Some("user not found"));

    let res = rumble.execute(rumble.session(Arc::new(())), "query Boom { boom }").await;
    assert_eq!(res.errors[0].message, "Unexpected error.");

    let op = &recorder.tree("graphql.operation.name", "Boom")[0];
    assert_eq!(field(op, "otel.status_message").as_deref(), Some("disk on fire"));
    assert_eq!(*reported.lock().unwrap(), [("disk on fire".to_owned(), Some("graphql.execute"))]);
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_relations_and_webhooks() {
    use rumble_core::webhook::{Termination, WebhookConfig};
    use rumble_core::{Body, HttpRequest, RestConfig};
    use std::time::Duration;

    let mut b = setup("webhooks").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, serde_json::Value)>();
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail2 = fail.clone();
    let hooks = WebhookConfig::new(move |url, body| {
        let tx = tx.clone();
        let fail = fail2.load(std::sync::atomic::Ordering::SeqCst);

        async move {
            tx.send((url, body)).unwrap();
            if fail { Err(rumble_core::Error::new("down")) } else { Ok(()) }
        }
    })
    .termination(Termination::Reason)
    .max_lifetime(Duration::from_secs(60));

    b.http.rest = Some(RestConfig::default().webhooks(hooks));

    let rumble = b.finish().unwrap();
    let call = |method: &str, url: &str, body: serde_json::Value| {
        let rumble = rumble.clone();
        let req = HttpRequest {
            method: method.into(),
            url: url.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: if body.is_null() { vec![] } else { body.to_string().into_bytes() },
        };

        async move {
            let res = rumble.handle(req, |_| async { Ok(Arc::new(()) as rumble_core::Ctx) }).await;
            let Body::Bytes(bytes) = res.body else { panic!("stream") };
            (res.status, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default())
        }
    };

    async fn next(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) -> (String, serde_json::Value) {
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap()
    }

    // relations come as their keys, like SOFA
    let (status, user) = call("QUERY", "/api/user/u1", serde_json::Value::Null).await;
    assert_eq!(status, 200, "{user}");
    assert!(user["posts"].as_array().unwrap().iter().all(|p| p.as_object().unwrap().keys().eq(["id"])), "{user}");

    let openapi = rumble.openapi();
    assert!(openapi["paths"]["/api/webhook"]["post"].is_object());
    assert!(openapi["paths"]["/api/webhook/{id}"]["delete"].is_object());
    assert_eq!(openapi["paths"]["/api/webhook"]["post"]["tags"], serde_json::json!(["Webhooks"]));
    assert!(openapi["tags"].as_array().unwrap().iter().any(|t| t["name"] == "User"));

    // start
    let (status, body) = call(
        "POST",
        "/api/webhook",
        serde_json::json!({
            "subscription": "user", "variables": { "id": "u1" }, "url": "http://hook/a"
        }),
    )
    .await;

    assert_eq!(status, 200, "{body}");

    let id = body["id"].as_str().unwrap().to_string();
    let (url, first) = next(&mut rx).await;
    assert_eq!(url, "http://hook/a");
    assert_eq!(first["data"]["user"]["id"], "u1", "{first}");
    rumble.raw("update users set first_name = 'Hooked' where id = 'u1'").await.unwrap();
    rumble.changed("users");
    assert_eq!(next(&mut rx).await.1["data"]["user"]["firstName"], "Hooked");

    // update: same id, new variables
    let (status, body) =
        call("POST", &format!("/api/webhook/{id}"), serde_json::json!({ "variables": { "id": "u2" } })).await;

    assert_eq!((status, body["id"].as_str()), (200, Some(id.as_str())));
    assert_eq!(next(&mut rx).await.1["data"]["user"]["id"], "u2");

    // stop
    let (status, _) = call("DELETE", &format!("/api/webhook/{id}"), serde_json::Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(next(&mut rx).await.1["extensions"]["webhook"]["termination"]["reason"], "Subscription terminated");

    let (status, _) = call("DELETE", &format!("/api/webhook/{id}"), serde_json::Value::Null).await;
    assert_eq!(status, 200); // stopping again is fine
    rumble.changed("users");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err(), "a stopped webhook stays quiet");

    // a failed delivery stops it
    fail.store(true, std::sync::atomic::Ordering::SeqCst);

    let (status, body) =
        call("POST", "/api/webhook", serde_json::json!({ "subscription": "users", "url": "http://hook/b" })).await;

    assert_eq!(status, 200);

    let failed = body["id"].as_str().unwrap().to_string();
    assert!(next(&mut rx).await.1["data"]["users"].is_array());

    let (_, last) = next(&mut rx).await;
    assert_eq!(last["extensions"]["webhook"]["termination"]["reason"], "Subscription stopped due to delivery error");
    assert_eq!(call("DELETE", &format!("/api/webhook/{failed}"), serde_json::Value::Null).await.0, 200); // ended already: stopping is idempotent

    // unknown subscription
    let (status, _) =
        call("POST", "/api/webhook", serde_json::json!({ "subscription": "nope", "url": "http://x" })).await;

    assert_eq!(status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_methods_and_relation_depth() {
    use rumble_core::{Body, HttpRequest, RestConfig};

    async fn engine(name: &str, rest: RestConfig) -> rumble_core::Engine {
        let mut b = setup(name).await;
        expose(&mut b);

        let users = b.model("users").unwrap();
        let posts = b.model("posts").unwrap();
        b.abilities.allow(users, vec!["read".into()]);
        b.abilities.allow(posts, vec!["read".into()]);
        b.http.rest = Some(rest);
        b.finish().unwrap()
    }

    let flat = engine("rest_flat", RestConfig::default()).await;
    let deep = engine("rest_deep", RestConfig::default().relation_depth(1)).await;
    let call = |rumble: &rumble_core::Engine, method: &str, url: &str, body: &str| {
        let rumble = rumble.clone();
        let req = HttpRequest {
            method: method.into(),
            url: url.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        };

        async move {
            let res = rumble.handle(req, |_| async { Ok(Arc::new(()) as rumble_core::Ctx) }).await;
            let Body::Bytes(bytes) = res.body else { panic!("stream") };
            (res.status, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default())
        }
    };

    // QUERY takes the arguments as a body, GET as the query string
    let (status, body) = call(&flat, "QUERY", "/api/posts", r#"{"limit":1,"orderBy":{"id":"asc"}}"#).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["author"], serde_json::json!({ "id": "u1" }));

    let (status, body) = call(&flat, "GET", "/api/posts?limit=2", "").await;
    assert_eq!((status, body.as_array().unwrap().len()), (200, 2));
    assert_eq!(call(&flat, "POST", "/api/posts", "{}").await.0, 405);
    assert_eq!(call(&flat, "QUERY", "/api/posts", r#"{"nope":1}"#).await.0, 400);

    // one level of relations in full, then keys
    let (_, body) = call(&deep, "QUERY", "/api/post/p1", "").await;
    assert_eq!(body["author"]["firstName"], "Ada", "{body}");
    assert!(body["author"]["posts"][0].as_object().unwrap().keys().eq(["id"]), "{body}");

    let doc = flat.openapi();
    assert_eq!(doc["openapi"], "3.2.0");
    assert!(doc["paths"]["/api/posts"]["query"]["requestBody"].is_object());
    assert!(doc["paths"]["/api/posts"]["get"]["parameters"].is_array());
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_query_subscriptions_share_runs() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let mut b = setup("multiplex").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    // each caller sees its own user: the context decides the filter
    let r = b.abilities.allow(users, vec!["read".into()]);
    let (p, _) = filter_path::resolve(b.meta(), users, &["id"]).unwrap();
    b.abilities.set(
        r,
        Rule::Dynamic(Arc::new(move |rumble_core::Caller { ctx, .. }| {
            let id = ctx.downcast_ref::<String>().cloned().unwrap_or_default();
            let p = p.clone();
            Box::pin(async move {
                Ok(Grant::filter(filter::compare(p, filter::Op::Eq, toasty_core::stmt::Value::String(id))).into())
            })
        })),
    );

    let rumble = b.finish().unwrap();
    let query = r#"subscription { users(orderBy: {id: asc}) { id firstName } }"#;
    let as_user = |id: &str| rumble.execute_stream(rumble.session(Arc::new(id.to_string())), query);

    async fn next(
        s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>,
    ) -> Option<serde_json::Value> {
        let r = tokio::time::timeout(Duration::from_millis(800), s.next()).await.ok().flatten()?;
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        Some(serde_json::to_value(&r.data).unwrap())
    }

    let (mut a1, mut a2, mut b1) = (as_user("u1"), as_user("u1"), as_user("u2"));
    for s in [&mut a1, &mut a2, &mut b1] {
        next(s).await.expect("initial result");
    }

    // two callers with the same abilities share one group, the third has its own
    assert_eq!(rumble.shared_subscription_groups(), 2);
    // the groups make their own first run after the members joined; let
    // them finish, or a change below lands before it and that run is new
    tokio::time::sleep(Duration::from_millis(300)).await;

    // changes within the debounce window cause one run
    rumble.raw("update users set first_name = 'Ann' where id = 'u1'").await.unwrap();
    rumble.changed_rows("users", ChangeKind::Update, ["u1"]);
    rumble.raw("update users set first_name = 'Ana' where id = 'u1'").await.unwrap();
    rumble.changed_rows("users", ChangeKind::Update, ["u1"]);

    for s in [&mut a1, &mut a2] {
        assert_eq!(next(s).await.unwrap()["users"], serde_json::json!([{ "id": "u1", "firstName": "Ana" }]));
        assert!(next(s).await.is_none(), "one run for both changes");
    }

    // the other caller's result didn't change
    assert!(next(&mut b1).await.is_none());

    // groups end with their last member
    drop(a1);
    assert_eq!(rumble.shared_subscription_groups(), 2);
    drop(a2);
    drop(b1);
    assert_eq!(rumble.shared_subscription_groups(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn change_feed_follows_writes_from_elsewhere() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let url = database_url();
    let psql =
        |url: &str, sql: &str| std::process::Command::new("psql").arg(url).arg("-tAc").arg(sql).output().unwrap();

    let wal = String::from_utf8(psql(&url, "show wal_level").stdout).unwrap();
    assert_eq!(wal.trim(), "logical", "the change feed needs wal_level = logical");

    let slot = "rumble_rs_test_feed";
    psql(
        &url,
        &format!("select pg_drop_replication_slot('{slot}') from pg_replication_slots where slot_name = '{slot}'"),
    );

    let mut b = setup("feed").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    b.abilities.allow(users, vec!["read".into()]);

    b.change_feed = Some(rumble_core::change_feed::ChangeFeed {
        slot: slot.into(),
        interval: Duration::from_millis(50),
        ..Default::default()
    });

    let rumble = b.finish().unwrap();
    let mut stream =
        rumble.execute_stream(rumble.session(Arc::new(())), r#"subscription { user(id: "u2") { firstName } }"#);

    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&first.data).unwrap()["user"]["firstName"], "Bob");

    // wait until the slot is ready, then write from another connection, unannounced.
    // The slot is listed while Postgres still waits for open transactions (of the
    // tests running alongside); a write in that window is never decoded.
    let ready = format!(
        "select count(*) from pg_replication_slots where slot_name = '{slot}' and confirmed_flush_lsn is not null"
    );

    let mut is_ready = false;
    for _ in 0..200 {
        if String::from_utf8(psql(&url, &ready).stdout).unwrap().trim() == "1" {
            is_ready = true;
            break;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(is_ready, "the feed created its slot");
    psql(&replace_db(&url, "rumble_rs_test_feed"), "update users set first_name = 'Robert' where id = 'u2'");

    let next =
        tokio::time::timeout(Duration::from_secs(3), stream.next()).await.expect("the feed announced it").unwrap();

    assert_eq!(serde_json::to_value(&next.data).unwrap()["user"]["firstName"], "Robert");
    drop(stream);
    drop(rumble);
    tokio::time::sleep(Duration::from_millis(200)).await;
    psql(&url, &format!("select pg_drop_replication_slot('{slot}')"));
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_set_only_granted_columns_and_stay_in_scope() {
    let mut b = setup("update_checks").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    // u1 may change the title of its own posts, and nothing else
    let (owner, _) = filter_path::resolve(b.meta(), posts, &["ownerId"]).unwrap();
    let own = filter::compare(owner, filter::Op::Eq, toasty_core::stmt::Value::String("u1".into()));
    let r = b.abilities.allow(posts, vec!["update".into()]);
    b.abilities.set(
        r,
        Rule::Static(Grant {
            filter: Some(own.clone()),
            columns: Some(vec!["id".into(), "title".into()]),
            ..Default::default()
        }),
    );

    // and may hand over drafts' published flag only on its unpublished posts
    let (published, _) = filter_path::resolve(b.meta(), posts, &["published"]).unwrap();
    let draft = filter::and(vec![
        own.clone(),
        filter::compare(published, filter::Op::Eq, toasty_core::stmt::Value::Bool(false)),
    ]);
    let r = b.abilities.allow(posts, vec!["update".into()]);
    b.abilities.set(
        r,
        Rule::Static(Grant {
            filter: Some(draft),
            columns: Some(vec!["id".into(), "published".into()]),
            ..Default::default()
        }),
    );

    // `move` may change the owner, but rows must stay u1's
    let r = b.abilities.allow(posts, vec!["move".into()]);
    b.abilities.set(r, Rule::Static(Grant { filter: Some(own), ..Default::default() }));

    let rumble = b.finish().unwrap();
    let s = rumble.session(Arc::new(()));
    let (id, _) = filter_path::resolve(s.meta(), posts, &["id"]).unwrap();
    let by_id = |v: &str| filter::compare(id.clone(), filter::Op::Eq, toasty_core::stmt::Value::String(v.into()));
    let set = |pairs: &[(&str, serde_json::Value)]| {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<serde_json::Map<_, _>>()
    };

    let owner_of = |id: &'static str| {
        let rumble = rumble.clone();

        async move {
            let res = rumble
                .execute(
                    rumble.session(Arc::new(())),
                    format!(r#"{{ post(id: "{id}") {{ ownerId published title }} }}"#),
                )
                .await;

            serde_json::to_value(&res.data).unwrap()["post"].clone()
        }
    };

    // a column no grant exposes
    let err = s.update(posts, by_id("p1"), &set(&[("ownerId", "u2".into())]), "update").await.unwrap_err();
    assert!(err.message().contains("Not allowed to set `ownerId`"), "{}", err.message());
    assert_eq!(owner_of("p1").await["ownerId"], "u1");

    // a granted column
    let rows = s.update(posts, by_id("p1"), &set(&[("title", "T".into())]), "update").await.unwrap();
    assert_eq!(rows[0]["title"], "T");
    // a column granted on some rows only: p2 is a draft, p1 is not
    s.update(posts, by_id("p2"), &set(&[("published", true.into())]), "update").await.unwrap();

    let err = s.update(posts, by_id("p1"), &set(&[("published", false.into())]), "update").await.unwrap_err();
    assert!(err.message().contains("Not allowed to set `published`"), "{}", err.message());
    assert_eq!(owner_of("p1").await["published"], true);

    // a change that takes the row out of the caller's rows is undone
    let err = s.update(posts, by_id("p1"), &set(&[("ownerId", "u2".into())]), "move").await.unwrap_err();
    assert!(err.message().contains("Not allowed to move"), "{}", err.message());
    assert_eq!(owner_of("p1").await["ownerId"], "u1");

    // inside a transaction, the refused write is undone and the rest stays
    let tx = s.begin().await.unwrap();
    tx.session().update(posts, by_id("p1"), &set(&[("title", "In tx".into())]), "update").await.unwrap();
    assert!(tx.session().update(posts, by_id("p1"), &set(&[("ownerId", "u2".into())]), "move").await.is_err());
    tx.commit().await.unwrap();

    let p1 = owner_of("p1").await;
    assert_eq!((p1["title"].as_str(), p1["ownerId"].as_str()), (Some("In tx"), Some("u1")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_read_does_not_hold_up_equal_reads() {
    use std::future::Future;
    use std::task::Context;

    let mut b = setup("batch_cancel").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    let query = "{ posts { id title } }";
    // the first read of the statement goes away while it waits for others
    for polls in 1..6 {
        let mut first = Box::pin(rumble.execute(rumble.session(Arc::new(())), query));
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        for _ in 0..polls {
            if first.as_mut().poll(&mut cx).is_ready() {
                break;
            }
        }

        drop(first);

        let next = rumble.execute(rumble.session(Arc::new(())), query);
        let res = tokio::time::timeout(std::time::Duration::from_secs(3), next).await.expect("an equal read hung");
        assert!(res.errors.is_empty(), "{:?}", res.errors);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_query_subscriptions_follow_each_members_abilities() {
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let mut b = setup("multiplex_rights").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    // everybody reads published posts; an admin (looked up elsewhere, e.g.
    // in another service) reads all of them
    static ADMIN: AtomicBool = AtomicBool::new(false);
    let (published, _) = filter_path::resolve(b.meta(), posts, &["published"]).unwrap();
    let r = b.abilities.allow(posts, vec!["read".into()]);
    b.abilities.set(
        r,
        Rule::Dynamic(Arc::new(move |rumble_core::Caller { ctx, .. }| {
            let admin = ctx.downcast_ref::<String>().is_some_and(|u| u == "u1") && ADMIN.load(Ordering::SeqCst);
            let published = published.clone();

            Box::pin(async move {
                Ok(if admin {
                    rumble_core::Outcome::Allow
                } else {
                    Grant::filter(filter::compare(published, filter::Op::Eq, toasty_core::stmt::Value::Bool(true)))
                        .into()
                })
            })
        })),
    );

    let rumble = b.finish().unwrap();
    let query = r#"subscription { posts(orderBy: {id: asc}) { id } }"#;
    let as_user = |id: &str| rumble.execute_stream(rumble.session(Arc::new(id.to_string())), query);

    async fn next(s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>) -> Option<usize> {
        let r = tokio::time::timeout(Duration::from_millis(800), s.next()).await.ok().flatten()?;
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        Some(serde_json::to_value(&r.data).unwrap()["posts"].as_array().unwrap().len())
    }

    // u1 starts the group, u2 joins it: same abilities
    let mut first = as_user("u1");
    assert_eq!(next(&mut first).await, Some(2));

    let mut second = as_user("u2");
    assert_eq!(next(&mut second).await, Some(2));
    assert_eq!(rumble.shared_subscription_groups(), 1);

    // u1 becomes an admin: the group runs with u1's context
    ADMIN.store(true, Ordering::SeqCst);
    rumble.raw("update posts set title = 'x' where id = 'p1'").await.unwrap();
    rumble.changed_rows("posts", ChangeKind::Update, ["p1"]);

    let mut seen_by_second = vec![];
    while let Some(n) = next(&mut second).await {
        seen_by_second.push(n);
    }

    assert!(seen_by_second.iter().all(|n| *n == 2), "u2 saw another caller's rows: {seen_by_second:?}");

    let mut seen_by_first = vec![];
    while let Some(n) = next(&mut first).await {
        seen_by_first.push(n);
    }

    assert_eq!(seen_by_first.last(), Some(&3));
    ADMIN.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn cors_any_origin_stays_without_credentials() {
    let mut b = setup("cors_any").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.http.cors = Some(rumble_core::Cors::any().credentials());

    let err = b.finish().err().expect("`*` with credentials is refused");
    assert!(err.message().contains("credentials"), "{}", err.message());

    let mut b = setup("cors_any2").await;
    expose(&mut b);
    b.abilities.allow(users, vec!["read".into()]);
    b.http.cors = Some(rumble_core::Cors::any());

    let rumble = b.finish().unwrap();
    // browsers send cookies with WebSockets whatever CORS says
    assert!(!rumble.websocket_origin_allowed(Some("https://evil.example"), Some("api.example")));
    assert!(rumble.websocket_origin_allowed(Some("https://api.example"), Some("api.example")));
}

/// u1 may create and change its own posts' titles; the rows must stay u1's.
async fn own_posts(name: &str, atomic: bool) -> (rumble_core::Engine, toasty_core::schema::app::ModelId) {
    let mut b = setup(name).await;
    expose(&mut b);
    b.atomic_writes = atomic;

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let (owner, _) = filter_path::resolve(b.meta(), posts, &["ownerId"]).unwrap();
    let own = filter::compare(owner, filter::Op::Eq, toasty_core::stmt::Value::String("u1".into()));
    let r = b.abilities.allow(posts, vec!["create".into(), "update".into()]);
    b.abilities.set(r, Rule::Static(Grant { filter: Some(own), ..Default::default() }));
    (b.finish().unwrap(), posts)
}

fn row(pairs: &[(&str, serde_json::Value)]) -> serde_json::Map<String, serde_json::Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

async fn post_owner(rumble: &rumble_core::Engine, id: &str) -> serde_json::Value {
    let res = rumble
        .execute(
            rumble.session(Arc::new(())),
            format!(r#"{{ posts(where: {{id: {{eq: "{id}"}}}}) {{ ownerId title }} }}"#),
        )
        .await;

    serde_json::to_value(&res.data).unwrap()["posts"][0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_writes_in_one_transaction_are_undone_alone() {
    let (rumble, posts) = own_posts("tx_concurrent", true).await;
    let s = rumble.session(Arc::new(()));
    let tx = s.begin().await.unwrap();
    let ok =
        row(&[("id", "n1".into()), ("title", "kept".into()), ("published", true.into()), ("ownerId", "u1".into())]);

    let refused =
        row(&[("id", "n2".into()), ("title", "refused".into()), ("published", true.into()), ("ownerId", "u2".into())]);

    let (a, b) = futures_util::future::join(
        tx.session().insert(posts, &[refused], "create"),
        tx.session().insert(posts, &[ok], "create"),
    )
    .await;

    assert!(a.is_err() && b.is_ok(), "{a:?} {b:?}");
    tx.commit().await.unwrap();
    assert_eq!(post_owner(&rumble, "n1").await["title"], "kept");
    assert!(post_owner(&rumble, "n2").await.is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_writes_change_nothing() {
    let (rumble, posts) = own_posts("refused_writes", true).await;
    let s = rumble.session(Arc::new(()));
    let (id, _) = filter_path::resolve(s.meta(), posts, &["id"]).unwrap();
    let refused = row(&[("id", "n2".into()), ("published", true.into()), ("ownerId", "u2".into())]);
    assert!(s.insert(posts, &[refused], "create").await.is_err());
    assert!(post_owner(&rumble, "n2").await.is_null());

    let p1 = filter::compare(id.clone(), filter::Op::Eq, toasty_core::stmt::Value::String("p1".into()));
    let err = s
        .update(posts, p1.clone(), &row(&[("ownerId", "u2".into()), ("title", "moved".into())]), "update")
        .await
        .unwrap_err();

    assert!(err.message().contains("Not allowed to update"), "{}", err.message());

    let p1row = post_owner(&rumble, "p1").await;
    assert_eq!((p1row["ownerId"].as_str(), p1row["title"].as_str()), (Some("u1"), Some("A1")));

    // keys can't change: the rows are found by them afterwards
    let err = s.update(posts, p1, &row(&[("id", "p9".into())]), "update").await.unwrap_err();
    assert!(err.message().contains("primary key"), "{}", err.message());
}

#[tokio::test(flavor = "multi_thread")]
async fn ai_callers_share_query_subscription_runs() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let mut b = setup("multiplex_ai").await;
    expose(&mut b);

    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rumble = b.finish().unwrap();
    let query = r#"subscription { posts(orderBy: {id: asc}) { id title } }"#;
    let member = || rumble.execute_stream(rumble.session_via(Arc::new(()), rumble_core::Transport::Mcp), query);

    async fn next(
        s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>,
    ) -> Option<serde_json::Value> {
        let r = tokio::time::timeout(Duration::from_millis(800), s.next()).await.ok().flatten()?;
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        Some(serde_json::to_value(&r.data).unwrap())
    }

    let (mut a, mut c) = (member(), member());
    next(&mut a).await.unwrap();
    next(&mut c).await.unwrap();
    assert_eq!(rumble.shared_subscription_groups(), 1);

    for title in ["x", "y"] {
        rumble.raw(&format!("update posts set title = '{title}' where id = 'p1'")).await.unwrap();
        rumble.changed_rows("posts", ChangeKind::Update, ["p1"]);

        for s in [&mut a, &mut c] {
            assert_eq!(next(s).await.unwrap()["posts"][0]["title"], title);
        }

        // the members stay in their group
        assert_eq!(rumble.shared_subscription_groups(), 1);
    }
}
