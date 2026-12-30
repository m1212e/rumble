//! Transactions shared with the host: commit, rollback, savepoints for the
//! host's own Toasty transactions, joining a transaction the host opened,
//! and when writes are announced. Against Postgres: DATABASE_URL or the
//! local dev database.

#[path = "engine/mod.rs"]
mod common;
#[path = "engine/json_rows.rs"]
mod json_rows;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use json_rows::JsonRows;
use rumble::engine::Grant;
use serde_json::json;
use toasty::schema::Model as _;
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

/// A fresh, seeded database; its URL.
fn database(name: &str) -> String {
    let url = database_url();
    let db = format!("rumble_rs_test_api_{name}");
    let _ = std::process::Command::new("psql")
        .arg(&url)
        .arg("-c")
        .arg(format!("drop database if exists {db} with (force)"))
        .output();

    let out =
        std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("create database {db}")).output().unwrap();

    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let sql = "create table users (id text primary key, name text not null);
        create table posts (id text primary key, title text not null, published bool not null, owner_id text not null references users(id));
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');";

    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    url
}

/// What an engine announced (see `Builder::on_change`).
type Announced = Arc<Mutex<Vec<String>>>;

/// Everyone reads; u1's posts may be created and changed by anyone, as long
/// as they stay u1's.
async fn engine(url: &str, atomic: bool) -> (rumble::engine::Engine, Announced) {
    use rumble::engine::{ObjectConfig, QueryConfig, Rule};

    let mut db = toasty::Db::builder();
    db.models(toasty::models!(User, Post));

    let db = db.build(rumble::engine::sql_bridge::Bridge(PostgreSQL::new(url).unwrap())).await.unwrap();
    let mut b = rumble::engine::Builder::new(db, common::runtime()).unwrap();
    b.atomic_writes = atomic;

    let (users, posts) = (b.model("user").unwrap(), b.model("post").unwrap());
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);

    let rule = b.abilities.allow(posts, vec!["create".into(), "update".into(), "delete".into()]);
    b.abilities.set(rule, Rule::Static(Grant::filter(Post::fields().owner_id().eq("u1"))));
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.objects.push(ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(QueryConfig::new(posts));

    let announced: Announced = Default::default();
    let a = announced.clone();
    b.on_change = Some(Arc::new(move |c: &str| a.lock().unwrap().push(c.to_string())));
    (b.finish().unwrap(), announced)
}

fn post(id: &str, owner: &str) -> serde_json::Map<String, serde_json::Value> {
    json!({ "id": id, "title": format!("title of {id}"), "published": false, "ownerId": owner })
        .as_object()
        .unwrap()
        .clone()
}

/// The ids of the posts in the database, read on a connection of its own.
fn ids_in_db(url: &str) -> Vec<String> {
    let out = std::process::Command::new("psql")
        .arg(url)
        .arg("-tAc")
        .arg("select id from posts order by id")
        .output()
        .unwrap();

    String::from_utf8(out.stdout).unwrap().lines().map(String::from).collect()
}

