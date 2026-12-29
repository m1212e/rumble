//! Query subscriptions at their edges: rows reached through relations, rows
//! that don't exist yet, revoked contexts, lagging change streams and when
//! equal subscriptions may share their runs. Against Postgres: DATABASE_URL
//! or the local dev database.

use std::sync::Arc;
#[cfg(feature = "tower")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use rumble::async_graphql;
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

#[derive(Clone)]
struct Me {
    id: String,
}

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

fn psql(url: &str, sql: &str) {
    let out = std::process::Command::new("psql").arg(url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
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
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');",
    );

    url
}

/// Everyone reads everything.
async fn engine(url: &str, multiplex: bool) -> rumble::Rumble {
    engine_with(url, multiplex, |b| {
        b.abilities::<User>().allow("read");
        b.abilities::<Post>().allow("read");
    })
    .await
}

/// Everyone reads what `rules` allow.
async fn engine_with(url: &str, multiplex: bool, rules: impl FnOnce(&rumble::Rumble)) -> rumble::Rumble {
    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(url).unwrap())
        .multiplex_subscriptions(multiplex)
        .connect()
        .await
        .unwrap();

    rules(&b);
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();
    built(b)
}

type Stream = BoxStream<'static, async_graphql::Response>;

async fn next(s: &mut Stream, wait: Duration) -> Option<serde_json::Value> {
    tokio::time::timeout(wait, s.next()).await.ok().flatten().map(|r| serde_json::to_value(r).unwrap())
}

async fn expect(s: &mut Stream, what: &str) -> serde_json::Value {
    next(s, Duration::from_secs(3)).await.unwrap_or_else(|| panic!("no result: {what}"))
}

async fn quiet(s: &mut Stream) -> bool {
    next(s, Duration::from_millis(400)).await.is_none()
}

