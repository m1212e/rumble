//! The public Rust API around the engine: the typed builder and its
//! misconfigurations, error codes and masking, options, schema shapes,
//! document limits and telemetry. Against Postgres: DATABASE_URL or the
//! local dev database.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rumble::async_graphql;
use rumble::{Error, ErrorCode, Grant, Outcome, Rumble};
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

/// The request context: who is asking.
#[derive(Clone)]
struct Me {
    id: String,
}

fn me(id: &str) -> rumble::Ctx {
    Arc::new(Me { id: id.into() })
}

/// The test database: DATABASE_URL, or the local one from dev.docker-compose.yml.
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

/// `rumble::rumble()` with the models and a driver for `url`; set more, then `.connect()`.
macro_rules! setup {
    ($url:expr) => {
        rumble::rumble().models(toasty::models!(User, Post)).driver(PostgreSQL::new($url).unwrap())
    };
}

async fn connect(url: &str) -> Rumble {
    setup!(url).connect().await.unwrap()
}

/// Reads and both objects and queries, for tests that only care about one thing.
fn expose(b: &Rumble) {
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();
}

/// Sends `req` through the tower service: status, headers and body.
async fn http(r: &Rumble, req: http::Request<String>) -> (u16, http::HeaderMap, Vec<u8>) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let req = req.map(|b| http_body_util::Full::new(bytes::Bytes::from(b)));
    let res = rumble::tower::service(r.clone()).oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    (parts.status.as_u16(), parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
}

async fn run(rumble: &rumble::Rumble, ctx: rumble::Ctx, query: &str) -> serde_json::Value {
    serde_json::to_value(rumble.execute(rumble.session(ctx), query).await).unwrap()
}

/// A post by its key alone: rumble reads it again through the caller's abilities.
fn post(id: &str) -> Post {
    Post { id: id.into(), title: String::new(), published: false, owner_id: String::new(), owner: Default::default() }
}

fn build_err(b: Rumble) -> String {
    match b.build() {
        Ok(_) => panic!("build() accepted a misconfigured engine"),
        Err(e) => e.message().to_string(),
    }
}

// ---------------------------------------------------------------- errors

#[test]
fn errors_carry_codes_and_http_statuses() {
    let cases = [
        (Error::forbidden("f"), Some(ErrorCode::Forbidden), 403),
        (Error::not_found("n"), Some(ErrorCode::NotFound), 404),
        (Error::unauthenticated("u"), Some(ErrorCode::Unauthenticated), 401),
        (Error::bad_request("b"), Some(ErrorCode::BadRequest), 400),
        (Error::new("x").with_code(ErrorCode::Timeout), Some(ErrorCode::Timeout), 504),
        // a context that refuses a caller without a code: 401
        (Error::new("plain"), None, 401),
        // an internal failure building the context: 500
        (Error::internal("db down"), None, 500),
    ];

    for (e, code, status) in cases {
        assert_eq!(e.code(), code, "{e}");
        assert_eq!(e.context_status(), status, "{e}");
        assert!(!e.is_internal() || e.message() == "db down");
    }

    // a code wins over the internal flag
    assert_eq!(Error::internal("x").with_code(ErrorCode::NotFound).context_status(), 404);

    for (code, name) in [
        (ErrorCode::BadRequest, "BAD_REQUEST"),
        (ErrorCode::Unauthenticated, "UNAUTHENTICATED"),
        (ErrorCode::Forbidden, "FORBIDDEN"),
        (ErrorCode::NotFound, "NOT_FOUND"),
        (ErrorCode::Timeout, "TIMEOUT"),
    ] {
        assert_eq!(code.name(), name);
        assert_eq!(ErrorCode::from_name(name), Some(code));
    }

    assert_eq!(ErrorCode::from_name("INTERNAL_SERVER_ERROR"), None, "not one a host may set");
    assert_eq!(ErrorCode::from_name("forbidden"), None, "codes are case sensitive");

    let e = Error::bad_request("the reason");
    assert_eq!(e.to_string(), "the reason");
    assert_eq!(e.message(), "the reason");

    let as_dyn: &dyn std::error::Error = &e;
    assert_eq!(as_dyn.to_string(), "the reason");

    // GraphQL errors are the client's, database errors are internal
    let from_gql = Error::from(async_graphql::Error::new("bad input"));
    assert_eq!((from_gql.message(), from_gql.is_internal(), from_gql.code()), ("bad input", false, None));

    let from_db = Error::from(toasty_core::Error::invalid_statement("syntax error at or near"));
    assert!(from_db.is_internal());
    assert!(from_db.message().contains("syntax error"), "{}", from_db.message());
}