fn session(rumble: &rumble::engine::Engine) -> Arc<rumble::engine::Session> {
    rumble.session(Arc::new(()))
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_are_announced_when_the_transaction_commits() {
    let url = database("tx_commit");
    let (rumble, announced) = engine(&url, true).await;
    let tx = session(&rumble).begin().await.unwrap();
    tx.session().insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();
    // invisible outside, unannounced until the commit
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);
    assert!(announced.lock().unwrap().is_empty(), "{announced:?}");
    tx.commit().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n1", "p1", "p2", "p3"]);
    assert_eq!(announced.lock().unwrap().as_slice(), [r#"post;insert;["n1"]"#]);

    // outside a transaction, a write is announced at once
    session(&rumble).insert(Post::id(), &[post("n2", "u1")], "create").await.unwrap();
    assert_eq!(announced.lock().unwrap().last().unwrap(), r#"post;insert;["n2"]"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn rolled_back_and_dropped_transactions_leave_nothing() {
    let url = database("tx_rollback");
    let (rumble, announced) = engine(&url, true).await;
    let tx = session(&rumble).begin().await.unwrap();
    tx.session().insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);

    // dropped without commit: rolled back in the background
    let tx = session(&rumble).begin().await.unwrap();
    tx.session().insert(Post::id(), &[post("n2", "u1")], "create").await.unwrap();
    drop(tx);

    // the connection goes back for the next transaction, which sees nothing of n2
    let mut gone = false;
    for _ in 0..50 {
        let tx = session(&rumble).begin().await.unwrap();
        let rows = tx.session().find(Post::id(), Default::default(), "read").await.unwrap();
        tx.commit().await.unwrap();

        if rows.len() == 3 {
            gone = true;
            break;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(gone, "the dropped transaction rolled back");
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);
    assert!(announced.lock().unwrap().is_empty(), "nothing rolled back is announced: {announced:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_in_a_transaction_takes_back_only_itself() {
    let url = database("tx_savepoint");
    let (rumble, announced) = engine(&url, true).await;
    let tx = session(&rumble).begin().await.unwrap();
    let s = tx.session();
    s.insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();

    // u2's post may not be created: this write alone is undone
    let err = s.insert(Post::id(), &[post("n2", "u2"), post("n3", "u1")], "create").await.unwrap_err();
    assert!(err.message().contains("Not allowed to create"), "{}", err.message());
    s.insert(Post::id(), &[post("n4", "u1")], "create").await.unwrap();

    // an update leaving the rule's rows is refused, a delete in it is fine
    let p1 = Post::fields().id().eq("p1").into();
    let set = json!({ "ownerId": "u2" }).as_object().unwrap().clone();
    assert!(s.update(Post::id(), p1, &set, "update").await.is_err());
    s.delete(Post::id(), Post::fields().id().eq("p2").into(), "delete").await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n1", "n4", "p1", "p3"]);

    assert_eq!(
        announced.lock().unwrap().as_slice(),
        [r#"post;insert;["n1"]"#, r#"post;insert;["n4"]"#, r#"post;delete;["p2"]"#],
        "the refused writes announce nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_toasty_transactions_inside_become_savepoints() {
    let url = database("tx_nested");
    let (rumble, _) = engine(&url, true).await;
    let tx = session(&rumble).begin().await.unwrap();
    let mut db = tx.db().await.unwrap();
    toasty::create!(Post { id: "n1", title: "outer", published: true, owner_id: "u1" }).exec(&mut db).await.unwrap();

    {
        // rolled back: only what it did goes
        let mut inner = db.transaction().await.unwrap();
        toasty::create!(Post { id: "n2", title: "inner", published: true, owner_id: "u1" })
            .exec(&mut inner)
            .await
            .unwrap();

        inner.rollback().await.unwrap();
    }

    {
        let mut inner = db.transaction().await.unwrap();
        toasty::create!(Post { id: "n3", title: "kept", published: true, owner_id: "u2" })
            .exec(&mut inner)
            .await
            .unwrap();

        inner.commit().await.unwrap();
    }

    // the engine's session sees the transaction's own rows
    let rows = tx.session().find(Post::id(), Default::default(), "read").await.unwrap();
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"], "nothing committed yet");
    tx.commit().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n1", "n3", "p1", "p2", "p3"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn handles_outliving_their_transaction_fail() {
    let url = database("tx_over");
    let (rumble, _) = engine(&url, true).await;
    let tx = session(&rumble).begin().await.unwrap();
    let mut db = tx.db().await.unwrap();
    let s = tx.session().clone();
    // a driver over the transaction's one connection
    assert_eq!(db.driver().url(), "rumble-transaction");
    assert_eq!(db.driver().max_connections(), Some(1));

    let err = db.driver().reset_db().await.unwrap_err();
    assert!(err.to_string().contains("reset_db inside a transaction"), "{err}");
    tx.commit().await.unwrap();

    let err = Post::filter_by_id("p1").get(&mut db).await.unwrap_err();
    assert!(err.to_string().contains("the transaction is over"), "{err}");

    let err = s.insert(Post::id(), &[post("late", "u1")], "create").await.unwrap_err();
    assert!(err.message().contains("the transaction is over"), "{}", err.message());
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn joined_transactions_are_ended_by_the_host() {
    let url = database("tx_join");
    let (rumble, announced) = engine(&url, true).await;
    let raw = |db: &toasty::Db, sql: &'static str| {
        let mut db = db.clone();
        async move { toasty::sql::statement(sql).exec(&mut db).await.unwrap() }
    };

    // the host begins and commits; rumble announces after it committed
    let tx = session(&rumble).join(PostgreSQL::new(&url).unwrap()).await.unwrap();
    raw(&tx.db().await.unwrap(), "begin").await;
    tx.session().insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();
    assert!(tx.session().insert(Post::id(), &[post("n2", "u2")], "create").await.is_err());
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"], "inside the host's transaction");
    raw(&tx.db().await.unwrap(), "commit").await;
    assert!(announced.lock().unwrap().is_empty());
    tx.commit().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n1", "p1", "p2", "p3"]);
    assert_eq!(announced.lock().unwrap().as_slice(), [r#"post;insert;["n1"]"#]);

    // the host rolls back: rumble forgets the writes
    let tx = session(&rumble).join(PostgreSQL::new(&url).unwrap()).await.unwrap();
    raw(&tx.db().await.unwrap(), "begin").await;
    tx.session().insert(Post::id(), &[post("n3", "u1")], "create").await.unwrap();
    raw(&tx.db().await.unwrap(), "rollback").await;
    tx.rollback().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n1", "p1", "p2", "p3"]);
    assert_eq!(announced.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_without_transactions_are_refused() {
    let url = database("tx_pool");
    let (rumble, announced) = engine(&url, false).await;
    let s = session(&rumble);
    let err = s.insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap_err();
    assert_eq!(err.message(), "guarded writes need transactions, which this driver can't open");
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);
    assert!(announced.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_transactions_are_capped_and_their_connections_reused() {
    let url = database("tx_slots");
    let (rumble, _) = engine(&url, true).await;
    let backends = || {
        let out = std::process::Command::new("psql")
            .arg(&url)
            .arg("-tAc")
            .arg("select count(*) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid()")
            .output()
            .unwrap();

        String::from_utf8(out.stdout).unwrap().trim().parse::<usize>().unwrap()
    };

    let s = session(&rumble);
    let mut open = Vec::new();
    for _ in 0..9 {
        open.push(s.begin().await.unwrap());
    }

    // one of the driver's 10 connections stays free, so the tenth waits
    let waiting = tokio::time::timeout(Duration::from_millis(300), s.begin()).await;
    assert!(waiting.is_err(), "no more than 9 at once");

    let next = tokio::spawn({
        let s = s.clone();
        async move { s.begin().await.unwrap().commit().await.unwrap() }
    });

    open.pop().unwrap().commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), next).await.expect("a slot came free").unwrap();

    for tx in open {
        tx.commit().await.unwrap();
    }

    // the connections stay for the next transactions
    let before = backends();
    for _ in 0..5 {
        session(&rumble).begin().await.unwrap().commit().await.unwrap();
    }

    assert_eq!(backends(), before, "no new connection per transaction");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_write_in_a_transaction_is_taken_back() {
    let url = database("tx_cancelled");
    let (rumble, announced) = engine(&url, true).await;

    // the same key on another connection holds the insert below up
    let other = session(&rumble).begin().await.unwrap();
    other.session().insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();

    // a post for u2 may not be created, but the caller is gone before the check
    let tx = session(&rumble).begin().await.unwrap();
    let rows = [post("n1", "u2")];
    let write = tx.session().insert(Post::id(), &rows, "create");
    assert!(tokio::time::timeout(Duration::from_millis(300), write).await.is_err(), "the insert waits");

    other.rollback().await.unwrap();

    // the transaction goes on without it
    tx.session().insert(Post::id(), &[post("n2", "u1")], "create").await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(ids_in_db(&url), ["n2", "p1", "p2", "p3"]);
    assert_eq!(announced.lock().unwrap().as_slice(), [r#"post;insert;["n2"]"#]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waits_for_a_cancelled_write() {
    let url = database("tx_cancelled_commit");
    let (rumble, announced) = engine(&url, true).await;
    let other = session(&rumble).begin().await.unwrap();
    other.session().insert(Post::id(), &[post("n1", "u1")], "create").await.unwrap();

    let tx = session(&rumble).begin().await.unwrap();
    let rows = [post("n1", "u2")];
    let write = tx.session().insert(Post::id(), &rows, "create");
    assert!(tokio::time::timeout(Duration::from_millis(300), write).await.is_err(), "the insert waits");

    let (committed, rolled_back) = tokio::join!(tx.commit(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        other.rollback().await
    });

    committed.unwrap();
    rolled_back.unwrap();
    assert_eq!(ids_in_db(&url), ["p1", "p2", "p3"]);
    assert!(announced.lock().unwrap().is_empty(), "{announced:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_checks_its_columns_on_the_rows_it_changes() {
    let url = database("tx_columns");
    let mut db = toasty::Db::builder();
    db.models(toasty::models!(User, Post));

    let db = db.build(rumble::engine::sql_bridge::Bridge(PostgreSQL::new(&url).unwrap())).await.unwrap();
    let mut b = rumble::engine::Builder::new(db, common::runtime()).unwrap();
    b.atomic_writes = true;

    // the title of a published post is final
    let posts = b.model("post").unwrap();
    b.schema.objects.push(rumble::engine::ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(rumble::engine::QueryConfig::new(posts));
    b.abilities.allow(posts, vec!["read".into(), "publish".into()]);
    for grant in [
        common::columns(Grant::all(), &["id", "published"]),
        common::columns(Grant::filter(Post::fields().published().eq(false)), &["title"]),
    ] {
        let rule = b.abilities.allow(posts, vec!["update".into()]);
        b.abilities.set(rule, rumble::engine::Rule::Static(grant));
    }

    let rumble = b.finish().unwrap();
    let p2 = || Post::fields().id().eq("p2").into();
    let set = |json: serde_json::Value| json.as_object().unwrap().clone();

    let publisher = session(&rumble).begin().await.unwrap();
    publisher.session().update(Post::id(), p2(), &set(json!({ "published": true })), "publish").await.unwrap();

    // the update waits for the publisher, and sees the post as published
    let author = session(&rumble);
    let title = set(json!({ "title": "late" }));
    let (renamed, published) = tokio::join!(author.update(Post::id(), p2(), &title, "update"), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        publisher.commit().await
    });

    published.unwrap();
    assert_eq!(renamed.unwrap_err().message(), "Not allowed to set `title` of `post`");

    let rows = author.find(Post::id(), Default::default(), "read").await.unwrap();
    let p2 = rows.iter().find(|r| r["id"] == "p2").unwrap();
    assert_eq!((&p2["title"], &p2["published"]), (&json!("A2"), &json!(true)));
}