fn subscribe(rumble: &rumble::Rumble, query: &str) -> Stream {
    rumble.execute_stream(rumble.session(Arc::new(())), query)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_follows_the_row_its_belongs_to_points_at() {
    let url = database("live_belongs_to");
    let rumble = engine(&url, true).await;
    let mut live = subscribe(&rumble, r#"subscription { post(id: "p1") { title owner { name } } }"#);
    assert_eq!(expect(&mut live, "first").await["data"]["post"]["owner"]["name"], "Ada");
    // another user's change does not concern it
    psql(&url, "update users set name = 'Robert' where id = 'u2'");
    rumble.updated("users", ["u2"]);
    assert!(quiet(&mut live).await);
    // its owner's does
    psql(&url, "update users set name = 'Ada L' where id = 'u1'");
    rumble.updated("users", ["u1"]);
    assert_eq!(expect(&mut live, "owner renamed").await["data"]["post"]["owner"]["name"], "Ada L");
    // and so does a new owner, once the post points at it
    psql(&url, "update posts set owner_id = 'u2' where id = 'p1'");
    rumble.updated("posts", ["p1"]);
    assert_eq!(expect(&mut live, "owner changed").await["data"]["post"]["owner"]["name"], "Robert");
    psql(&url, "update users set name = 'Rob' where id = 'u2'");
    rumble.updated("users", ["u2"]);
    assert_eq!(expect(&mut live, "new owner renamed").await["data"]["post"]["owner"]["name"], "Rob");
}

/// Neither query asks for the other table: only the rule of who may read does.
#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_follows_the_rows_its_rules_ask_about() {
    let url = database("live_rules");
    let rumble = engine_with(&url, true, |b| {
        b.abilities::<Post>().allow("read").when(|_: &()| Post::fields().owner().name().ne("Hidden"));
        b.abilities::<User>()
            .allow("read")
            .when(|_: &()| User::fields().posts().any(Post::fields().published().eq(true)));
    })
    .await;

    let ids = |result: serde_json::Value, list: &str| -> Vec<String> {
        let mut ids: Vec<String> = serde_json::from_value::<Vec<serde_json::Value>>(result["data"][list].clone())
            .unwrap_or_else(|_| panic!("no {list}: {result}"))
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };

    let mut posts = subscribe(&rumble, "subscription { posts { id } }");
    let mut users = subscribe(&rumble, "subscription { users { id } }");
    assert_eq!(ids(expect(&mut posts, "first posts").await, "posts"), ["p1", "p2", "p3"]);
    assert_eq!(ids(expect(&mut users, "first users").await, "users"), ["u1"]);

    // a path of the rule leads to the owner
    psql(&url, "update users set name = 'Hidden' where id = 'u2'");
    rumble.updated("users", ["u2"]);
    assert_eq!(ids(expect(&mut posts, "an owner was hidden").await, "posts"), ["p1", "p2"]);

    // the rule asks a subquery about the posts
    psql(&url, "update posts set published = true where id = 'p3'");
    rumble.updated("posts", ["p3"]);
    assert_eq!(ids(expect(&mut users, "a post was published").await, "users"), ["u1", "u2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_to_a_missing_row_waits_for_it() {
    let url = database("live_missing");
    let rumble = engine(&url, true).await;
    let mut live = subscribe(&rumble, r#"subscription { post(id: "n1") { title } }"#);
    let first = expect(&mut live, "first").await;
    assert_eq!(first["errors"][0]["message"], "post not found");
    assert_eq!(first["errors"][0]["extensions"]["code"], "NOT_FOUND");

    let ended = tokio::time::timeout(Duration::from_millis(400), live.next()).await;
    assert!(ended.is_err(), "the subscription keeps waiting for the row, but it ended");
    psql(&url, "insert into posts values ('n1', 'here now', true, 'u1')");
    rumble.inserted("posts", ["n1"]);

    let found = expect(&mut live, "the row was created").await;
    assert_eq!(found, json!({ "data": { "post": { "title": "here now" } } }));

    // the same once the row is gone and comes back, now that runs are shared
    let mut other = subscribe(&rumble, r#"subscription { post(id: "n1") { title } }"#);
    expect(&mut other, "another subscriber").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    psql(&url, "delete from posts where id = 'n1'");
    rumble.deleted("posts", ["n1"]);

    for s in [&mut live, &mut other] {
        assert_eq!(expect(s, "deleted").await["errors"][0]["extensions"]["code"], "NOT_FOUND");
    }

    psql(&url, "insert into posts values ('n1', 'back', true, 'u1')");
    rumble.inserted("posts", ["n1"]);

    for s in [&mut live, &mut other] {
        assert_eq!(expect(s, "back").await, json!({ "data": { "post": { "title": "back" } } }));
    }
}

/// Events of a Server-Sent Events body, as JSON.
#[cfg(feature = "tower")]
struct Sse {
    body: axum::body::Body,
    buffer: String,
}

#[cfg(feature = "tower")]
impl Sse {
    /// The next `next` event within `wait`; `None` once the stream completes.
    async fn next(&mut self, wait: Duration) -> Option<serde_json::Value> {
        use http_body_util::BodyExt;

        tokio::time::timeout(wait, async {
            loop {
                if let Some(end) = self.buffer.find("\n\n") {
                    let event: String = self.buffer.drain(..end + 2).collect();
                    if event.starts_with("event: complete") {
                        return None;
                    }

                    if let Some(data) = event.lines().find_map(|l| l.strip_prefix("data: ")) {
                        return Some(serde_json::from_str(data).unwrap());
                    }

                    continue;
                }

                let frame = self.body.frame().await?.ok()?;
                if let Ok(data) = frame.into_data() {
                    self.buffer.push_str(std::str::from_utf8(&data).unwrap());
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(feature = "tower")]
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_context_ends_the_subscription_with_its_reason() {
    use tower::ServiceExt;

    let url = database("live_revoked");
    for multiplex in [false, true] {
        // the context runs again for each run of an event stream
        let revoked = Arc::new(AtomicBool::new(false));
        let flag = revoked.clone();
        let rumble = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(&url).unwrap())
            .multiplex_subscriptions(multiplex)
            .context(move |_| {
                let revoked = flag.load(Ordering::SeqCst);

                async move {
                    if revoked {
                        Err(rumble::Error::unauthenticated("the session expired"))
                    } else {
                        Ok(Me { id: "u1".into() })
                    }
                }
            })
            .connect()
            .await
            .unwrap();

        rumble.abilities::<User>().allow("read");
        rumble.abilities::<Post>().allow("read");
        rumble.implement_object::<User>();
        rumble.implement_object::<Post>();
        rumble.implement_query::<User>();
        rumble.implement_query::<Post>();

        let query = r#"subscription { post(id: "p2") { title } }"#;
        let request = http::Request::post("/graphql")
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .body(axum::body::Body::from(json!({ "query": query }).to_string()))
            .unwrap();

        let response = rumble::tower::service(rumble.clone()).oneshot(request).await.unwrap();
        let mut live = Sse { body: axum::body::Body::new(response.into_body()), buffer: String::new() };
        // a second, equal subscription, never revoked, to share runs with
        let mut other = subscribe(&rumble, query);
        assert!(live.next(Duration::from_secs(3)).await.expect("first")["errors"].is_null());
        assert!(expect(&mut other, "first").await["errors"].is_null());

        psql(&url, &format!("update posts set title = 'still yours {multiplex}' where id = 'p2'"));
        rumble.updated("posts", ["p2"]);

        let renewed = live.next(Duration::from_secs(3)).await.expect("renewed");
        assert_eq!(renewed["data"]["post"]["title"], format!("still yours {multiplex}"));
        assert_eq!(expect(&mut other, "updated").await["data"]["post"]["title"], format!("still yours {multiplex}"));

        revoked.store(true, Ordering::SeqCst);
        psql(&url, &format!("update posts set title = 'not yours {multiplex}' where id = 'p2'"));
        rumble.updated("posts", ["p2"]);

        let last = live.next(Duration::from_secs(3)).await.expect("the end");
        assert_eq!(last["errors"][0]["message"], "the session expired", "multiplex {multiplex}: {last}");
        assert!(last["data"].is_null());
        assert!(live.next(Duration::from_secs(1)).await.is_none(), "ended, multiplex {multiplex}");
        // the others go on
        assert_eq!(expect(&mut other, "updated").await["data"]["post"]["title"], format!("not yours {multiplex}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lagging_subscription_runs_again_to_be_safe() {
    let url = database("live_lagging");
    let rumble = engine(&url, false).await;
    let mut live = subscribe(&rumble, r#"subscription { post(id: "p1") { title } }"#);
    assert!(expect(&mut live, "first").await["errors"].is_null());

    // irrelevant changes alone do nothing
    for i in 0..10 {
        rumble.deleted("posts", [format!("gone{i}")]);
    }

    assert!(quiet(&mut live).await);
    // so many that the subscription misses some: it can't tell, it runs
    psql(&url, "update posts set title = 'missed' where id = 'p1'");

    for i in 0..3000 {
        rumble.deleted("posts", [format!("gone{i}")]);
    }

    assert_eq!(expect(&mut live, "lagged").await["data"]["post"]["title"], "missed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_lagging_within_its_debounce_window_runs_again() {
    let url = database("live_lagging_window");
    let rumble = engine(&url, false).await;
    let mut live = subscribe(&rumble, r#"subscription { posts(where: {published: {eq: true}}) { id title } }"#);
    assert_eq!(expect(&mut live, "first").await["data"]["posts"], json!([{ "id": "p1", "title": "A1" }]));
    psql(&url, "update posts set title = 'missed' where id = 'p1'");

    let waiting = tokio::spawn(async move { (next(&mut live, Duration::from_secs(3)).await, live) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // a row outside the list: the subscription waits out its window to ask about it
    rumble.updated("posts", ["p2"]);
    tokio::time::sleep(Duration::from_millis(20)).await;

    for i in 0..3000 {
        rumble.deleted("posts", [format!("gone{i}")]);
    }

    let (result, _live) = waiting.await.unwrap();
    assert_eq!(result.expect("lagged in the window")["data"]["posts"], json!([{ "id": "p1", "title": "missed" }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_equal_subscriptions_of_equal_callers_share_runs() {
    let url = database("live_sharing");
    let query = r#"subscription Watch { posts(orderBy: {id: asc}) { id title } } subscription Other { users { id } }"#;
    let request = || async_graphql::Request::new(query).operation_name("Watch");

    // off: each runs alone
    let alone = engine(&url, false).await;
    let mut a = alone.execute_stream(alone.session(Arc::new(())), request());
    let mut b = alone.execute_stream(alone.session(Arc::new(())), request());
    assert_eq!(expect(&mut a, "first").await["data"]["posts"].as_array().unwrap().len(), 3);
    assert_eq!(expect(&mut b, "first").await["data"]["posts"].as_array().unwrap().len(), 3);
    assert_eq!(alone.shared_subscription_groups(), 0);

    // on: one group, picked by operation name too
    let shared = engine(&url, true).await;
    let mut a = shared.execute_stream(shared.session(Arc::new(())), request());
    let mut b = shared.execute_stream(shared.session(Arc::new(())), request());
    let mut c =
        shared.execute_stream(shared.session(Arc::new(())), async_graphql::Request::new(query).operation_name("Other"));

    assert_eq!(expect(&mut a, "first").await["data"]["posts"].as_array().unwrap().len(), 3);
    assert_eq!(expect(&mut b, "first").await["data"]["posts"].as_array().unwrap().len(), 3);
    assert_eq!(expect(&mut c, "first").await["data"]["users"].as_array().unwrap().len(), 2);
    assert_eq!(shared.shared_subscription_groups(), 2);
    psql(&url, "update posts set title = 'shared' where id = 'p2'");
    shared.updated("posts", ["p2"]);

    for s in [&mut a, &mut b] {
        assert_eq!(expect(s, "the group's run").await["data"]["posts"][1]["title"], "shared");
    }

    drop((a, b, c));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(shared.shared_subscription_groups(), 0, "the last member stops its group");
}

#[tokio::test(flavor = "multi_thread")]
async fn app_filters_keep_subscriptions_apart() {
    let url = database("live_app_filter");
    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .connect()
        .await
        .unwrap();

    b.abilities::<Post>().allow("read");

    // a check rumble can't see into: callers with equal abilities may still differ
    b.abilities::<Post>().filter("read").keep(|me: &Me, post| post.owner_id == me.id);

    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    let query = "subscription { posts(orderBy: {id: asc}) { id } }";
    let mut ada = rumble.execute_stream(rumble.session(Arc::new(Me { id: "u1".into() })), query);
    let mut bob = rumble.execute_stream(rumble.session(Arc::new(Me { id: "u2".into() })), query);
    assert_eq!(expect(&mut ada, "first").await["data"]["posts"], json!([{ "id": "p1" }, { "id": "p2" }]));
    assert_eq!(expect(&mut bob, "first").await["data"]["posts"], json!([{ "id": "p3" }]));
    assert_eq!(rumble.shared_subscription_groups(), 0);
    psql(&url, "insert into posts values ('n1', 'new', true, 'u2')");
    rumble.inserted("posts", ["n1"]);
    assert_eq!(expect(&mut bob, "bob's new post").await["data"]["posts"], json!([{ "id": "n1" }, { "id": "p3" }]));
    assert!(quiet(&mut ada).await, "ada's result is the same");
}

/// A row that a filter drops has a place in the page all the same.
#[tokio::test(flavor = "multi_thread")]
async fn dropped_rows_move_the_page_of_a_subscription() {
    let url = database("live_dropped_rows");
    let rumble = engine_with(&url, true, |b| {
        b.abilities::<User>().allow("read");
        b.abilities::<Post>().allow("read");
        b.abilities::<Post>().filter("read").keep(|_: &(), post| post.id != "n1");
    })
    .await;

    let mut page = subscribe(&rumble, "subscription { posts(orderBy: {id: asc}, limit: 2) { id } }");
    let both = json!([{ "id": "p1" }, { "id": "p2" }]);
    assert_eq!(expect(&mut page, "first").await["data"]["posts"], both);

    psql(&url, "insert into posts values ('n1', 'new', true, 'u2')");
    rumble.inserted("posts", ["n1"]);
    assert_eq!(expect(&mut page, "a row pushed off").await["data"]["posts"], json!([{ "id": "p1" }]));

    psql(&url, "delete from posts where id = 'n1'");
    rumble.deleted("posts", ["n1"]);
    assert_eq!(expect(&mut page, "the row is back").await["data"]["posts"], both);
}

/// The instance with its schema built (configuration errors fail the test).
fn built(r: rumble::Rumble) -> rumble::Rumble {
    r.build().unwrap();
    r
}

/// Each of the resolver's own writes would wait for a connection, or for a row
/// the transaction locks.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_refuses_the_writes_outside_of_it() {
    let url = database("live_outer_writes");
    let rumble = engine_with(&url, true, |b| {
        b.abilities::<Post>().allow(["read", "create", "update", "delete"]);
        b.mutation_field("run").returns("JSON").resolve(|r: rumble::Resolve<(), rumble::Raw>| async move {
            let post = || Post::filter_by_id("p1");
            let outer = &r;
            let refusals = r
                .transaction(|tx| async move {
                    let update = outer.guarded.update(post(), |p| p.title("outside")).await.map(|_| ());
                    let delete = outer.guarded.delete(post()).await.map(|_| ());
                    let nested = outer.transaction(|_| async { Ok(()) }).await;
                    outer.guarded.find_many(post()).await?;
                    tx.guarded.update(post(), |p| p.title("inside")).await?;

                    Ok([update, delete, nested].map(|refused| refused.unwrap_err().to_string()))
                })
                .await?;

            r.guarded.update(post(), |p| p.published(false)).await?;
            Ok(rumble::Raw(json!(refusals)))
        });
    })
    .await;

    let run = rumble.execute(rumble.session(Arc::new(())), "mutation { run }");
    let res = tokio::time::timeout(Duration::from_secs(10), run).await.expect("it waits for itself");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    let refusals = res.data.into_json().unwrap()["run"].clone();
    for refusal in refusals.as_array().unwrap() {
        assert!(refusal.as_str().unwrap().contains("can't run inside of its `transaction`"), "{refusal}");
    }

    let mut post = subscribe(&rumble, r#"subscription { post(id: "p1") { title published } }"#);
    let found = expect(&mut post, "the post").await;
    assert_eq!(found["data"]["post"], json!({ "title": "inside", "published": false }));
}

/// Renames a post in a transaction of Toasty's own inside of rumble's: the title a
/// guarded read finds before the inner one ends, and the title after the commit.
async fn titles_beside_an_inner_transaction(name: &str, commit: bool) -> (serde_json::Value, serde_json::Value) {
    let url = database(name);
    let rumble = engine_with(&url, true, |b| {
        b.abilities::<Post>().allow(["read", "update"]);
        b.mutation_field("run").returns("JSON").resolve(move |r: rumble::Resolve<(), rumble::Raw>| async move {
            let found = r
                .transaction(|tx| async move {
                    let mut toasty = tx.toasty.clone();
                    let mut inner = toasty.transaction().await?;
                    Post::filter_by_id("p1").update().title("inner").exec(&mut inner).await?;
                    let found = tx.guarded.find_first_or_throw(Post::filter_by_id("p1")).await?;
                    if commit {
                        inner.commit().await?;
                    } else {
                        drop(inner);
                    }

                    Ok(found.title)
                })
                .await?;

            Ok(rumble::Raw(json!(found)))
        });
    })
    .await;

    let run = rumble.execute(rumble.session(Arc::new(())), "mutation { run }");
    let res = tokio::time::timeout(Duration::from_secs(10), run).await.expect("the read waits for the transaction");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    let after = rumble.execute(rumble.session(Arc::new(())), r#"{ post(id: "p1") { title } }"#).await;
    let title = after.data.into_json().unwrap()["post"]["title"].take();
    (res.data.into_json().unwrap()["run"].take(), title)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guarded_read_runs_while_a_transaction_of_toasty_is_open() {
    let (inside, after) = titles_beside_an_inner_transaction("live_inner_kept", true).await;
    assert_eq!((inside, after), (json!("inner"), json!("inner")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_transaction_of_toasty_is_taken_back_before_the_commit() {
    let (inside, after) = titles_beside_an_inner_transaction("live_inner_dropped", false).await;
    assert_eq!(inside, json!("inner"));
    assert_ne!(after, json!("inner"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_announced_in_a_transaction_arrives_once_it_is_committed() {
    let url = database("live_announced");
    let rumble = engine_with(&url, true, |b| {
        b.abilities::<Post>().allow("read");
        let api = b.clone();
        b.mutation_field("rename").resolve(move |r: rumble::Resolve<()>| {
            let api = api.clone();
            async move {
                r.transaction(|mut tx| async move {
                    Post::filter_by_id("p1").update().title("new").exec(&mut tx.toasty).await?;
                    api.updated("posts", ["p1"]);
                    // subscriptions read before the commit
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(true)
                })
                .await
            }
        });
    })
    .await;

    let mut post = subscribe(&rumble, r#"subscription { post(id: "p1") { title } }"#);
    expect(&mut post, "first").await;
    let res = rumble.execute(rumble.session(Arc::new(())), "mutation { rename }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    while expect(&mut post, "the new title").await["data"]["post"]["title"] != "new" {}
}
