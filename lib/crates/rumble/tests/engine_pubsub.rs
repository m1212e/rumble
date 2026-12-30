//! Changes between instances: the message format, a pubsub backend's
//! publishing and delivery (batched, own messages ignored, failures
//! reported), and the change feed following writes made outside rumble. Against Postgres: DATABASE_URL or the local dev
//! database (`wal_level = logical` for the change feed).

#[path = "engine/mod.rs"]
mod common;
#[path = "engine/json_rows.rs"]
mod json_rows;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use json_rows::JsonRows;
use rumble::engine::pubsub::{Change, ChangeKind, Deliver, Listening, PubSubBackend, key_text, pack, unpack};
use serde_json::json;
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "users"]
struct User {
    #[key]
    id: String,
    name: String,
    #[has_many(pair = owner)]
    posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "posts"]
struct Post {
    #[key]
    id: String,
    title: String,
    published: bool,
    #[index]
    owner_id: String,
    #[belongs_to(key = owner_id, references = id)]
    owner: toasty::Deferred<User>,
}

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

fn psql(url: &str, sql: &str) -> String {
    let out = std::process::Command::new("psql").arg(url).arg("-tAc").arg(sql).output().unwrap();
    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A fresh, seeded database; its URL.
fn database(name: &str) -> String {
    let url = database_url();
    let db = format!("rumble_rs_test_api_{name}");
    psql(&url, &format!("drop database if exists {db} with (force)"));
    psql(&url, &format!("create database {db}"));

    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    psql(
        &url,
        "create table users (id text primary key, name text not null);
        create table posts (id text primary key, title text not null, published bool not null, owner_id text not null references users(id));
        create table unrelated (id text primary key);
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');",
    );

    url
}

type Log = Arc<Mutex<Vec<String>>>;

/// The engine below the Rust API (as the wasm crate drives it): users and
/// posts readable by everyone. The pubsub plumbing (`on_change`, `notify`,
/// the instance id) lives at this level.
async fn builder(url: &str) -> rumble::engine::Builder {
    use rumble::engine::{ObjectConfig, QueryConfig};

    let mut db = toasty::Db::builder();
    db.models(toasty::models!(User, Post));

    let db = db.build(rumble::engine::sql_bridge::Bridge(PostgreSQL::new(url).unwrap())).await.unwrap();
    let mut b = rumble::engine::Builder::new(db, common::runtime()).unwrap();
    let (users, posts) = (b.model("user").unwrap(), b.model("post").unwrap());
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.objects.push(ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(QueryConfig::new(posts));
    b
}

fn record(log: &Log) -> impl Fn(&str) + Send + Sync + 'static {
    let log = log.clone();
    move |m: &str| log.lock().unwrap().push(m.to_string())
}

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..100 {
        if ok() {
            return;
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    panic!("timed out waiting until {what}");
}

async fn next(
    s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>,
    wait: Duration,
) -> Option<serde_json::Value> {
    tokio::time::timeout(wait, s.next()).await.ok().flatten().map(|r| serde_json::to_value(r).unwrap())
}

// ------------------------------------------------------ message format

fn rows(model: &str, kind: ChangeKind, keys: &[&str]) -> Change {
    Change { model: model.into(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
}

#[test]
fn changes_encode_and_decode() {
    for kind in [ChangeKind::Insert, ChangeKind::Update, ChangeKind::Delete] {
        let c = rows("post", kind, &["p1", "p2"]);
        assert_eq!(Change::decode(&c.encode()), c);
    }

    assert_eq!(rows("post", ChangeKind::Insert, &["p1"]).encode(), r#"post;insert;["p1"]"#);
    assert_eq!(Change::any("post").encode(), "post");
    // what can't be read means any row
    assert_eq!(Change::decode("post;upsert;[\"p1\"]"), Change::any("post"));
    assert_eq!(Change::decode("post;update;p1"), Change::any("post"));
    assert_eq!(Change::decode("post;update"), Change::any("post"));
    assert_eq!(Change::decode(""), Change::any(""));
    // keys keep their `;`
    assert_eq!(Change::decode(r#"post;delete;["a;b"]"#), rows("post", ChangeKind::Delete, &["a;b"]));

    assert_eq!(key_text(&[json!("p1")]), "p1");
    assert_eq!(key_text(&[json!(42)]), "42");
    assert_eq!(key_text(&[json!(true)]), "true");
    assert_eq!(key_text(&[json!("a"), json!(1)]), r#"["a","1"]"#, "composite keys as a JSON array of texts");
}

#[test]
fn packing_merges_per_model_and_kind() {
    let messages = pack(
        "i1",
        [
            r#"post;insert;["n1"]"#,
            r#"post;insert;["n2","n1"]"#,
            r#"post;update;["p1"]"#,
            r#"user;update;["u1"]"#,
            "user", // any user: takes the place of u1's update, and of later user changes
            r#"user;delete;["u2"]"#,
        ]
        .map(String::from),
    );

    assert_eq!(messages, ["i1:post;insert;[\"n1\",\"n2\"]\npost;update;[\"p1\"]\nuser"]);

    // a keyless change coming last takes in what came before
    let messages = pack("i1", [r#"post;insert;["n1"]"#, r#"user;update;["u1"]"#, "post"].map(String::from));
    assert_eq!(messages, ["i1:user;update;[\"u1\"]\npost"]);
    assert!(pack("i1", Vec::<String>::new()).is_empty());
}

#[test]
fn unpacking_skips_empty_lines() {
    let changes: Vec<Change> = unpack("post\n\nuser;delete;[\"u1\"]\n").collect();
    assert_eq!(changes, [Change::any("post"), rows("user", ChangeKind::Delete, &["u1"])]);
    assert_eq!(unpack("").count(), 0);
}

#[test]
fn too_many_keys_go_out_as_any_row_and_messages_split() {
    // one change too long for NOTIFY: any row of the model
    let keys: Vec<String> = (0..2000).map(|i| format!("key-{i}")).collect();
    let long = Change { model: "post".into(), rows: Some((ChangeKind::Update, keys)) };
    assert_eq!(pack("i", [long.encode()]), ["i:post"]);

    // many models: several messages, none over the limit, every change once
    let many: Vec<String> = (0..1500).map(|i| format!("model{i};update;[\"k\"]")).collect();
    let messages = pack("inst", many);
    assert!(messages.len() > 1);
    assert!(messages.iter().all(|m| m.len() <= 7000 && m.starts_with("inst:")));

    let back: Vec<Change> =
        messages.iter().flat_map(|m| unpack(m.split_once(':').unwrap().1).collect::<Vec<_>>()).collect();

    assert_eq!(back.len(), 1500);
    assert_eq!(back[1499], rows("model1499", ChangeKind::Update, &["k"]));
}

// ------------------------------------------------- announcing changes

#[tokio::test(flavor = "multi_thread")]
async fn announcements_name_models_by_table_or_model() {
    let url = database("announce");
    let mut b = builder(&url).await;
    let log: Log = Default::default();
    b.on_change = Some(Arc::new(record(&log)));

    let rumble = b.finish().unwrap();
    rumble.changed("posts"); // the table
    rumble.changed("user"); // the model
    rumble.changed("elsewhere"); // neither: as given
    rumble.changed_rows("posts", ChangeKind::Insert, ["n1", "n2"]);
    rumble.changed_rows("users", ChangeKind::Update, [7]);
    rumble.changed_rows("posts", ChangeKind::Delete, [json!(["a", 1])]);
    rumble.changed_rows("post", ChangeKind::Delete, Vec::<String>::new());

    assert_eq!(
        log.lock().unwrap().as_slice(),
        [
            "post",
            "user",
            "elsewhere",
            r#"post;insert;["n1","n2"]"#,
            r#"user;update;["7"]"#,
            r#"post;delete;["[\"a\",\"1\"]"]"#,
            "post;delete;[]",
        ]
    );

    // notify delivers here only: nothing forwarded
    rumble.notify("post\nuser");
    assert_eq!(log.lock().unwrap().len(), 7);
}

/// A backend in memory: records what is published and lets the test deliver.
#[derive(Clone, Default)]
struct Memory {
    published: Log,
    deliver: Arc<Mutex<Option<Deliver>>>,

    /// Publishing waits for this while set.
    gate: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,

    fail_publish: Arc<std::sync::atomic::AtomicBool>,
    fail_subscribe: Arc<std::sync::atomic::AtomicBool>,

    /// Ends the connection with an error.
    lose: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl PubSubBackend for Memory {
    async fn publish(&self, message: String) -> Result<(), rumble::engine::Error> {
        let gate = self.gate.lock().unwrap().clone();
        self.published.lock().unwrap().push(message);

        if let Some(gate) = gate {
            gate.notified().await;
        }

        if self.fail_publish.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rumble::engine::Error::new("the broker refused"));
        }

        Ok(())
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, rumble::engine::Error> {
        if self.fail_subscribe.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rumble::engine::Error::new("the broker is unreachable"));
        }

        *self.deliver.lock().unwrap() = Some(deliver);
        let lose = self.lose.clone();
        Ok(Box::pin(async move {
            lose.notified().await;
            Err(rumble::engine::Error::new("the broker is gone"))
        }))
    }
}

/// While the broker is away changes go missing, so what is subscribed runs
/// again once it is back.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_broker_is_subscribed_again() {
    use std::sync::atomic::Ordering::SeqCst;

    let url = database("pubsub_lost");
    let memory = Memory::default();
    let reports: Log = Default::default();
    let r = reports.clone();

    let mut b = builder(&url).await;
    b.pubsub = Some(Arc::new(memory.clone()));
    b.schema.errors.report =
        Some(Arc::new(move |e: &rumble::engine::Error| r.lock().unwrap().push(e.message().to_string())));

    let rumble = b.finish().unwrap();
    let mut live = rumble.execute_stream(rumble.session(Arc::new(())), r#"subscription { post(id: "p1") { title } }"#);
    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["post"]["title"], "A1");
    eventually("the backend is subscribed", || memory.deliver.lock().unwrap().is_some()).await;

    memory.deliver.lock().unwrap().take();
    memory.fail_subscribe.store(true, SeqCst);
    memory.lose.notify_one();
    eventually("it was tried again", || reports.lock().unwrap().len() == 2).await;
    psql(&url, "update posts set title = 'missed' where id = 'p1'");
    // more attempts fail the same way
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(*reports.lock().unwrap(), ["the broker is gone", "the broker is unreachable"]);

    memory.fail_subscribe.store(false, SeqCst);
    assert_eq!(next(&mut live, Duration::from_secs(5)).await.unwrap()["data"]["post"]["title"], "missed");
    assert!(memory.deliver.lock().unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_from_other_instances_reach_query_subscriptions() {
    let url = database("deliver");
    let memory = Memory::default();
    let mut b = builder(&url).await;
    b.instance = "me".into();
    b.pubsub = Some(Arc::new(memory.clone()));

    let rumble = b.finish().unwrap();
    let mut live = rumble.execute_stream(rumble.session(Arc::new(())), r#"subscription { post(id: "p1") { title } }"#);
    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["post"]["title"], "A1");
    eventually("the backend is subscribed", || memory.deliver.lock().unwrap().is_some()).await;

    let deliver = memory.deliver.lock().unwrap().clone().unwrap();

    psql(&url, "update posts set title = 'changed' where id = 'p1'");
    // its own messages, and ones it can't read, are ignored
    deliver("me:post;update;[\"p1\"]");
    deliver("post;update;[\"p1\"]");
    assert!(next(&mut live, Duration::from_millis(400)).await.is_none(), "nothing for this instance");
    deliver("other:user\npost;update;[\"p2\",\"p1\"]");
    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["post"]["title"], "changed");

    // once the engine is gone, deliveries go nowhere
    drop(live);
    drop(rumble);
    deliver("other:post");
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_made_during_a_publish_go_out_together() {
    let url = database("batching");
    let memory = Memory::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    *memory.gate.lock().unwrap() = Some(gate.clone());

    let mut b = builder(&url).await;
    b.instance = "inst".into();
    b.pubsub = Some(Arc::new(memory.clone()));

    let log: Log = Default::default();
    b.on_change = Some(Arc::new(record(&log)));

    let rumble = b.finish().unwrap();

    rumble.changed_rows("posts", ChangeKind::Update, ["p1"]);
    eventually("the first publish started", || memory.published.lock().unwrap().len() == 1).await;
    // while it is under way
    rumble.changed_rows("posts", ChangeKind::Update, ["p2"]);
    rumble.changed_rows("posts", ChangeKind::Update, ["p3", "p2"]);
    rumble.changed("users");
    rumble.changed_rows("posts", ChangeKind::Insert, ["n1"]);
    *memory.gate.lock().unwrap() = None;
    gate.notify_one();
    eventually("the rest went out", || memory.published.lock().unwrap().len() == 2).await;

    assert_eq!(
        memory.published.lock().unwrap().as_slice(),
        ["inst:post;update;[\"p1\"]", "inst:post;update;[\"p2\",\"p3\"]\nuser\npost;insert;[\"n1\"]"]
    );

    // the host's own hook still sees each change
    assert_eq!(log.lock().unwrap().len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn pubsub_failures_are_reported() {
    let url = database("pubsub_failures");
    let reports: Log = Default::default();
    let r = reports.clone();
    let failing = Memory::default();
    failing.fail_subscribe.store(true, std::sync::atomic::Ordering::SeqCst);
    failing.fail_publish.store(true, std::sync::atomic::Ordering::SeqCst);

    let mut b = builder(&url).await;
    b.pubsub = Some(Arc::new(failing.clone()));
    b.schema.errors.report = Some(Arc::new(move |e| r.lock().unwrap().push(e.message().to_string())));
    let rumble = b.finish().unwrap();

    eventually("the subscription failure is reported", || {
        reports.lock().unwrap().iter().any(|m| m == "the broker is unreachable")
    })
    .await;

    rumble.changed("posts");

    eventually("the publish failure is reported", || reports.lock().unwrap().iter().any(|m| m == "the broker refused"))
        .await;

    // later changes are still tried, and the failed one again
    failing.fail_publish.store(false, std::sync::atomic::Ordering::SeqCst);
    let failed = failing.published.lock().unwrap().len();
    rumble.changed("users");

    eventually("both changes went out", || {
        let published = failing.published.lock().unwrap();
        let sent: Vec<_> = published[failed..].iter().filter_map(|m| m.split_once(':')).collect();
        ["post", "user"].iter().all(|model| sent.iter().any(|(_, changes)| changes.lines().any(|c| c == *model)))
    })
    .await;
}

/// An engine whose broker is `memory`, and a subscription to post `p1`.
async fn instance(url: &str, name: &str, memory: &Memory) -> rumble::engine::Engine {
    let mut b = builder(url).await;
    b.instance = name.into();
    b.pubsub = Some(Arc::new(memory.clone()));
    let rumble = b.finish().unwrap();
    eventually("the backend is subscribed", || memory.deliver.lock().unwrap().is_some()).await;
    rumble
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_name_may_hold_any_text() {
    let url = database("instance_names");
    let (ours, theirs) = (Memory::default(), Memory::default());
    let writer = instance(&url, "app:1%3A\nposts", &ours).await;
    let reader = instance(&url, "app:2", &theirs).await;
    let query = r#"subscription { post(id: "p1") { title } }"#;
    let mut own = writer.execute_stream(writer.session(Arc::new(())), query);
    let mut other = reader.execute_stream(reader.session(Arc::new(())), query);
    for live in [&mut own, &mut other] {
        assert_eq!(next(live, Duration::from_secs(2)).await.unwrap()["data"]["post"]["title"], "A1");
    }

    // announced as another instance's change, without a run of its own
    let message = pack("app:1%3A\nposts", [r#"post;update;["p1"]"#.to_string()]).remove(0);
    psql(&url, "update posts set title = 'changed' where id = 'p1'");
    let send = |memory: &Memory| (memory.deliver.lock().unwrap().clone().unwrap())(&message);
    send(&ours);
    assert!(next(&mut own, Duration::from_millis(400)).await.is_none(), "its own message came back");
    send(&theirs);
    assert_eq!(next(&mut other, Duration::from_secs(2)).await.unwrap()["data"]["post"]["title"], "changed");
}

/// A foreign key deletes the posts of a deleted user, and the notes on them.
#[tokio::test(flavor = "multi_thread")]
async fn rows_a_foreign_key_deletes_along_are_announced() {
    let url = database("deleted_along");
    psql(
        &url,
        "alter table posts drop constraint posts_owner_id_fkey;
        alter table posts add foreign key (owner_id) references users(id) on delete cascade;",
    );

    let mut b = builder(&url).await;
    let users = b.model("user").unwrap();
    b.abilities.allow(users, vec!["delete".into()]);
    let log: Log = Default::default();
    b.on_change = Some(Arc::new(record(&log)));
    let rumble = b.finish().unwrap();

    let query = "subscription { posts(orderBy: { id: asc }) { id } }";
    let mut live = rumble.execute_stream(rumble.session(Arc::new(())), query);
    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["posts"].as_array().unwrap().len(), 3);

    let ada = User::fields().id().eq("u1").into();
    rumble.session(Arc::new(())).delete(users, ada, "delete").await.unwrap();
    assert_eq!(log.lock().unwrap().as_slice(), [r#"user;delete;["u1"]"#, "post"]);
    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["posts"], json!([{ "id": "p3" }]));
}

// -------------------------------------------------------- change feed

fn drop_slot(url: &str, slot: &str) {
    psql(
        url,
        &format!("select pg_drop_replication_slot(slot_name) from pg_replication_slots where slot_name = '{slot}'"),
    );
}

/// Waits until the slot decodes what is written from now on.
async fn slot_ready(url: &str, slot: &str) {
    let ready = format!(
        "select count(*) from pg_replication_slots where slot_name = '{slot}' and confirmed_flush_lsn is not null"
    );

    for _ in 0..400 {
        if psql(url, &ready) == "1" {
            return;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    panic!("the slot {slot} never became ready");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_announces_rows_by_kind_and_key() {
    let url = database("feed_kinds");
    assert_eq!(psql(&url, "show wal_level"), "logical", "the change feed needs wal_level = logical");

    let slot = "rumble_rs_test_api_feed_kinds";
    drop_slot(&url, slot);

    let mut b = builder(&url).await;
    let log: Log = Default::default();
    b.on_change = Some(Arc::new(record(&log)));

    b.change_feed = Some(rumble::engine::change_feed::ChangeFeed {
        slot: slot.into(),
        interval: Duration::from_millis(50),
        schema: Some("public".into()),
    });

    let rumble = b.finish().unwrap();
    slot_ready(&url, slot).await;

    psql(&url, "insert into posts values ('n1', 'it''s new', true, 'u1')");
    psql(&url, "update posts set title = 'x' where id = 'p2'");
    psql(&url, "update posts set id = 'p9' where id = 'p1'");
    psql(&url, "delete from posts where id = 'p3'");
    psql(&url, "insert into unrelated values ('z')");

    // a table of the same name in another schema is not the model's
    psql(
        &url,
        "create schema other; create table other.posts (id text primary key); insert into other.posts values ('o1')",
    );

    let mut seen: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = Default::default();
    eventually("every write was announced", || {
        for line in log.lock().unwrap().iter() {
            let c = Change::decode(line);
            let (kind, keys) = c.rows.unwrap();
            seen.entry(format!("{};{kind:?}", c.model)).or_default().extend(keys);
        }

        seen.get("post;Delete").is_some_and(|k| k.contains("p3"))
    })
    .await;

    let expected: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = [
        ("post;Insert", vec!["n1"]),
        // changing the key changes both rows
        ("post;Update", vec!["p1", "p2", "p9"]),
        ("post;Delete", vec!["p3"]),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.into_iter().map(String::from).collect()))
    .collect();

    assert_eq!(seen, expected, "tables of no model, or in other schemas, are left out");

    // a truncate concerns any row
    log.lock().unwrap().clear();
    psql(&url, "truncate posts");
    eventually("the truncate was announced", || log.lock().unwrap().iter().any(|l| l == "post")).await;
    // a delete that names no key (no replica identity): any row
    psql(&url, "alter table users replica identity nothing; delete from users where id = 'u2'");
    eventually("the keyless delete was announced", || log.lock().unwrap().iter().any(|l| l == "user")).await;
    drop(rumble);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop_slot(&url, slot);
}

/// Postgres can't answer more than 1 GB, and the slot moves on regardless.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_names_no_rows_of_a_large_write() {
    let url = database("feed_large");
    let slot = "rumble_rs_test_api_feed_large";
    drop_slot(&url, slot);

    let mut b = builder(&url).await;
    let log: Log = Default::default();
    b.on_change = Some(Arc::new(record(&log)));
    b.change_feed = Some(rumble::engine::change_feed::ChangeFeed {
        slot: slot.into(),
        interval: Duration::from_millis(50),
        schema: None,
    });

    let rumble = b.finish().unwrap();
    slot_ready(&url, slot).await;

    // a row with a long text, beside a short one
    psql(
        &url,
        "update posts set title = case id when 'p1' then repeat('x', 5000) else 'short' end where id in ('p1', 'p2')",
    );
    eventually("the long row was announced", || !log.lock().unwrap().is_empty()).await;
    assert_eq!(std::mem::take(&mut *log.lock().unwrap()), ["post"]);

    psql(&url, "insert into users select 'many' || n, 'x' from generate_series(1, 10000) n");
    eventually("the largest write with rows was announced", || !log.lock().unwrap().is_empty()).await;
    // too many keys for one message
    let sent = std::mem::take(&mut *log.lock().unwrap());
    assert_eq!(sent, ["user"]);

    psql(
        &url,
        "begin; insert into users select 'more' || n, 'x' from generate_series(1, 10000) n;
        update posts set title = 'y' where id = 'p3'; commit",
    );
    eventually("the larger write was announced", || log.lock().unwrap().len() == 2).await;
    let mut sent = std::mem::take(&mut *log.lock().unwrap());
    sent.sort();
    assert_eq!(sent, ["post", "user"], "a post changed in the same transaction is not lost");

    drop(rumble);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop_slot(&url, slot);
}

/// Postgres fails to decode some transactions every time, next to a change of
/// the schema for example. A function of the same name does so here.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_skips_what_postgres_cannot_decode() {
    let url = database("feed_undecodable");
    let slot = "rumble_rs_test_api_feed_undecodable";
    drop_slot(&url, slot);

    psql(
        &url,
        r#"create schema broken;
        create table broken.before (lsn pg_lsn);
        create function broken.pg_logical_slot_get_changes(slot name, upto pg_lsn, n int, variadic options text[])
            returns table (lsn pg_lsn, xid xid, data text) language plpgsql as $$ begin
                if exists (select from broken.before b, pg_replication_slots s
                    where s.slot_name = slot and s.confirmed_flush_lsn < b.lsn) then
                    raise 'could not map filenumber "base/5/1" to relation OID';
                end if;
                return query select * from pg_catalog.pg_logical_slot_get_changes(slot, upto, n, variadic options);
            end $$"#,
    );

    let separator = if url.contains('?') { '&' } else { '?' };
    let mut b = builder(&format!("{url}{separator}options=-c%20search_path%3Dbroken%2Cpublic%2Cpg_catalog")).await;
    let (log, reports) = (Log::default(), Log::default());
    b.on_change = Some(Arc::new(record(&log)));
    b.schema.errors.report = Some(Arc::new({
        let reports = reports.clone();
        move |e: &rumble::engine::Error| reports.lock().unwrap().push(e.message().to_string())
    }));
    b.change_feed = Some(rumble::engine::change_feed::ChangeFeed {
        slot: slot.into(),
        interval: Duration::from_millis(50),
        schema: Some("public".into()),
    });

    let rumble = b.finish().unwrap();
    slot_ready(&url, slot).await;

    psql(
        &url,
        "begin; update posts set title = 'x' where id = 'p1';
        insert into broken.before values (pg_current_wal_insert_lsn() + 50); commit",
    );

    eventually("any row may have changed", || log.lock().unwrap().len() == 2).await;
    let mut sent = std::mem::take(&mut *log.lock().unwrap());
    sent.sort();
    assert_eq!(sent, ["post", "user"]);
    assert_eq!(
        *reports.lock().unwrap(),
        [r#"change feed: db error: ERROR: could not map filenumber "base/5/1" to relation OID"#]
    );

    psql(&url, "update posts set title = 'y' where id = 'p2'");
    eventually("the feed goes on", || !log.lock().unwrap().is_empty()).await;
    assert_eq!(*log.lock().unwrap(), [r#"post;update;["p2"]"#]);

    drop(rumble);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop_slot(&url, slot);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_stops_when_its_slot_is_dropped() {
    let url = database("feed_dropped");
    let slot = "rumble_rs_test_api_feed_dropped";
    drop_slot(&url, slot);

    let reports: Log = Default::default();
    let mut b = builder(&url).await;
    b.schema.errors.report = Some(Arc::new({
        let reports = reports.clone();
        move |e: &rumble::engine::Error| reports.lock().unwrap().push(e.message().to_string())
    }));

    b.change_feed = Some(rumble::engine::change_feed::ChangeFeed {
        slot: slot.into(),
        interval: Duration::from_millis(20),
        schema: None,
    });

    let rumble = b.finish().unwrap();
    slot_ready(&url, slot).await;

    // dropped on purpose (it may be busy reading for a moment)
    let mut dropped = false;
    for _ in 0..100 {
        let out = std::process::Command::new("psql")
            .arg(&url)
            .arg("-tAc")
            .arg(format!("select pg_drop_replication_slot('{slot}')"))
            .output()
            .unwrap();

        if out.status.success() {
            dropped = true;
            break;
        }

        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert!(dropped);

    eventually("the feed reports that it stopped", || {
        reports.lock().unwrap().iter().any(|m| m.starts_with("change feed: ") && m.ends_with("does not exist; stopped"))
    })
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;

    let count = format!("select count(*) from pg_replication_slots where slot_name = '{slot}'");
    assert_eq!(psql(&url, &count), "0", "no new slot holds back WAL");
    assert_eq!(reports.lock().unwrap().len(), 1, "{reports:?}");
    drop(rumble);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_feed_that_cannot_start_says_so_once() {
    let url = database("feed_invalid");
    let reports: Log = Default::default();
    let mut b = builder(&url).await;
    b.schema.errors.report = Some(Arc::new({
        let reports = reports.clone();
        move |e: &rumble::engine::Error| reports.lock().unwrap().push(e.message().to_string())
    }));

    // not a valid slot name
    b.change_feed = Some(rumble::engine::change_feed::ChangeFeed {
        slot: "Not-A-Slot!".into(),
        interval: Duration::from_millis(10),
        schema: None,
    });

    let rumble = b.finish().unwrap();
    eventually("the failure is reported", || !reports.lock().unwrap().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let reports = reports.lock().unwrap();
    assert_eq!(reports.len(), 1, "it stops instead of retrying: {reports:?}");
    assert!(reports[0].starts_with("change feed: ") && reports[0].contains("Not-A-Slot!"), "{reports:?}");
    drop(rumble);
}

#[test]
fn change_feed_defaults() {
    let feed = rumble::engine::change_feed::ChangeFeed::default();
    assert_eq!((feed.slot.as_str(), feed.interval, feed.schema), ("rumble_changes", Duration::from_millis(500), None));
}
