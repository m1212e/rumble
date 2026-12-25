//! Changes between instances: the message format, a pubsub backend's
//! publishing and delivery (batched, own messages ignored, failures
//! reported), Postgres LISTEN/NOTIFY, and the change feed following writes
//! made outside rumble. Against Postgres: DATABASE_URL or the local dev
//! database (`wal_level = logical` for the change feed). Mostly engine level
//! (feature `internal`): the announcement hook and the instance id live there.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rumble::pubsub::{Change, ChangeKind, Deliver, Listening, PubSubBackend, key_text, pack, unpack};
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
async fn builder(url: &str) -> rumble::Builder {
    use rumble::{ObjectConfig, QueryConfig};

    let mut db = toasty::Db::builder();
    db.models(toasty::models!(User, Post));

    let db = db.build(rumble::sql_bridge::Bridge(PostgreSQL::new(url).unwrap())).await.unwrap();
    let mut b = rumble::Builder::new(db, &Default::default()).unwrap();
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
    rumble.inserted("posts", ["n1", "n2"]);
    rumble.updated("users", [7]);
    rumble.deleted("posts", [json!(["a", 1])]);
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
    async fn publish(&self, message: String) -> Result<(), rumble::Error> {
        let gate = self.gate.lock().unwrap().clone();
        self.published.lock().unwrap().push(message);

        if let Some(gate) = gate {
            gate.notified().await;
        }

        if self.fail_publish.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rumble::Error::new("the broker refused"));
        }

        Ok(())
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, rumble::Error> {
        if self.fail_subscribe.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rumble::Error::new("the broker is unreachable"));
        }

        *self.deliver.lock().unwrap() = Some(deliver);
        let lose = self.lose.clone();
        Ok(Box::pin(async move {
            lose.notified().await;
            Err(rumble::Error::new("the broker is gone"))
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
    b.schema.errors.report = Some(Arc::new(move |e: &rumble::Error| r.lock().unwrap().push(e.message().to_string())));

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

    rumble.updated("posts", ["p1"]);
    eventually("the first publish started", || memory.published.lock().unwrap().len() == 1).await;
    // while it is under way
    rumble.updated("posts", ["p2"]);
    rumble.updated("posts", ["p3", "p2"]);
    rumble.changed("users");
    rumble.inserted("posts", ["n1"]);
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

    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .pubsub(failing.clone())
        .on_error(move |e: &rumble::Error| r.lock().unwrap().push(e.message().to_string()))
        .build()
        .await
        .unwrap();

    b.abilities::<Post>().allow("read");
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    eventually("the subscription failure is reported", || {
        reports.lock().unwrap().iter().any(|m| m == "the broker is unreachable")
    })
    .await;

    rumble.changed("posts");

    eventually("the publish failure is reported", || reports.lock().unwrap().iter().any(|m| m == "the broker refused"))
        .await;

    // later changes are still tried
    failing.fail_publish.store(false, std::sync::atomic::Ordering::SeqCst);
    rumble.changed("users");
    eventually("the next publish went out", || failing.published.lock().unwrap().len() == 2).await;
    assert!(failing.published.lock().unwrap()[1].ends_with(":user"));
}

#[test]
fn a_pubsub_needs_a_runtime() {
    let url = database("pubsub_runtime");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut b = runtime.block_on(builder(&url));
    b.pubsub = Some(Arc::new(Memory::default()));

    let err = std::thread::spawn(move || b.finish().map(|_| ()).unwrap_err()).join().unwrap();
    assert_eq!(err.message(), "pubsub needs a tokio runtime: build the schema inside one");
}

// --------------------------------------------------- Postgres pubsub

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_keeps_to_its_channel() {
    use rumble::pubsub::PostgresPubSub;

    let url = database("pg_channels");
    let err = PostgresPubSub::connect("postgresql://postgres:wrong@localhost:1/none").await.err().unwrap();
    assert!(err.message().starts_with("postgres pubsub:"), "{}", err.message());

    // a channel name that needs quoting
    let channel = r#"rumble_rs_test_api "quoted""#;
    let listener = Arc::new(PostgresPubSub::connect(&url).await.unwrap().channel(channel));
    let same = PostgresPubSub::connect(&url).await.unwrap().channel(channel);
    let other = PostgresPubSub::connect(&url).await.unwrap().channel("rumble_rs_test_api_other");
    let got: Log = Default::default();
    let deliver: Deliver = Arc::new(record(&got));
    let listening = tokio::spawn({
        let listener = listener.clone();
        let deliver = deliver.clone();
        async move { listener.subscribe(deliver).await?.await }
    });

    // LISTEN runs inside subscribe: publish until it is heard
    let mut heard = false;
    for _ in 0..100 {
        same.publish("hello".into()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        if !got.lock().unwrap().is_empty() {
            heard = true;
            break;
        }
    }

    assert!(heard, "the listener hears its channel");
    other.publish("elsewhere".into()).await.unwrap();
    listener.publish("own".into()).await.unwrap();
    eventually("its own message came back", || got.lock().unwrap().iter().any(|m| m == "own")).await;
    assert!(got.lock().unwrap().iter().all(|m| m == "hello" || m == "own"), "{got:?}");

    // one subscription per connection
    let again = listener.subscribe(deliver).await.err().unwrap();
    assert_eq!(again.message(), "PostgresPubSub is already subscribed");
    listening.abort();
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_connects_again() {
    use rumble::pubsub::PostgresPubSub;

    let url = database("pg_lost");
    let pubsub = PostgresPubSub::connect(&url).await.unwrap().channel("rumble_rs_test_lost");
    let got: Log = Default::default();
    let deliver: Deliver = Arc::new(record(&got));

    let kill = || {
        psql(
            &url,
            "select pg_terminate_backend(pid) from pg_stat_activity where query ilike '%rumble_rs_test_lost%' and pid <> pg_backend_pid()",
        )
    };

    let lost = pubsub.subscribe(deliver.clone()).await.unwrap();
    kill();
    let error = tokio::time::timeout(Duration::from_secs(3), lost).await.unwrap().unwrap_err();
    assert_eq!(error.message(), "postgres pubsub: connection lost");

    // publishing connects again, and subscribing uses the same connection
    pubsub.publish("before".into()).await.unwrap();
    let listening = tokio::spawn(pubsub.subscribe(deliver).await.unwrap());
    pubsub.publish("after".into()).await.unwrap();
    eventually("it hears again", || got.lock().unwrap().iter().any(|m| m == "after")).await;
    listening.abort();
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_carries_changes_between_engines() {
    use rumble::pubsub::PostgresPubSub;

    let url = database("pg_engines");
    let channel = "rumble_rs_test_api_engines";
    let engine = |instance: &'static str| {
        let url = url.clone();

        async move {
            let mut b = builder(&url).await;
            b.instance = instance.into();

            let pubsub = PostgresPubSub::connect(&url).await.unwrap().channel(channel);
            b.pubsub = Some(Arc::new(pubsub));
            b.finish().unwrap()
        }
    };

    let (a, b) = (engine("a").await, engine("b").await);
    let mut live =
        a.execute_stream(a.session(Arc::new(())), r#"subscription { posts(orderBy: {id: asc}) { id title } }"#);

    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["posts"].as_array().unwrap().len(), 3);
    tokio::time::sleep(Duration::from_millis(300)).await; // both listening

    let s = b.session(Arc::new(()));
    let tx = s.begin().await.unwrap();
    psql(&url, "update posts set title = 'from b' where id = 'p3'");
    b.updated("posts", ["p3"]);
    tx.commit().await.unwrap();

    let changed = next(&mut live, Duration::from_secs(3)).await.expect("b's change reached a");
    assert_eq!(changed["data"]["posts"][2], json!({ "id": "p3", "title": "from b" }));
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

    b.change_feed =
        Some(rumble::change_feed::ChangeFeed { slot: slot.into(), interval_ms: 50.0, schema: Some("public".into()) });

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

#[tokio::test(flavor = "multi_thread")]
async fn the_change_feed_stops_when_its_slot_is_dropped() {
    let url = database("feed_dropped");
    let slot = "rumble_rs_test_api_feed_dropped";
    drop_slot(&url, slot);

    let reports: Log = Default::default();
    let mut b = builder(&url).await;
    b.schema.errors.report = Some(Arc::new({
        let reports = reports.clone();
        move |e: &rumble::Error| reports.lock().unwrap().push(e.message().to_string())
    }));

    b.change_feed = Some(rumble::change_feed::ChangeFeed { slot: slot.into(), interval_ms: 20.0, schema: None });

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
        move |e: &rumble::Error| reports.lock().unwrap().push(e.message().to_string())
    }));

    // not a valid slot name
    b.change_feed =
        Some(rumble::change_feed::ChangeFeed { slot: "Not-A-Slot!".into(), interval_ms: 10.0, schema: None });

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
    let feed = rumble::change_feed::ChangeFeed::default();
    assert_eq!((feed.slot.as_str(), feed.interval_ms, feed.schema), ("rumble_changes", 500.0, None));

    let feed: rumble::change_feed::ChangeFeed = serde_json::from_value(json!({ "intervalMs": 20 })).unwrap();
    assert_eq!((feed.slot.as_str(), feed.interval_ms), ("rumble_changes", 20.0));
}

/// The instance with its schema built (configuration errors fail the test).
fn built(r: rumble::Rumble) -> rumble::Rumble {
    r.build().unwrap();
    r
}