#[tokio::test(flavor = "multi_thread")]
async fn internal_errors_are_masked_and_reported() {
    let url = database("masking");
    let engine = |expose_errors: bool| {
        let url = url.clone();

        async move {
            let reported: Arc<Mutex<Vec<String>>> = Default::default();
            let r = reported.clone();
            let b = setup!(&url)
                .expose_errors(expose_errors)
                .on_error(move |e: &Error| {
                    assert!(e.is_internal(), "only internal errors are reported: {}", e.message());
                    r.lock().unwrap().push(e.message().to_string());
                })
                .connect()
                .await
                .unwrap();

            b.query_field("boom").resolve(|_: rumble::Resolve<(), ()>| async move {
                Err::<bool, _>(Error::internal("password=hunter2 in the connection string"))
            });

            b.query_field("denied")
                .resolve(|_: rumble::Resolve<(), ()>| async move { Err::<bool, _>(Error::forbidden("not yours")) });

            b.query_field("gone")
                .resolve(|_: rumble::Resolve<(), ()>| async move { Err::<bool, _>(Error::not_found("no such thing")) });

            b.query_field("plain")
                .resolve(|_: rumble::Resolve<(), ()>| async move { Err::<bool, _>(Error::new("nope")) });

            (built(b), reported)
        }
    };

    let (prod, reported) = engine(false).await;
    let res = run(&prod, Arc::new(()), "{ boom }").await;
    let e = &res["errors"][0];
    assert_eq!(e["message"], "Unexpected error.");
    assert_eq!(e["extensions"], json!({ "code": "INTERNAL_SERVER_ERROR" }), "the internal marker is removed");
    assert_eq!(e["path"], json!(["boom"]));
    assert_eq!(reported.lock().unwrap().as_slice(), ["password=hunter2 in the connection string"]);

    // errors meant for the client keep their message and code, and are not reported
    let res = run(&prod, Arc::new(()), "{ denied }").await;
    assert_eq!(res["errors"][0]["message"], "not yours");
    assert_eq!(res["errors"][0]["extensions"]["code"], "FORBIDDEN");

    let res = run(&prod, Arc::new(()), "{ gone }").await;
    assert_eq!(res["errors"][0]["extensions"]["code"], "NOT_FOUND");

    let res = run(&prod, Arc::new(()), "{ plain }").await;
    assert_eq!(res["errors"][0]["message"], "nope");
    assert!(res["errors"][0]["extensions"].is_null(), "{res}");
    assert_eq!(reported.lock().unwrap().len(), 1);

    // on request they are shown, and still reports it
    let (dev, reported) = engine(true).await;
    let res = run(&dev, Arc::new(()), "{ boom }").await;
    assert_eq!(res["errors"][0]["message"], "password=hunter2 in the connection string");
    assert_eq!(res["errors"][0]["extensions"], json!({ "code": "INTERNAL_SERVER_ERROR" }));
    assert_eq!(reported.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_fields_null_up_to_the_nearest_nullable_parent() {
    let url = database("nulling");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);

    // non-null, failing for u1 only
    let users = b.implement_object::<User>();
    users.field("strict").resolve(|r: rumble::Resolve<Me, (), User>| async move {
        let id = r.parent.id;
        if id == "u1" { Err(Error::new("strict failed")) } else { Ok(id) }
    });

    // nullable, failing for u2 only
    users.field("lenient").resolve(|r: rumble::Resolve<Me, (), User>| async move {
        let id = r.parent.id;
        if id == "u2" { Err(Error::new("lenient failed")) } else { Ok(Some(id)) }
    });

    b.query_field("me")
        .resolve(|r: rumble::Resolve<Me>| async move { r.guarded.find_first(User::filter_by_id(&r.context.id)).await });

    let rumble = built(b);

    // a nullable field takes the error alone; a non-null one nulls its
    // nullable parent (`me`), not its siblings
    let res = run(&rumble, me("u1"), "{ users(orderBy: {id: asc}) { id lenient } me { id strict } }").await;
    assert_eq!(res["data"]["users"], json!([{ "id": "u1", "lenient": "u1" }, { "id": "u2", "lenient": null }]));
    assert_eq!(res["data"]["me"], json!(null));

    let paths: Vec<_> = res["errors"].as_array().unwrap().iter().map(|e| e["path"].clone()).collect();
    // sorted by path
    assert_eq!(paths, [json!(["me", "strict"]), json!(["users", 1, "lenient"])]);

    // `[User!]!` down to the root: the whole data is null, one error left
    let res = run(&rumble, me("u1"), "{ users(orderBy: {id: asc}) { id strict lenient } }").await;
    assert_eq!(res["data"], json!(null));
    assert_eq!(res["errors"].as_array().unwrap().len(), 1, "{res}");
    assert_eq!(res["errors"][0]["message"], "strict failed");

    // nothing failing: nothing nulled
    let res = run(&rumble, me("u2"), "{ me { strict } }").await;
    assert_eq!(res, json!({ "data": { "me": { "strict": "u2" } } }));
}

// ------------------------------------------------------- typed abilities

#[tokio::test(flavor = "multi_thread")]
async fn typed_rules_take_actions_grants_and_async_conditions() {
    let url = database("rules");
    let reported: Arc<Mutex<Vec<String>>> = Default::default();
    let r = reported.clone();
    let b = setup!(&url)
        .on_error(move |e: &Error| r.lock().unwrap().push(e.message().to_string()))
        .connect()
        .await
        .unwrap();

    // actions as a list of Strings; at most one row per read
    b.abilities::<User>().allow(vec!["read".to_string()]).when(Grant::all().limit(1));

    // waits for its condition; refuses revoked callers with an error
    b.abilities::<Post>().allow(String::from("read")).when(|me: Arc<Me>| async move {
        if me.id == "revoked" {
            return Err(Error::forbidden("your access was revoked"));
        }

        Ok(Post::fields().owner_id().eq(&me.id))
    });

    // `Outcome`s from a function: everything for admins, nothing from this rule otherwise
    b.abilities::<Post>().allow("list").when(|me: &Me| if me.id == "admin" { Outcome::Allow } else { Outcome::Deny });
    expose(&b);
    b.implement_query::<Post>().list_name("allPosts").single_name("onePost").list_action("list");
    // `None` from a function grants nothing
    b.abilities::<Post>().allow("peek").when(|me: &Me| (me.id == "u2").then(|| Post::fields().published().eq(false)));
    b.implement_count::<Post>().name("drafts").list_action("peek");

    let rumble = built(b);

    let res = run(&rumble, me("u1"), "{ users(orderBy: {id: asc}) { id } }").await;
    assert_eq!(res["data"]["users"], json!([{ "id": "u1" }]), "the grant's limit");

    let res = run(&rumble, me("u1"), "{ posts(orderBy: {id: asc}) { id } }").await;
    assert_eq!(res["data"]["posts"], json!([{ "id": "p1" }, { "id": "p2" }]));

    let res = run(&rumble, me("u2"), "{ posts { id } }").await;
    assert_eq!(res["data"]["posts"], json!([{ "id": "p3" }]));

    let res = run(&rumble, me("revoked"), "{ posts { id } }").await;
    assert_eq!(res["errors"][0]["message"], "your access was revoked");
    assert_eq!(res["errors"][0]["extensions"]["code"], "FORBIDDEN");

    // a context of another type: an internal error, masked and reported
    let res = run(&rumble, Arc::new(7u8), "{ posts { id } }").await;
    assert_eq!(res["errors"][0]["message"], "Unexpected error.");
    assert!(reported.lock().unwrap().iter().any(|m| m.contains("is not a `api::Me`")), "{reported:?}");

    let res = run(&rumble, me("admin"), "{ allPosts { id } }").await;
    assert_eq!(res["data"]["allPosts"].as_array().unwrap().len(), 3);

    let res = run(&rumble, me("u1"), "{ allPosts { id } }").await;
    assert_eq!(res["data"]["allPosts"], json!([]), "denied: no rows");
    assert_eq!(run(&rumble, me("u2"), "{ drafts }").await["data"]["drafts"], 2);
    assert_eq!(run(&rumble, me("u1"), "{ drafts }").await["data"]["drafts"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn app_filters_keep_the_rows_they_approve() {
    let url = database("app_filter");
    let seen: Arc<Mutex<Vec<usize>>> = Default::default();
    let b = connect(&url).await;
    b.abilities::<Post>().allow("read");

    let s = seen.clone();
    b.abilities::<Post>().filter("read").by(move |f: rumble::FilterArgs<Me, Post>| {
        s.lock().unwrap().push(f.entities.len());

        async move {
            if f.context.id == "broken" {
                return Err(Error::new("the policy service is down"));
            }

            // a check a query can't express: titles ending in the caller's digit
            let digit = f.context.id.chars().last().unwrap();
            Ok(f.entities.into_iter().filter(|p| p.title.ends_with(digit)).collect())
        }
    });

    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);

    let res = run(&rumble, me("u1"), "{ posts(orderBy: {id: asc}) { id title } }").await;
    assert_eq!(res["data"]["posts"], json!([{ "id": "p1", "title": "A1" }, { "id": "p3", "title": "B1" }]));

    let res = run(&rumble, me("u2"), "{ posts { id } }").await;
    assert_eq!(res["data"]["posts"], json!([{ "id": "p2" }]));
    assert!(seen.lock().unwrap().iter().all(|n| *n == 3), "the filter sees every row the rules allow: {seen:?}");

    let res = run(&rumble, me("broken"), "{ posts { id } }").await;
    assert_eq!(res["errors"][0]["message"], "the policy service is down");

    // the filter's context type is checked like a rule's
    let res = run(&rumble, Arc::new(()), "{ posts { id } }").await;
    assert!(res["errors"].is_array() && res["data"].is_null(), "{res}");
}

// ---------------------------------------------------------- custom fields

#[tokio::test(flavor = "multi_thread")]
async fn custom_field_arguments_and_contexts() {
    #[derive(rumble::Args)]
    struct Named {
        n: String,
    }

    let url = database("custom_fields");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    expose(&b);

    // the GraphQL type says Int, the Rust type String: the arguments don't parse
    b.query_field("named")
        .arg("n", "Int!")
        .description("Echoes n")
        .resolve(|r: rumble::Resolve<(), Named>| async move { Ok(r.args.n) });

    let rumble = built(b);

    let res = run(&rumble, Arc::new(()), "{ named(n: 5) }").await;
    assert!(res["errors"][0]["message"].as_str().unwrap().starts_with("invalid arguments:"), "{res}");
    assert!(rumble.sdl().contains("\"\"\"\n\tEchoes n\n\t\"\"\"\n\tnamed(n: Int!): String!"), "{}", rumble.sdl());

    // the resolver wants a `()` context: another is a host bug, too
    let res = run(&rumble, me("u1"), "{ named(n: 5) }").await;
    assert_eq!(res["errors"][0]["message"], "Unexpected error.", "{res}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ability_filters_reach_the_hosts_own_queries() {
    let url = database("ability");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    expose(&b);

    b.query_field("mine").resolve(|r: rumble::Resolve<Me, ()>| async move {
        let posts: Vec<Post> = r
            .transaction(|mut tx| async move {
                Ok(Post::filter(tx.guarded.filter::<Post>("read").await?).exec(&mut tx.toasty).await?)
            })
            .await?;

        let mut ids: Vec<String> = posts.into_iter().map(|p| p.id).collect();
        ids.sort();
        Ok(ids)
    });

    b.query_field("deletable").resolve(|r: rumble::Resolve<Me, ()>| async move {
        // no rule grants `delete`: the filter matches nothing
        let filter = r.guarded.filter::<Post>("delete").await?;
        let posts: Vec<Post> =
            r.transaction(|mut tx| async move { Ok(Post::filter(filter).exec(&mut tx.toasty).await?) }).await?;

        Ok(posts.len() as i32)
    });

    let rumble = built(b);
    let res = run(&rumble, me("u1"), "{ mine deletable }").await;
    assert_eq!(res["data"], json!({ "mine": ["p1", "p2"], "deletable": 0 }), "{res}");

    let res = run(&rumble, me("u2"), "{ mine }").await;
    assert_eq!(res["data"], json!({ "mine": ["p3"] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_subscription_fields() {
    #[derive(rumble::Args)]
    struct Named {
        n: String,
    }

    let url = database("custom_subscriptions");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();

    b.subscription_field("ticks").arg("n", "Int!").description("Counts down from n").returns("[Int!]!").stream(
        |r: rumble::Resolve<Me, rumble::Raw>| {
            let n = r.args.0["n"].as_i64().unwrap();
            futures_util::stream::iter((0..n).rev().map(|i| Ok(rumble::Raw(json!([i, i * 10])))))
        },
    );

    // each event a post's key, read through the caller's abilities, so
    // other callers' posts come as null
    b.subscription_field("postEvent")
        .stream(|_: rumble::Resolve<Me, ()>| futures_util::stream::iter(["p1", "p3"].map(|k| Ok(Some(post(k))))));

    // a failing event ends the subscription
    b.subscription_field("flaky").stream(|_: rumble::Resolve<Me, ()>| {
        futures_util::stream::iter([Ok(1), Err(Error::new("the source broke")), Ok(3)])
    });

    b.subscription_field("named")
        .arg("n", "Int!")
        .stream(|r: rumble::Resolve<Me, Named>| futures_util::stream::iter([Ok(r.args.n)]));

    b.subscription_field("mine").stream(|_: rumble::Resolve<Me, ()>| {
        futures_util::stream::iter([Ok(vec![post("p1"), post("p2"), post("p3")])])
    });

    let rumble = built(b);
    let collect = |ctx: rumble::Ctx, q: &'static str| {
        let rumble = rumble.clone();

        async move {
            rumble
                .execute_stream(rumble.session(ctx), q)
                .map(|r| serde_json::to_value(&r).unwrap())
                .collect::<Vec<_>>()
                .await
        }
    };

    let ticks = collect(me("u1"), "subscription { ticks(n: 3) }").await;
    let ticks: Vec<_> = ticks.iter().map(|t| t["data"]["ticks"].clone()).collect();
    assert_eq!(ticks, [json!([2, 20]), json!([1, 10]), json!([0, 0])]);

    let sdl = rumble.sdl();
    assert!(sdl.contains("\"\"\"\n\tCounts down from n\n\t\"\"\"\n\tticks(n: Int!): [Int!]!"), "{sdl}");
    assert!(sdl.contains("postEvent: Post\n"), "{sdl}");

    let sent = collect(me("u1"), "subscription { postEvent { id title } }").await;
    let events: Vec<_> = sent.iter().map(|e| e["data"]["postEvent"].clone()).collect();
    assert_eq!(events, [json!({ "id": "p1", "title": "A1" }), json!(null)]);

    assert!(sent.iter().all(|event| event.get("errors").is_none()), "a null is no error: {sent:?}");

    let mine = collect(me("u2"), "subscription { mine { id } }").await;
    assert_eq!(mine[0]["data"]["mine"], json!([{ "id": "p3" }]));

    let flaky = collect(me("u1"), "subscription { flaky }").await;
    assert_eq!(flaky.len(), 2, "the event after the error never comes: {flaky:?}");
    assert_eq!(flaky[0]["data"]["flaky"], 1);
    assert_eq!(flaky[1]["errors"][0]["message"], "the source broke");

    // a context of another type, and arguments that don't parse: one error each
    let wrong = collect(Arc::new(1u32), "subscription { ticks(n: 2) }").await;
    assert_eq!(wrong.len(), 1);
    assert_eq!(wrong[0]["errors"][0]["message"], "Unexpected error.");

    let invalid = collect(me("u1"), "subscription { named(n: 3) }").await;
    assert_eq!(invalid.len(), 1);
    assert!(invalid[0]["errors"][0]["message"].as_str().unwrap().starts_with("invalid arguments"), "{invalid:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "rumble: implement_object() must be called before the first request")]
async fn configuring_after_the_build_panics() {
    let url = database("late_config");
    let b = connect(&url).await;
    expose(&b);

    let r = built(b);
    r.implement_object::<Post>();
}

/// Changes may come from anywhere while the app still declares its fields.
#[tokio::test(flavor = "multi_thread")]
async fn announcing_changes_does_not_build_the_schema() {
    let url = database("early_changes");
    let b = connect(&url).await;
    b.changed("posts");
    b.updated("posts", ["p1"]);
    b.deleted("posts", ["p2"]);
    assert_eq!((b.active_subscriptions(), b.shared_subscription_groups()), (0, 0));

    expose(&b);
    built(b);
}

/// The source of a subscription field may wait for long before it reads.
#[tokio::test(flavor = "multi_thread")]
async fn the_source_of_a_subscription_goes_by_the_abilities_of_the_moment() {
    let url = database("source_abilities");
    let b = connect(&url).await;
    let revoked = Arc::new(AtomicBool::new(false));
    let is_revoked = revoked.clone();
    b.abilities::<Post>().allow("read").when(move |_: &Me| {
        let is_revoked = is_revoked.load(Ordering::SeqCst);
        if is_revoked { Post::fields().owner_id().eq("nobody") } else { Post::fields().owner_id().eq("u1") }
    });
    expose(&b);

    let (go, wait) = tokio::sync::mpsc::unbounded_channel::<()>();
    let wait = Arc::new(tokio::sync::Mutex::new(wait));
    b.subscription_field("counts").stream(move |r: rumble::Resolve<Me, ()>| {
        futures_util::stream::unfold((r, wait.clone()), |(r, wait)| async move {
            wait.lock().await.recv().await?;
            let read = r.guarded.count(Post::all()).await;
            let inside = r.transaction(|tx| async move { tx.guarded.count(Post::all()).await }).await;
            let counts = read.and_then(|read| Ok(vec![read as i32, inside? as i32]));
            Some((counts, (r, wait)))
        })
    });

    let rumble = built(b);
    let mut events = rumble.execute_stream(rumble.session(me("u1")), "subscription { counts }");
    go.send(()).unwrap();
    assert_eq!(serde_json::to_value(events.next().await.unwrap()).unwrap()["data"]["counts"], json!([2, 2]));

    revoked.store(true, Ordering::SeqCst);
    go.send(()).unwrap();
    assert_eq!(serde_json::to_value(events.next().await.unwrap()).unwrap()["data"]["counts"], json!([0, 0]));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_request_builds_the_schema() {
    let url = database("lazy_build");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    expose(&b);

    let res = run(&b, Arc::new(()), "{ users(orderBy: {id: asc}) { id } }").await;
    assert_eq!(res["data"]["users"], json!([{ "id": "u1" }, { "id": "u2" }]));

    let late = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.query_field("late")));
    assert!(late.is_err(), "configuring after the first request panics");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_flagged_mutations_become_mcp_tools() {
    let url = database("mcp_tools");
    let b = setup!(&url).mcp(true).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    b.implement_object::<User>();
    b.implement_query::<User>();
    b.mutation_field("archive").mcp().resolve(|_: rumble::Resolve<(), ()>| async move { Ok(true) });
    b.mutation_field("purge").resolve(|_: rumble::Resolve<(), ()>| async move { Ok(true) });

    let rumble = built(b);
    let req = http::Request::post("/mcp")
        .header("content-type", "application/json")
        .body(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string())
        .unwrap();

    let (_, _, bytes) = http(&rumble, req).await;
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let tools: Vec<&str> =
        body["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();

    assert!(tools.contains(&"archive"), "{tools:?}");
    assert!(!tools.contains(&"purge"), "{tools:?}");
}

// ------------------------------------------------------------- options

#[tokio::test(flavor = "multi_thread")]
async fn setup_options_reach_the_engine() {
    spans::record();

    let url = database("setup");
    let reported: Arc<Mutex<Vec<String>>> = Default::default();
    let report = reported.clone();
    let b = setup!(&url)
        .default_limit(1)
        .search(rumble::Search::threshold(0.5))
        .cors(rumble::Cors::origins(["https://a.example"]).credentials().allowed_headers(["x-token"]).max_age(600))
        .compression(false)
        .rest(rumble::RestConfig::default().base_path("/rest").relation_depth(2))
        .subscription_debounce(Duration::ZERO)
        .multiplex_subscriptions(false)
        .max_subscription_lifetime(Duration::from_millis(300))
        .limits(rumble::Limits { max_aliases: Some(1), ..Default::default() })
        // a slot name Postgres refuses: the feed says so instead of holding a slot
        .change_feed(rumble::change_feed::ChangeFeed { slot: "Not-A-Slot!".into(), ..Default::default() })
        .on_error(move |e: &Error| report.lock().unwrap().push(e.message().to_string()))
        .instance("instance-7")
        .connect()
        .await
        .unwrap();

    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);
    b.query_field("big").resolve(|_: rumble::Resolve<()>| async { Ok("x".repeat(4000)) });

    let rumble = built(b);

    // the default limit caps every list, whatever is asked for
    let res = run(&rumble, Arc::new(()), "{ users { id } }").await;
    assert_eq!(res["data"]["users"].as_array().unwrap().len(), 1, "{res}");

    let res = run(&rumble, Arc::new(()), "{ users(limit: 2) { id } }").await;
    assert_eq!(res["data"]["users"].as_array().unwrap().len(), 1, "{res}");
    // search is on: the argument exists
    assert!(rumble.sdl().contains("search: UserSearchInputArgument"), "{}", rumble.sdl());

    // the limits
    let res = run(&rumble, Arc::new(()), "{ a: users { id } b: users { id } }").await;
    assert_eq!(res["errors"][0]["message"], "the document has more than 1 aliases", "{res}");
    // the instance names the spans
    assert!(!spans::find("graphql.execute", "rumble.instance", "instance-7").is_empty());

    // CORS
    let preflight = http::Request::builder()
        .method("OPTIONS")
        .uri("/graphql")
        .header("origin", "https://a.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "x-token")
        .body(String::new())
        .unwrap();

    let (_, headers, _) = http(&rumble, preflight).await;
    assert_eq!(headers["access-control-allow-origin"], "https://a.example");
    assert_eq!(headers["access-control-allow-credentials"], "true");
    assert!(headers["access-control-allow-headers"].to_str().unwrap().contains("x-token"), "{headers:?}");
    assert_eq!(headers["access-control-max-age"], "600");

    // no compression
    let big = http::Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept-encoding", "gzip")
        .body(json!({ "query": "{ big }" }).to_string())
        .unwrap();

    let (status, headers, _) = http(&rumble, big).await;
    assert_eq!(status, 200);
    assert!(headers.get("content-encoding").is_none(), "{headers:?}");

    // REST at its base path, with relations two levels deep
    let (status, _, body) = http(&rumble, http::Request::get("/rest/user/u1").body(String::new()).unwrap()).await;
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["posts"][0]["owner"]["id"], "u1", "{body}");

    // equal subscriptions don't share runs, and end after their lifetime
    let query = r#"subscription { user(id: "u1") { name } }"#;
    let mut a = rumble.execute_stream(rumble.session(Arc::new(())), query);
    let mut b = rumble.execute_stream(rumble.session(Arc::new(())), query);
    assert!(a.next().await.unwrap().errors.is_empty());
    assert!(b.next().await.unwrap().errors.is_empty());
    assert_eq!(rumble.shared_subscription_groups(), 0);

    let last = tokio::time::timeout(Duration::from_secs(2), a.next()).await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&last.errors).unwrap()[0]["extensions"]["code"], rumble::SUBSCRIPTION_EXPIRED);
    drop((a, b));

    // the change feed tried to start
    let mut tried = false;
    for _ in 0..100 {
        if reported.lock().unwrap().iter().any(|m| m.starts_with("change feed: ") && m.contains("Not-A-Slot!")) {
            tried = true;
            break;
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    assert!(tried, "{reported:?}");
}

// ------------------------------------------------- what is on

#[tokio::test(flavor = "multi_thread")]
async fn search_rest_and_mcp_wait_to_be_turned_on() {
    let url = database("toggles");
    let status = async |r: &Rumble, path: &str| {
        let request = http::Request::get(path).header("x-user", "u1").body(String::new()).unwrap();
        http(r, request).await.0
    };

    let b = connect(&url).await;
    expose(&b);
    let r = built(b);
    assert!(!r.sdl().contains("search:"));
    assert_eq!(run(&r, me("u1"), "{ __typename }").await["data"]["__typename"], "Query");
    // both paths are GraphQL's: a request without a query
    assert_eq!(status(&r, "/api/posts").await, 400);
    assert_eq!(status(&r, "/mcp").await, 400);

    let b = setup!(&url).search(true).rest(true).mcp(true).connect().await.unwrap();
    expose(&b);
    let r = built(b);
    assert!(r.sdl().contains("search:"));
    assert_eq!(status(&r, "/api/posts").await, 200);
    assert_eq!(status(&r, "/mcp").await, 405, "MCP takes POST only");
}

// ------------------------------------------------- misconfiguration

#[tokio::test(flavor = "multi_thread")]
async fn build_rejects_misconfigured_engines() {
    let url = database("misconfig");
    let fresh = || async { connect(&url).await };

    let b = fresh().await;
    assert!(build_err(b).contains("the schema has no queries"));

    let b = setup!(&url).search(rumble::Search::threshold(1.5)).connect().await.unwrap();
    expose(&b);
    assert_eq!(build_err(b), "the search threshold must be between 0 and 1");

    let b = setup!(&url).search(rumble::Search::threshold(-0.1)).connect().await.unwrap();
    expose(&b);
    assert_eq!(build_err(b), "the search threshold must be between 0 and 1");

    // the bounds themselves are fine
    for t in [0.0, 1.0] {
        let b = setup!(&url).search(rumble::Search::threshold(t)).connect().await.unwrap();
        expose(&b);
        assert!(b.build().is_ok());
    }

    let b = setup!(&url).cors(rumble::Cors::any().credentials()).connect().await.unwrap();
    expose(&b);
    assert!(build_err(b).starts_with("cors: `*` can't be combined with credentials"));

    let b = setup!(&url).cors(rumble::Cors::any()).connect().await.unwrap();
    expose(&b);

    let any = built(b);
    let req = http::Request::post("/graphql")
        .header("origin", "https://x.example")
        .header("content-type", "application/json")
        .body(json!({ "query": "{ __typename }" }).to_string())
        .unwrap();

    assert_eq!(http(&any, req).await.1["access-control-allow-origin"], "*");

    // named search columns need search, and must hold text
    let b = setup!(&url).connect().await.unwrap();
    expose(&b);
    b.implement_object::<Post>().search(|p| p.title());
    let turn_on = "turn it on with `search: true` (Rust: `.search(true)`)";
    assert_eq!(build_err(b), format!("search on `post` names columns, but search is off; {turn_on}"));

    let b = setup!(&url).search(true).connect().await.unwrap();
    expose(&b);
    b.implement_object::<Post>().search(|p| p.published());
    assert_eq!(build_err(b), "search on `post` names `published`, which is not a text column");

    // a query needs its object type, and two different names
    let b = fresh().await;
    b.implement_query::<User>();
    assert_eq!(build_err(b), "`user` needs an object type before it gets a query");

    let b = fresh().await;
    b.implement_object::<User>();
    b.implement_query::<User>().list_name("user");
    assert_eq!(build_err(b), "`user` has the same plural and singular name; set the query names explicitly");

    // custom fields returning rows need the model's object type
    let b = fresh().await;
    b.implement_object::<User>();
    b.implement_query::<User>();
    b.query_field("latest").resolve(|_: rumble::Resolve<(), ()>| async { Ok(None::<Post>) });
    assert_eq!(build_err(b), "a custom field returns a model that has no object type");

    let b = fresh().await;
    b.implement_object::<User>();
    b.implement_query::<User>();

    b.subscription_field("latest")
        .stream(|_: rumble::Resolve<(), ()>| futures_util::stream::empty::<Result<Vec<Post>, Error>>());

    assert_eq!(build_err(b), "a custom field returns a model that has no object type");

    // a type the schema does not know
    let b = fresh().await;
    b.implement_object::<User>();
    b.implement_query::<User>();

    b.query_field("odd")
        .returns("Nonexistent!")
        .resolve(|_: rumble::Resolve<(), ()>| async { Ok(rumble::Raw(json!(1))) });

    let message = build_err(b);
    assert!(message.starts_with("invalid schema:") && message.contains("Nonexistent"), "{message}");
}

// ------------------------------------------------------- schema shapes

#[tokio::test(flavor = "multi_thread")]
async fn object_query_and_count_configuration_shapes_the_schema() {
    let url = database("shapes");
    let b = setup!(&url).search(true).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    // posts: listed only when published, shown one by one when they are yours
    b.abilities::<Post>().allow("browse").when(Post::fields().published().eq(true));
    b.abilities::<Post>().allow("show").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<User>().name("Person").no_search();
    b.implement_object::<Post>().name("Article").search(|p| p.title());
    b.implement_query::<User>().list_name("people").single_name("person");
    b.implement_query::<Post>().list_name("articles").single_name("article").list_action("browse").read_action("show");
    b.implement_count::<Post>().name("articleCount").list_action("browse");
    b.implement_count::<User>();

    // a custom field may take a column's place
    b.implement_object::<User>()
        .field("name")
        .resolve(|r: rumble::Resolve<Me, (), User>| async move { Ok(r.parent.name.to_uppercase()) });

    let rumble = built(b);
    let sdl = rumble.sdl();
    for line in [
        "type Person {",
        "type Article {",
        "people(where: PersonWhereInputArgument, orderBy: PersonOrderInputArgument, limit: Int, offset: Int): [Person!]!",
        "person(id: ID!): Person!",
        "articles(where: ArticleWhereInputArgument, orderBy: ArticleOrderInputArgument, limit: Int, offset: Int, search: ArticleSearchInputArgument): [Article!]!",
        "articleCount(where: ArticleWhereInputArgument): Int!",
        "usersCount(where: PersonWhereInputArgument): Int!",
        "enum ArticleSearchFieldEnum {\n\ttitle\n}",
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }

    assert!(!sdl.contains("PersonSearchInputArgument"), "no search on people");

    let res = run(
        &rumble,
        me("u1"),
        r#"{ articles(orderBy: {id: asc}) { id } articleCount article(id: "p2") { title } usersCount }"#,
    )
    .await;

    assert!(res["errors"].is_null(), "{res}");
    assert_eq!(res["data"]["articles"], json!([{ "id": "p1" }]));
    assert_eq!(res["data"]["articleCount"], 1);
    assert_eq!(res["data"]["article"]["title"], "A2", "the single query checks `show`");
    assert_eq!(res["data"]["usersCount"], 2);

    let res = run(&rumble, me("u2"), r#"{ article(id: "p1") { title } }"#).await;
    assert_eq!(res["errors"][0]["message"], "article not found");
    assert_eq!(res["errors"][0]["extensions"]["code"], "NOT_FOUND");

    let res = run(&rumble, me("u1"), r#"{ person(id: "u2") { name } }"#).await;
    assert_eq!(res["data"]["person"]["name"], "BOB");
}

#[derive(Debug, toasty::Model)]
struct ReadingList {
    #[key]
    id: String,
    list_title: String,
    #[index]
    last_reader_id: String,
    #[belongs_to(key = last_reader_id, references = id)]
    last_reader: toasty::Deferred<User>,
}

/// Rust names in the API are in the case GraphQL uses.
#[tokio::test(flavor = "multi_thread")]
async fn names_of_models_and_fields_are_camel_case() {
    let url = database("camel_case");
    let sql = "create table reading_lists
            (id text primary key, list_title text not null, last_reader_id text not null references users(id));
        insert into reading_lists values ('l1','Rust','u1'), ('l2','SQL','u2');";

    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let b = rumble::rumble()
        .models(toasty::models!(User, Post, ReadingList))
        .driver(PostgreSQL::new(&url).unwrap())
        .is_ai(|me: &Me| me.id == "ai")
        .search(true)
        .connect()
        .await
        .unwrap();

    b.abilities::<User>().allow("read");
    b.abilities::<ReadingList>().allow("read");
    b.abilities::<ReadingList>().hide_columns_from_ai(|l| l.list_title());
    b.implement_object::<User>();
    b.implement_object::<ReadingList>().search(|l| l.list_title());
    b.implement_query::<ReadingList>();
    b.implement_count::<ReadingList>();

    let rumble = built(b);
    let sdl = rumble.sdl();
    for line in ["listTitle: String!", "lastReaderId: ID!", "readingList(id: ID!): ReadingList!", "readingListsCount("]
    {
        assert!(sdl.contains(line), "`{line}` missing in {sdl}");
    }

    let query = r#"{
        readingLists(where: { lastReader: { name: { eq: "Ada" } } }, orderBy: { lastReaderId: asc }) {
            id listTitle lastReader { name }
        }
        readingList(id: "l2") { lastReaderId }
        readingListsCount
    }"#;

    let res = run(&rumble, me("u1"), query).await;
    assert_eq!(
        res["data"],
        json!({
            "readingLists": [{ "id": "l1", "listTitle": "Rust", "lastReader": { "name": "Ada" } }],
            "readingList": { "lastReaderId": "u2" },
            "readingListsCount": 2,
        }),
        "{res}"
    );

    let hidden = run(&rumble, me("ai"), "{ readingLists { listTitle } }").await.to_string();
    assert!(!hidden.contains("Rust"), "{hidden}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relations_to_models_without_object_type_are_left_out() {
    let url = database("hidden_relation");
    let b = connect(&url).await;
    b.abilities::<Post>().allow("read");
    b.implement_object::<Post>();
    b.implement_query::<Post>();
    // a count of a model without object type has no `where`
    b.implement_count::<User>();

    let rumble = built(b);
    let sdl = rumble.sdl();
    assert!(
        sdl.contains("type Post {\n\tid: ID!\n\ttitle: String!\n\tpublished: Boolean!\n\townerId: ID!\n}"),
        "no field for the user: {sdl}"
    );

    assert!(!sdl.contains("type User"), "{sdl}");
    assert!(sdl.contains("\tusersCount: Int!\n"), "{sdl}");

    let res = run(&rumble, Arc::new(()), "{ usersCount }").await;
    assert_eq!(res["data"]["usersCount"], 0, "no rule grants reading users: {res}");
}

#[test]
fn limits_for_development_lift_document_limits_only() {
    let dev = rumble::Limits::development();
    assert_eq!((dev.max_filter_joins, dev.max_jit_subqueries), (Some(10), Some(32)), "they protect the database");
    let prod = rumble::Limits::default();
    assert_eq!(
        (dev.max_depth, dev.max_complexity, dev.max_directives, dev.max_aliases, dev.max_rows, dev.max_document_bytes),
        (None, None, None, None, None, None)
    );

    assert_eq!(dev.max_body_bytes, prod.max_body_bytes);
    assert_eq!(dev.query_timeout, Some(Duration::from_secs(30)));
    assert_eq!(dev.connection_init_timeout, Some(Duration::from_secs(3)));
    assert_eq!((dev.max_connection_operations, dev.write_wait), (Some(100), Some(Duration::from_secs(10))));
}

// ------------------------------------------------------ custom outputs

#[tokio::test(flavor = "multi_thread")]
async fn custom_fields_returning_rows_read_them_through_abilities() {
    let url = database("custom_rows");
    let b = connect(&url).await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    expose(&b);
    // the GraphQL type follows the Rust one: `Vec<Post>`, `Option<Post>`, `User`
    b.query_field("none").resolve(|_: rumble::Resolve<Me, ()>| async { Ok(Vec::<Post>::new()) });
    b.query_field("single").resolve(|_: rumble::Resolve<Me, ()>| async { Ok(vec![post("p3")]) });
    b.query_field("maybe").resolve(|_: rumble::Resolve<Me, ()>| async { Ok(Some(post("p3"))) });

    b.query_field("author").resolve(|r: rumble::Resolve<Me, ()>| async move {
        // read without the caller's abilities, then read again with them
        let user = r.transaction(|mut tx| async move { Ok(User::get_by_id(&mut tx.toasty, "u1").await?) }).await?;
        Ok(user)
    });

    let rumble = built(b);
    let res = run(&rumble, me("u2"), "{ none { id } single { id } maybe { title } }").await;
    assert_eq!(res["data"], json!({ "none": [], "single": [{ "id": "p3" }], "maybe": { "title": "B1" } }), "{res}");

    let res = run(&rumble, me("u1"), "{ single { id } maybe { title } }").await;
    assert_eq!(res["data"], json!({ "single": [], "maybe": null }), "u1 may not read p3: {res}");

    // relations of a row from a custom field, with their own arguments
    let res = run(
        &rumble,
        me("u1"),
        r#"{ author { name posts(orderBy: {id: desc}, where: {title: {ne: "zzz"}}) { id owner { id } } } }"#,
    )
    .await;

    assert_eq!(
        res["data"]["author"],
        json!({ "name": "Ada", "posts": [{ "id": "p2", "owner": { "id": "u1" } }, { "id": "p1", "owner": { "id": "u1" } }] }),
        "{res}"
    );

    let sdl = rumble.sdl();
    for line in ["none: [Post!]!", "maybe: Post\n", "author: User!"] {
        assert!(sdl.contains(line), "missing `{line}` in {sdl}");
    }
}

// --------------------------------------------------------------- limits

/// Nobody waits for a read after the timeout, and Postgres ends it as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_takes_too_long_ends_in_postgres() {
    let url = database("overdue");
    let timeout = Some(Duration::from_millis(200));
    let limits = rumble::Limits { query_timeout: timeout, ..Default::default() };
    let b = setup!(&url).limits(limits).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    expose(&b);
    let rumble = built(b);

    let (admin, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    admin.batch_execute("begin; lock table users in access exclusive mode").await.unwrap();
    let res = run(&rumble, Arc::new(()), "{ users { id } }").await;
    assert_eq!(res["errors"][0]["extensions"]["code"], "TIMEOUT", "{res}");

    let waiting = "select count(*) from pg_locks where not granted and database = \
        (select oid from pg_database where datname = current_database())";

    let ended = async {
        while admin.query_one(waiting, &[]).await.unwrap().get::<_, i64>(0) > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(5), ended).await.expect("Postgres still works on it");
    admin.batch_execute("rollback").await.unwrap();

    let res = run(&rumble, Arc::new(()), "{ users { id } }").await;
    assert!(res["errors"].is_null(), "{res}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_is_refused_when_its_lists_multiply_to_too_many_rows() {
    let url = database("rows");
    let b = setup!(&url).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);

    let rumble = built(b);
    let error = |q: &'static str| {
        let rumble = rumble.clone();
        async move { run(&rumble, Arc::new(()), q).await["errors"][0]["message"].as_str().map(str::to_owned) }
    };

    // 100 users, 100 posts of each, their owners, and 100 posts of each owner
    let there_and_back = "{ users { posts { owner { posts { id } } } } }";
    let refused =
        "the document can return 1020100 rows, more than 100000: give its lists a smaller `limit` (limits.maxRows)";
    assert_eq!(error(there_and_back).await.as_deref(), Some(refused));

    let shorter = "{ users(limit: 10) { posts(limit: 10) { owner { posts { id } } } } }";
    assert_eq!(error(shorter).await, None, "10 + 100 + 100 + 10000 rows");

    // the lists of all fields add up
    let twice = "{ a: users { posts { id } } b: users(limit: 1000) { posts { id } } }";
    assert_eq!(error(twice).await, None, "a limit above the default reads as many rows as the default");
    let often =
        "{ a: users { posts { id } } b: users { posts { id } } c: users { posts { id } } d: users { posts { id } }
        e: users { posts { id } } f: users { posts { id } } g: users { posts { id } } h: users { posts { id } }
        i: users { posts { id } } j: users { posts { id } } }";
    assert!(error(often).await.is_some_and(|e| e.starts_with("the document can return 101000 rows")));
}

#[tokio::test(flavor = "multi_thread")]
async fn max_rows_can_be_lifted() {
    let url = database("rows_lifted");
    let b = setup!(&url).limits(rumble::Limits { max_rows: None, ..Default::default() }).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);

    let res = run(&built(b), Arc::new(()), "{ users { posts { owner { posts { id } } } } }").await;
    assert!(res["errors"].is_null(), "{res}");
}

#[tokio::test(flavor = "multi_thread")]
async fn document_limits_count_aliases_length_and_depth() {
    let url = database("guard");
    let limits = rumble::Limits {
        max_aliases: Some(2),
        max_document_bytes: Some(150),
        max_depth: Some(3),
        ..Default::default()
    };

    let b = setup!(&url).limits(limits).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);

    let rumble = built(b);
    let errors = |q: &'static str| {
        let rumble = rumble.clone();

        async move {
            let res = run(&rumble, Arc::new(()), q).await;

            res["errors"]
                .as_array()
                .map(|e| e.iter().map(|e| e["message"].as_str().unwrap().to_string()).collect())
                .unwrap_or_else(Vec::<String>::new)
        }
    };

    // aliases count in inline fragments and fragments too
    let three = "{ a: users { id } ... on Query { b: users { id } } ...F } fragment F on Query { c: users { id } }";
    assert_eq!(errors(three).await, ["the document has more than 2 aliases"]);

    let two = "{ a: users { id } ... on Query { b: users { id } } ...F } fragment F on Query { users { id } }";
    assert_eq!(errors(two).await, Vec::<String>::new());

    let long = "{ users { id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name id name } }";
    assert_eq!(errors(long).await, ["the document is longer than 150 bytes"]);

    let deep = errors("{ users { posts { owner { id } } } }").await;
    assert_eq!(deep.len(), 1, "{deep:?}");
    assert_eq!(errors("{ users { posts { id } } }").await, Vec::<String>::new());
    // introspection is off without API docs
    assert_eq!(errors("{ __schema { queryType { name } } }").await.len(), 1);

    // API docs bring introspection, however deep, and leave the limits
    let b = setup!(&url)
        .limits(rumble::Limits { max_aliases: Some(2), max_depth: Some(2), ..Default::default() })
        .api_docs(true)
        .connect()
        .await
        .unwrap();

    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read");
    expose(&b);

    let dev = built(b);
    let res = run(&dev, Arc::new(()), three).await;
    assert_eq!(res["errors"][0]["message"], "the document has more than 2 aliases");

    let explorer = "{ __schema { types { ...T } } } fragment T on __Type { fields { args { type { ofType { ofType { name } } } } } }";
    let res = run(&dev, Arc::new(()), explorer).await;
    assert!(res["errors"].is_null() && res["data"]["__schema"]["types"].is_array(), "{res}");

    let all_by_all = "{ __type(name: \"User\") { fields { type { fields { type { fields { name } } } } } } }";
    let res = run(&dev, Arc::new(()), all_by_all).await;
    assert_eq!(res["errors"][0]["message"], "Introspection is nested too deep.");
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_queries_time_out_but_mutations_do_not() {
    let url = database("timeout");
    let limits = rumble::Limits { query_timeout: Some(Duration::from_millis(100)), ..Default::default() };
    let b = setup!(&url).limits(limits).connect().await.unwrap();
    b.abilities::<User>().allow("read");
    expose(&b);

    let slow = |_: rumble::Resolve<(), ()>| async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok(true)
    };

    b.query_field("slow").resolve(slow);
    b.mutation_field("slowly").resolve(slow);

    let rumble = built(b);
    let started = std::time::Instant::now();
    let res = run(&rumble, Arc::new(()), "{ slow }").await;
    assert!(started.elapsed() < Duration::from_millis(350), "cut at the timeout");

    assert_eq!(
        res,
        json!({ "data": null, "errors": [{ "message": "the query took too long", "extensions": { "code": "TIMEOUT" } }] })
    );

    let res = run(&rumble, Arc::new(()), "mutation { slowly }").await;
    assert_eq!(res["data"]["slowly"], true);

    let res = run(&rumble, Arc::new(()), "{ users { id } }").await;
    assert!(res["errors"].is_null());
}

// ------------------------------------------------------------ telemetry

/// Records every span with its fields, for the whole test binary.
mod spans {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    #[derive(Clone, Debug, Default)]
    pub struct Span {
        pub name: String,
        pub fields: HashMap<String, String>,
    }

    struct Fields<'a>(&'a mut HashMap<String, String>);

    impl Visit for Fields<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }

    struct Recorder;

    /// The index of a span in [`SPANS`].
    struct Index(usize);

    static SPANS: Mutex<Vec<Span>> = Mutex::new(Vec::new());

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>> Layer<S> for Recorder {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let mut spans = SPANS.lock().unwrap();
            let mut fields = HashMap::new();
            attrs.record(&mut Fields(&mut fields));
            ctx.span(id).unwrap().extensions_mut().insert(Index(spans.len()));
            spans.push(Span { name: attrs.metadata().name().into(), fields });
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            let index = ctx.span(id).unwrap().extensions().get::<Index>().unwrap().0;
            values.record(&mut Fields(&mut SPANS.lock().unwrap()[index].fields));
        }
    }

    /// Starts recording (once per binary).
    pub fn record() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Recorder)).unwrap()
        });
    }

    /// The spans named `name` whose `field` is `value`.
    pub fn find(name: &str, field: &str, value: &str) -> Vec<Span> {
        SPANS
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.name == name && s.fields.get(field).map(String::as_str) == Some(value))
            .cloned()
            .collect()
    }

    pub fn named(name: &str) -> Vec<Span> {
        SPANS.lock().unwrap().iter().filter(|s| s.name == name).cloned().collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn operation_spans_follow_the_telemetry_config() {
    spans::record();

    let url = database("telemetry");
    let engine = |telemetry: rumble::TelemetryConfig, instance: &'static str| {
        let url = url.clone();

        async move {
            let b = setup!(&url).telemetry(telemetry).instance(instance).connect().await.unwrap();
            b.abilities::<User>().allow("read");
            expose(&b);

            b.mutation_field("touch")
                .arg("note", "String")
                .arg("n", "Int")
                .resolve(|_: rumble::Resolve<(), rumble::Raw>| async { Ok(true) });

            b.query_field("fail")
                .resolve(|_: rumble::Resolve<(), ()>| async { Err::<bool, _>(Error::internal("the real reason")) });

            built(b)
        }
    };

    let request = || {
        async_graphql::Request::new("query First { users { id } } mutation Second($secret: String, $keep: Int) { touch(note: $secret, n: $keep) }")
            .operation_name("Second")
            .variables(async_graphql::Variables::from_json(json!({ "secret": "hunter2", "keep": 1 })))
    };

    // the operation picked by name, variables redacted
    let redacting = rumble::TelemetryConfig::default().redact(|mut vars| {
        vars.as_object_mut().unwrap().remove("secret");
        Some(vars)
    });

    let a = engine(redacting, "telemetry-a").await;
    let res = a.execute(a.session(Arc::new(())), request()).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let span = &spans::find("graphql.execute", "rumble.instance", "telemetry-a")[0];
    assert_eq!(span.fields["graphql.operation.name"], "Second");
    assert_eq!(span.fields["graphql.operation.type"], "mutation");
    assert_eq!(span.fields["graphql.variables"], r#"{"keep":1}"#);
    assert!(span.fields["graphql.document"].starts_with("query First"));
    assert_eq!(span.fields["rumble.transport"], "direct");

    // a failed operation carries the unmasked message
    let failing = http::Request::post("/graphql")
        .header("content-type", "application/json")
        .body(json!({ "query": "query Failing { fail }" }).to_string())
        .unwrap();

    let (_, _, body) = http(&a, failing).await;
    let res: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(res["errors"][0]["message"], "Unexpected error.");

    let failed = &spans::find("graphql.execute", "graphql.operation.name", "Failing")[0];
    assert_eq!(failed.fields["otel.status_code"], "ERROR");
    assert_eq!(failed.fields["otel.status_message"], "the real reason");
    assert_eq!(failed.fields["rumble.transport"], "graphql");
    assert_eq!(failed.fields["graphql.operation.type"], "query");

    // nothing of the request when told so; a redaction may drop them all
    let quiet = rumble::TelemetryConfig { include_document: false, ..Default::default() }.redact(|_| None);
    let b = engine(quiet, "telemetry-b").await;
    b.execute(b.session(Arc::new(())), request()).await;

    let span = &spans::find("graphql.execute", "rumble.instance", "telemetry-b")[0];
    assert_eq!(span.fields["graphql.operation.name"], "Second");

    assert!(
        !span.fields.contains_key("graphql.document") && !span.fields.contains_key("graphql.variables"),
        "{span:?}"
    );

    // a redaction returning something else than an object attaches nothing
    let c = engine(rumble::TelemetryConfig::default().redact(|_| Some(json!("all of them"))), "telemetry-c").await;
    c.execute(c.session(Arc::new(())), request()).await;

    let span = &spans::find("graphql.execute", "rumble.instance", "telemetry-c")[0];
    assert!(!span.fields.contains_key("graphql.variables"), "{span:?}");

    let d = engine(rumble::TelemetryConfig::default(), "telemetry-d").await;
    d.execute(d.session(Arc::new(())), request()).await;

    let span = &spans::find("graphql.execute", "rumble.instance", "telemetry-d")[0];
    assert!(!span.fields.contains_key("graphql.variables") && span.fields.contains_key("graphql.document"));

    // SQL statements report as db.query spans named after their operation
    let res = a.execute(a.session(Arc::new(())), "query Users { users { id } }").await;
    assert!(res.errors.is_empty());

    let selects = spans::find("db.query", "db.operation.name", "SELECT");
    assert!(selects.iter().any(|s| s.fields["db.query.text"].contains("users")), "{selects:?}");
    assert!(selects.iter().all(|s| s.fields["db.system.name"] == "postgresql" && s.fields["otel.kind"] == "client"));
    // raw SQL too, and a failing statement is marked
    assert!(a.raw("select nonsense from nowhere").await.is_err());

    let failed = spans::find("db.query", "db.query.text", "select nonsense from nowhere");
    assert_eq!(failed[0].fields["otel.status_code"], "ERROR", "{failed:?}");
    assert!(failed[0].fields["otel.status_message"].contains("nowhere"), "{failed:?}");
    assert!(!spans::named("rumble.abilities.prepare").is_empty());
}

/// The instance with its schema built (configuration errors fail the test).
fn built(r: rumble::Rumble) -> rumble::Rumble {
    r.build().unwrap();
    r
}
