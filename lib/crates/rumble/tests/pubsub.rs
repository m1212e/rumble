//! Postgres LISTEN/NOTIFY between instances, against DATABASE_URL or the local
//! dev database.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rumble::async_graphql;
use rumble::pubsub::{Deliver, PostgresPubSub, PubSubBackend};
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

#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_keeps_to_its_channel() {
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

#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_connects_again() {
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

#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub_carries_changes_between_instances() {
    let url = database("pg_engines");
    let channel = "rumble_rs_test_api_engines";
    let instance = || async {
        let pubsub = PostgresPubSub::connect(&url).await.unwrap().channel(channel);
        let b = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(&url).unwrap())
            .pubsub(pubsub)
            .connect()
            .await
            .unwrap();

        b.abilities::<Post>().allow("read");
        b.implement_object::<Post>();
        b.implement_query::<Post>();
        b.build().unwrap();
        b
    };

    let (a, b) = (instance().await, instance().await);
    let mut live =
        a.execute_stream(a.session(Arc::new(())), r#"subscription { posts(orderBy: {id: asc}) { id title } }"#);

    assert_eq!(next(&mut live, Duration::from_secs(2)).await.unwrap()["data"]["posts"].as_array().unwrap().len(), 3);
    tokio::time::sleep(Duration::from_millis(300)).await; // both listening

    psql(&url, "update posts set title = 'from b' where id = 'p3'");
    b.updated("posts", ["p3"]);

    let changed = next(&mut live, Duration::from_secs(3)).await.expect("b's change reached a");
    assert_eq!(changed["data"]["posts"][2], json!({ "id": "p3", "title": "from b" }));
}

#[test]
fn rumble_needs_a_tokio_runtime() {
    // polled outside of one: building ends before it connects anywhere
    let build = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new("postgresql://localhost/none").unwrap())
        .connect();
    let err = futures_util::future::FutureExt::now_or_never(build).expect("no waiting").err().unwrap();
    assert_eq!(err.message(), "rumble needs a tokio runtime: set it up inside one");
}
