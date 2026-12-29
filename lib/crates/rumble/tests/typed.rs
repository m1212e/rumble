//! The typed Rust API against Postgres: DATABASE_URL or the local dev database.

use rumble::async_graphql;
use std::sync::Arc;

use rumble::Rumble;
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

#[derive(Debug, toasty::Model)]
#[table = "profiles"]
struct Profile {
    #[key]
    id: String,
    handle: String,
    bio: Option<String>,
}

/// The request context: who is asking.
#[derive(Clone)]
struct Me {
    id: String,
}

enum Action {
    Read,
}

impl rumble::Action for Action {
    fn name(&self) -> &str {
        match self {
            Action::Read => "read",
        }
    }
}

async fn connect(name: &str) -> Rumble {
    let url = database(name);

    rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .expose_errors(true)
        .search(true)
        .connect()
        .await
        .unwrap()
}

/// The test database: DATABASE_URL, or the local one from dev.docker-compose.yml
/// (as the TS tests use). Without a database the tests fail instead of passing empty.
fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

/// A fresh, seeded database; its URL.
fn database(name: &str) -> String {
    let url = database_url();
    let db = format!("rumble_rs_test_typed_{name}");
    let _ =
        std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("drop database if exists {db}")).output();

    std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("create database {db}")).output().unwrap();

    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let sql = "create table users (id text primary key, name text not null);
        create table posts (id text primary key, title text not null, published bool not null, owner_id text not null references users(id));
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');
        create table profiles (id text primary key, handle text not null, bio text);
        insert into profiles values ('u1','ada','likes tea'),('u2','bob',null);";

    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_db_reads_and_writes_through_abilities() {
    let url = database("db");
    let b = rumble::rumble()
        .models(toasty::models!(User, Post, Profile))
        .driver(PostgreSQL::new(&url).unwrap())
        .connect()
        .await
        .unwrap();

    // a user's name is hidden and required; a profile's bio is hidden and optional
    b.abilities::<User>().allow("read").columns(|u| u.id());
    b.abilities::<Profile>().allow("read").columns(|p| (p.id(), p.handle()));

    b.abilities::<Post>()
        .allow(["read", "create", "update", "delete"])
        .when(|me: &Me| Post::fields().owner_id().eq(&me.id));

    b.implement_object::<User>()
        .field("loud")
        .resolve(|r: rumble::Resolve<Me, (), User>| async move { Ok(r.parent.name.to_uppercase()) });

    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();

    b.mutation_field("exercise").returns("JSON").resolve(|r: rumble::Resolve<Me, rumble::Raw>| async move {
        let ids = |posts: &[Post]| posts.iter().map(|p| p.id.clone()).collect::<Vec<_>>();

        fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
            v.sort();
            v
        }

        let all = r.guarded.find_many(Post::all().order_by(Post::fields().id().desc())).await?;
        let paged = r.guarded.find_many(Post::all().order_by(Post::fields().id().asc()).limit(1).offset(1)).await?;
        let draft = r.guarded.find_first(Post::filter(Post::fields().published().eq(false))).await?;
        let count = r.guarded.count(Post::all()).await?;
        let none = r.guarded.find_many(Post::all()).action("archive").await?;
        let created = r
            .guarded
            .insert(Post::create().id("n1").title("new").published(false).owner_id(r.context.id.clone()))
            .await?;

        let refused = r
            .guarded
            .insert(Post::create().id("n2").title("theirs").published(false).owner_id("u2"))
            .await
            .map(|_| ())
            .unwrap_err();

        let updated =
            r.guarded.update(Post::filter(Post::fields().published().eq(false)), |u| u.title("draft")).await?;

        let deleted = r.guarded.delete(Post::filter_by_id("n1")).await?;
        let profiles = r.guarded.find_many(Profile::all().order_by(Profile::fields().id().asc())).await?;
        let masked = r.guarded.find_many(User::all()).await.map(|_| ()).unwrap_err();
        // the `…_or_throw` twins: a row the caller can't see is missing
        let found = r.guarded.find_first_or_throw(Post::filter_by_id("p1")).await?;
        let theirs = Post::filter_by_id("p3");
        let missing = [
            r.guarded.find_first_or_throw(Post::filter_by_id("p3")).await.map(|_| ()).unwrap_err(),
            r.guarded.update_or_throw(theirs, |u| u.title("x")).await.map(|_| ()).unwrap_err(),
            r.guarded.delete_or_throw(Post::filter_by_id("p3")).await.map(|_| ()).unwrap_err(),
        ];

        let touched = r.guarded.update_or_throw(Post::filter_by_id("p1"), |u| u.title("A1")).await?;

        Ok(rumble::Raw(serde_json::json!({
            "all": ids(&all),
            "paged": ids(&paged),
            "draft": draft.map(|p| p.title),
            "count": count,
            "none": ids(&none),
            "created": created.map(|p| p.title),
            "refused": refused.message(),
            "updated": sorted(updated.iter().map(|p| (p.id.clone(), p.title.clone())).collect()),
            "deleted": ids(&deleted),
            "profiles": profiles.iter().map(|p| (p.handle.clone(), p.bio.clone())).collect::<Vec<_>>(),
            "masked": masked.message(),
            "found": found.id,
            "missing": missing.iter().map(|e| (e.code().map(rumble::ErrorCode::name), e.message().to_string())).collect::<Vec<_>>(),
            "touched": ids(&touched),
        })))
    });

    let rumble = built(b);
    let res = rumble.execute(rumble.session(Arc::new(Me { id: "u1".into() })), "mutation { exercise }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let out = res.data.into_json().unwrap()["exercise"].clone();
    assert_eq!(out["all"], serde_json::json!(["p2", "p1"]), "{out}");
    assert_eq!(out["paged"], serde_json::json!(["p2"]));
    assert_eq!(out["draft"], "A2");
    assert_eq!(out["count"], 2);
    assert_eq!(out["none"], serde_json::json!([]), "no rule grants `archive`");
    assert_eq!(out["created"], "new");
    assert!(out["refused"].as_str().unwrap().contains("Not allowed to create"), "{out}");
    assert_eq!(out["updated"], serde_json::json!([["n1", "draft"], ["p2", "draft"]]));
    assert_eq!(out["deleted"], serde_json::json!(["n1"]));
    assert_eq!(out["profiles"], serde_json::json!([["ada", null], ["bob", null]]), "a hidden optional field is None");

    assert_eq!(
        out["masked"],
        "Not allowed to read `name` of this `user` (make the field an `Option` to read the row without it)"
    );

    assert_eq!(out["found"], "p1");

    assert_eq!(
        out["missing"],
        serde_json::json!([
            ["NOT_FOUND", "No matching `Post` row to read."],
            ["NOT_FOUND", "No matching `post` row to update."],
            ["NOT_FOUND", "No matching `post` row to delete."],
        ]),
        "{out}"
    );

    assert_eq!(out["touched"], serde_json::json!(["p1"]));

    // the same rule for the typed parent of an object field
    let res =
        rumble.execute(rumble.session(Arc::new(Me { id: "u1".into() })), r#"{ user(id: "u1") { id loud } }"#).await;

    assert!(res.errors[0].message.contains("Not allowed to read `name`"), "{:?}", res.errors);
}

#[tokio::test(flavor = "multi_thread")]
async fn filters_prefetch_and_keep_typed_rows() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let b = connect("prefetch").await;
    b.abilities::<Post>().allow("read");

    let fetched = Arc::new(AtomicUsize::new(0));
    let counter = fetched.clone();
    // the titles each caller may see, from a service a query can't reach
    b.abilities::<Post>()
        .filter("read")
        .prefetch(move |me: Arc<Me>| {
            counter.fetch_add(1, Ordering::SeqCst);
            async move { Ok(if me.id == "u1" { vec!["A1".to_string(), "B1".to_string()] } else { vec![] }) }
        })
        .keep(|_, post, titles| titles.contains(&post.title));

    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    let run = |id: &str| {
        let (rumble, session) = (rumble.clone(), rumble.session(Arc::new(Me { id: id.into() })));
        async move { rumble.execute(session, "{ posts(orderBy: {id: asc}) { id } }").await.data.into_json().unwrap() }
    };

    assert_eq!(run("u1").await["posts"], serde_json::json!([{ "id": "p1" }, { "id": "p3" }]));
    assert!(fetched.load(Ordering::SeqCst) >= 1);
    assert_eq!(run("u2").await["posts"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_to_one_row_return_it_or_change_nothing() {
    let b = connect("one_row").await;
    let mine = |me: &Me| Post::fields().owner_id().eq(&me.id);
    b.abilities::<Post>().allow(["update", "delete"]).when(mine);
    b.abilities::<Post>().allow("read").when(Post::fields().title().ne("secret"));
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    b.mutation_field("exercise").returns("JSON").resolve(|r: rumble::Resolve<Me>| async move {
        let code = |e: rumble::Error| (e.code().map(rumble::ErrorCode::name), e.message().to_string());
        let g = &r.guarded;
        let mine = || Post::filter_by_owner_id("u1");
        let refused = [
            g.update_one(Post::filter_by_id("p3"), |p| p.title("x")).await.map(|_| ()).unwrap_err(),
            g.delete_one(Post::filter_by_id("p3")).await.map(|_| ()).unwrap_err(),
            g.update_one(mine(), |p| p.title("x")).await.map(|_| ()).unwrap_err(),
            g.delete_one(mine()).await.map(|_| ()).unwrap_err(),
            // the caller could not read the row afterwards
            g.update_one(Post::filter_by_id("p1"), |p| p.title("secret")).await.map(|_| ()).unwrap_err(),
        ]
        .map(code);

        let before: Vec<_> = g.find_many(Post::all().order_by(Post::fields().id().asc())).await?;
        let updated = g.update_one(Post::filter_by_id("p1"), |p| p.title("new")).await?;
        let deleted = g.delete_one(Post::filter_by_id("p2")).await?;

        Ok(rumble::Raw(serde_json::json!({
            "refused": refused,
            "before": before.iter().map(|p| &p.title).collect::<Vec<_>>(),
            "updated": updated.title,
            "deleted": deleted.title,
            "left": g.count(Post::all()).await?,
        })))
    });

    let rumble = built(b);
    let res = rumble.execute(rumble.session(Arc::new(Me { id: "u1".into() })), "mutation { exercise }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    assert_eq!(
        res.data.into_json().unwrap()["exercise"],
        serde_json::json!({
            "refused": [
                ["NOT_FOUND", "No matching `post` row to update."],
                ["NOT_FOUND", "No matching `post` row to delete."],
                ["BAD_REQUEST", "2 `post` rows match, one was expected."],
                ["BAD_REQUEST", "2 `post` rows match, one was expected."],
                ["NOT_FOUND", "No matching `post` row to update."],
            ],
            "before": ["A1", "A2", "B1"],
            "updated": "new",
            "deleted": "A2",
            "left": 2,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_limit_columns_and_rows_together() {
    let b = connect("rule_columns").await;
    b.abilities::<User>().allow("read").columns(|u| u.id());
    // everything of a rule is limited to its columns, `Allow` too
    b.abilities::<Post>().allow("read").columns(|p| (p.id(), p.title())).when(|me: &Me| match me.id.as_str() {
        "admin" => rumble::Outcome::Allow,
        "" => rumble::Outcome::Deny,
        id => Post::fields().owner_id().eq(id).into(),
    });

    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    let run = |id: &str, fields: &str| {
        let (rumble, session) = (rumble.clone(), rumble.session(Arc::new(Me { id: id.into() })));
        let query = format!("{{ posts(orderBy: {{id: asc}}) {{ {fields} }} }}");
        async move { rumble.execute(session, query).await }
    };

    let cases = [("u2", vec!["B1"]), ("admin", vec!["A1", "A2", "B1"]), ("", vec![])];
    for (id, titles) in cases {
        let expected: Vec<_> = titles.iter().map(|title| serde_json::json!({ "title": title })).collect();
        let res = run(id, "title").await;
        assert_eq!(res.data.into_json().unwrap()["posts"], serde_json::json!(expected), "{id}");

        let hidden = run(id, "published").await;
        assert_eq!(hidden.errors.is_empty(), titles.is_empty(), "{id}: {:?}", hidden.errors);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_without_an_answer_grants_nothing() {
    let b = connect("optional_rule").await;
    b.abilities::<Post>()
        .allow("read")
        .when(|me: &Me| Some(&me.id).filter(|id| !id.is_empty()).map(|id| Post::fields().owner_id().eq(id)));
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    for (id, expected) in [("u2", serde_json::json!([{ "id": "p3" }])), ("", serde_json::json!([]))] {
        let res = rumble.execute(rumble.session(Arc::new(Me { id: id.into() })), "{ posts { id } }").await;
        assert_eq!(res.data.into_json().unwrap()["posts"], expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "not of related models")]
async fn columns_of_related_models_are_refused() {
    let b = connect("related_columns").await;
    b.abilities::<Post>().allow("read").columns(|p| p.owner().name());
}

#[tokio::test(flavor = "multi_thread")]
async fn argument_doc_comments_describe_the_arguments() {
    /// What to look for.
    #[derive(rumble::Args)]
    struct Find {
        /// Part of a title.
        term: String,

        /// At most this many.
        limit: Option<i32>,
    }

    let b = connect("arg_docs").await;
    b.abilities::<Post>().allow("read");
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    b.query_field("find").resolve(|r: rumble::Resolve<(), Find>| async move {
        let limit = r.args.limit.unwrap_or(10) as usize;
        let posts = r.guarded.find_many(Post::all().order_by(Post::fields().id().asc())).await?;
        Ok(posts.into_iter().filter(|p| p.title.contains(&r.args.term)).take(limit).collect::<Vec<_>>())
    });

    let rumble = built(b);
    let sdl = rumble.sdl();
    let find = "\tfind(\n\t\t\"\"\"\n\t\tPart of a title.\n\t\t\"\"\"\n\t\tterm: String!,\n\t\t\"\"\"\n\t\tAt most this many.\n\t\t\"\"\"\n\t\tlimit: Int\n\t): [Post!]!";
    assert!(sdl.contains(find), "{sdl}");

    let res = rumble.execute(rumble.session(Arc::new(())), r#"{ find(term: "1", limit: 1) { id } }"#).await;
    assert_eq!(res.data.into_json().unwrap()["find"], serde_json::json!([{ "id": "p1" }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_models_abilities_and_context() {
    let b = connect("abilities").await;
    b.abilities::<User>().allow(Action::Read).columns(|u| (u.id(), u.name()));
    // published posts, and your own
    b.abilities::<Post>().allow("read").when(Post::fields().published().eq(true));
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.abilities::<User>().allow("update").when(|me: Arc<Me>| async move { Ok(User::fields().id().eq(&me.id)) });
    b.abilities::<User>().allow("delete").when(|_: &Me| None::<toasty::stmt::Expr<bool>>);
    b.implement_object::<User>().no_search();
    b.implement_object::<Post>().search(|p| p.title());
    b.implement_query::<User>();
    b.implement_query::<Post>();
    b.implement_count::<Post>();
    b.implement_count::<User>().name("people").is_allowed(|me: &Me| me.id == "u1");

    let rumble = built(b);

    let as_user = |id: &str| rumble.session(Arc::new(Me { id: id.into() }));
    let run = |id: &'static str, q: &'static str| {
        let s = as_user(id);
        let r = rumble.clone();
        async move { serde_json::to_value(r.execute(s, q).await).unwrap() }
    };

    let ada = run("u1", "{ posts(orderBy: {id: asc}) { id } postsCount }").await;
    assert_eq!(ada["data"]["posts"], serde_json::json!([{ "id": "p1" }, { "id": "p2" }]));
    assert_eq!(ada["data"]["postsCount"], 2);

    let bob = run("u2", "{ users(orderBy: {id: asc}) { name posts(orderBy: {id: asc}) { id } } }").await;
    assert_eq!(
        bob["data"]["users"],
        serde_json::json!([{ "name": "Ada", "posts": [{ "id": "p1" }] }, { "name": "Bob", "posts": [{ "id": "p3" }] }])
    );

    assert_eq!(run("u1", "{ people }").await["data"]["people"], 2);
    assert!(run("u2", "{ people }").await["errors"].is_array());

    // a context of the wrong type is an internal error, not a panic
    let wrong = rumble.execute(rumble.session(Arc::new(42u32)), "{ posts { id } }").await;
    assert!(wrong.errors[0].message.contains("context is not"), "{:?}", wrong.errors);
}

#[tokio::test(flavor = "multi_thread")]
async fn transactions_share_engine_and_toasty() {
    #[derive(rumble::Args)]
    struct Retitle {
        fail: bool,
    }

    let b = connect("tx").await;
    b.abilities::<Post>().allow(["read", "update"]).when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    b.mutation_field("retitle").resolve(|r: rumble::Resolve<Me, Retitle>| async move {
        let fail = r.args.fail;

        r.transaction(|mut tx| async move {
            // through the caller's abilities
            let changed = tx.guarded.update(Post::filter_by_id("p1"), |u| u.title("engine")).await?;
            assert_eq!(changed.len(), 1);
            assert_eq!(changed[0].title, "engine");
            // your own Toasty queries, filtered by the same ability
            Post::filter(Post::fields().id().eq("p2")).update().title("toasty").exec(&mut tx.toasty).await?;

            let mine: Vec<Post> =
                Post::filter(tx.guarded.filter::<Post>(Action::Read).await?).exec(&mut tx.toasty).await?;

            if fail {
                return Err(rumble::Error::bad_request("undo")); // rolls back
            }

            Ok(mine.iter().filter(|p| p.title != "B1").count() as i32)
        })
        .await
    });

    let rumble = built(b);
    let run = |fail: bool| {
        let rumble = rumble.clone();

        async move {
            let session = rumble.session(Arc::new(Me { id: "u1".into() }));
            let res = rumble.execute(session, &format!("mutation {{ retitle(fail: {fail}) }}")).await;
            serde_json::to_value(res).unwrap()
        }
    };

    let titles = || async {
        let res = rumble
            .execute(rumble.session(Arc::new(Me { id: "u1".into() })), "{ posts(orderBy: {id: asc}) { title } }")
            .await;

        serde_json::to_value(res).unwrap()["data"]["posts"].clone()
    };

    assert!(run(true).await["errors"].is_array());
    assert_eq!(titles().await, serde_json::json!([{ "title": "A1" }, { "title": "A2" }]));

    let ok = run(false).await;
    assert_eq!(ok["data"]["retitle"], 2, "{ok}");
    assert_eq!(titles().await, serde_json::json!([{ "title": "engine" }, { "title": "toasty" }]));

    // later transactions reuse the connection
    for _ in 0..3 {
        assert_eq!(run(false).await["data"]["retitle"], 2);
    }
}

#[cfg(feature = "tower")]
#[tokio::test(flavor = "multi_thread")]
async fn serves_as_tower_service() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(database("tower")).unwrap())
        .context(|req: rumble::RequestHead| async move {
            // what middleware put on the request, else a header
            let from_middleware = req.extensions.get::<Me>().map(|me| me.id.clone());
            let id =
                from_middleware.or_else(|| req.headers.get("x-user").and_then(|v| v.to_str().ok()).map(str::to_string));

            Ok(Me { id: id.ok_or_else(|| rumble::Error::unauthenticated("who are you?"))? })
        })
        .connect()
        .await
        .unwrap();

    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    // the schema is built on the first request
    let service = rumble::tower::service(b);
    let post = |user: &'static str, body: &'static str| {
        http::Request::post("/")
            .header("content-type", "application/json")
            .header("x-user", user)
            .body(http_body_util::Full::new(bytes::Bytes::from_static(body.as_bytes())))
            .unwrap()
    };

    let res = service.clone().oneshot(post("u2", r#"{"query":"{ posts { id } }"}"#)).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(&res.into_body().collect().await.unwrap().to_bytes()[..], br#"{"data":{"posts":[{"id":"p3"}]}}"#);

    let mut request = post("nobody", r#"{"query":"{ posts { id } }"}"#);
    request.extensions_mut().insert(Me { id: "u2".into() });

    let res = service.clone().oneshot(request).await.unwrap();
    assert_eq!(&res.into_body().collect().await.unwrap().to_bytes()[..], br#"{"data":{"posts":[{"id":"p3"}]}}"#);

    let big = Box::leak(format!(r#"{{"query":"{}"}}"#, " ".repeat(2 << 20)).into_boxed_str());
    let res = service.clone().oneshot(post("u2", big)).await.unwrap();
    assert_eq!(res.status(), 413);
}

#[cfg(feature = "axum")]
#[tokio::test(flavor = "multi_thread")]
async fn serves_with_axum() {
    use futures_util::{SinkExt, StreamExt};
    use tower::ServiceExt;

    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(database("axum")).unwrap())
        .rest(true)
        .context(|req: rumble::RequestHead| async move {
            let id = match &req.connection_params {
                Some(p) => p["user"].as_str().map(str::to_string),
                None => req.headers.get("x-user").and_then(|v| v.to_str().ok()).map(str::to_string),
            };

            Ok(Me { id: id.ok_or_else(|| rumble::Error::forbidden("who are you?"))? })
        })
        .connect()
        .await
        .unwrap();

    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();

    let rumble = built(b);
    let app = axum::Router::new().nest("/graphql", rumble::axum::router(rumble.clone()));

    // POST
    let request = axum::http::Request::post("/graphql")
        .header("content-type", "application/json")
        .header("x-user", "u2")
        .body(axum::body::Body::from(r#"{"query":"{ posts { id } }"}"#))
        .unwrap();

    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), 200);

    let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    assert_eq!(&body[..], br#"{"data":{"posts":[{"id":"p3"}]}}"#);

    // REST below the mount point
    let request = axum::http::Request::get("/graphql/api/post/p1")
        .header("x-user", "u1")
        .body(axum::body::Body::empty())
        .unwrap();

    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), 200, "{:?}", axum::body::to_bytes(res.into_body(), 1 << 20).await);

    // WebSocket over a real socket
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    let mut req = format!("ws://{addr}/graphql").into_client_request().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", "graphql-transport-ws".parse().unwrap());

    let (mut socket, response) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "graphql-transport-ws");
    socket.send(Message::text(r#"{"type":"connection_init","payload":{"user":"u1"}}"#)).await.unwrap();

    let ack = socket.next().await.unwrap().unwrap();
    assert_eq!(ack.to_text().unwrap(), r#"{"type":"connection_ack"}"#);
    socket.send(Message::text(r#"{"type":"subscribe","id":"1","payload":{"query":"subscription { posts(orderBy: {id: asc}) { id title } }"}}"#)).await.unwrap();

    let first: serde_json::Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();

    assert_eq!(
        first["payload"]["data"]["posts"],
        serde_json::json!([{ "id": "p1", "title": "A1" }, { "id": "p2", "title": "A2" }])
    );

    rumble.raw("update posts set title = 'A2!' where id = 'p2'").await.unwrap();
    rumble.changed("post");

    let next: serde_json::Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();

    assert_eq!(next["payload"]["data"]["posts"][1]["title"], "A2!");
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_fields() {
    #[derive(rumble::Args)]
    struct Greet {
        name: String,
        times: Option<i32>,
        style: Option<Style>,
    }

    /// How to greet.
    #[derive(rumble::Input)]
    struct Style {
        /// In capital letters.
        loud: bool,
        suffix_text: Option<String>,
    }

    /// A greeting.
    #[derive(rumble::Output)]
    struct Greeting {
        /// What to say.
        text: String,
        word_count: i32,
        meta: Meta,
    }

    #[derive(rumble::Output)]
    #[rumble(name = "GreetingMeta")]
    struct Meta {
        #[rumble(name = "by")]
        author: rumble::Id,
        tags: Vec<String>,
        mood: Mood,
    }

    /// How the greeter feels.
    #[derive(rumble::Enum)]
    enum Mood {
        Happy,
        RatherTired,
        #[rumble(name = "MEH")]
        SoSo,
    }

    #[derive(rumble::Args)]
    struct Feel {
        moods: Vec<Mood>,
    }

    let b = connect("fields").await;
    b.abilities::<User>().allow("read");
    b.abilities::<Post>().allow("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();

    b.query_field("greet").resolve(|r: rumble::Resolve<Me, Greet>| async move {
        let style = r.args.style.unwrap_or(Style { loud: false, suffix_text: None });
        let mut text = format!("hi {}, I am {}", r.args.name, r.context.id).repeat(r.args.times.unwrap_or(1) as usize);
        if style.loud {
            text = text.to_uppercase();
        }

        text.push_str(&style.suffix_text.unwrap_or_default());

        let word_count = text.split_whitespace().count() as i32;

        Ok(Greeting {
            text,
            word_count,
            meta: Meta { author: r.context.id.as_str().into(), tags: vec!["warm".into()], mood: Mood::RatherTired },
        })
    });

    b.query_field("feel").resolve(|r: rumble::Resolve<Me, Feel>| async move {
        Ok(r.args
            .moods
            .into_iter()
            .map(|m| match m {
                Mood::SoSo => Mood::Happy,
                other => other,
            })
            .collect::<Vec<_>>())
    });

    b.implement_object::<User>()
        .field("shout")
        .resolve(|r: rumble::Resolve<Me, (), User>| async move { Ok(Some(r.parent.name.to_uppercase())) });

    // hand-written signatures still work
    b.query_field("echo")
        .arg("value", "Int!")
        .returns("Int!")
        .resolve(|r: rumble::Resolve<Me, rumble::Raw>| async move { Ok(rumble::Raw(r.args.0["value"].clone())) });

    // every post, but rumble only shows the ones the caller may read
    b.query_field("allPosts").resolve(|_r: rumble::Resolve<Me, ()>| async move {
        Ok(["p1", "p2", "p3"].into_iter().map(post).collect::<Vec<_>>())
    });

    #[derive(rumble::Args)]
    struct Countdown {
        from: i32,
    }

    b.subscription_field("countdown")
        .stream(|r: rumble::Resolve<Me, Countdown>| futures_util::stream::iter((1..=r.args.from).rev().map(Ok)));

    // events naming posts: each is read through the caller's abilities
    b.subscription_field("postEvents")
        .stream(|_r: rumble::Resolve<Me, ()>| futures_util::stream::iter([Ok(vec![post("p1"), post("p3")])]));

    let rumble = built(b);
    {
        use futures_util::StreamExt;

        let me = || rumble.session(Arc::new(Me { id: "u2".into() }));
        let counts: Vec<_> = rumble
            .execute_stream(me(), "subscription { countdown(from: 3) }")
            .map(|r| serde_json::to_value(&r.data).unwrap()["countdown"].clone())
            .collect()
            .await;

        assert_eq!(counts, [3, 2, 1]);

        let events: Vec<_> = rumble
            .execute_stream(me(), "subscription { postEvents { id title } }")
            .map(|r| serde_json::to_value(&r.data).unwrap()["postEvents"].clone())
            .collect()
            .await;

        assert_eq!(events, [serde_json::json!([{ "id": "p3", "title": "B1" }])]);
        assert!(rumble.sdl().contains("countdown(from: Int!): Int!"), "{}", rumble.sdl());
    }

    let res = rumble
        .execute(
            rumble.session(Arc::new(Me { id: "u2".into() })),
            r#"{ greet(name: "Ada", style: { loud: true, suffixText: "!" }) { text wordCount meta { by tags mood } }
                 user(id: "u1") { shout } echo(value: 7) allPosts { id title } feel(moods: [MEH, RATHER_TIRED]) }"#,
        )
        .await;

    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let json = serde_json::to_value(&res.data).unwrap();
    assert_eq!(
        json["greet"],
        serde_json::json!({ "text": "HI ADA, I AM U2!", "wordCount": 5, "meta": { "by": "u2", "tags": ["warm"], "mood": "RATHER_TIRED" } })
    );

    assert_eq!(json["feel"], serde_json::json!(["HAPPY", "RATHER_TIRED"]));
    assert_eq!(json["echo"], 7);

    let sdl = rumble.sdl();
    for line in [
        "greet(name: String!, times: Int, style: Style): Greeting!",
        "shout: String",
        "\"\"\"\nA greeting.\n\"\"\"\ntype Greeting",
        "wordCount: Int!",
        "meta: GreetingMeta!",
        "input Style {\n\t\"\"\"\n\tIn capital letters.\n\t\"\"\"\n\tloud: Boolean!",
        "\"\"\"\n\tWhat to say.\n\t\"\"\"\n\ttext: String!",
        "suffixText: String",
        "feel(moods: [Mood!]!): [Mood!]!",
        "\"\"\"\nHow the greeter feels.\n\"\"\"\nenum Mood {\n\tHAPPY\n\tRATHER_TIRED\n\tMEH\n}",
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }

    assert_eq!(json["user"]["shout"], "ADA");
    assert_eq!(json["allPosts"], serde_json::json!([{ "id": "p3", "title": "B1" }]));
}

/// A lowercase name for URLs.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[serde(try_from = "String", into = "String")]
struct Slug(String);

impl TryFrom<String> for Slug {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let slug = text.trim().to_lowercase().replace(' ', "-");
        if slug.is_empty() { Err("a slug can't be empty") } else { Ok(Self(slug)) }
    }
}

impl From<Slug> for String {
    fn from(slug: Slug) -> Self {
        slug.0
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn own_scalars() {
    #[derive(rumble::Args)]
    struct Publish {
        slug: Slug,
        page: Option<Page>,
    }

    #[derive(rumble::Input)]
    struct Page {
        aliases: Vec<Slug>,
    }

    #[derive(rumble::Output)]
    struct Published {
        slug: Slug,
        aliases: Vec<Slug>,
        previous: Option<Slug>,
    }

    let b = connect("own_scalars").await;
    b.query_field("publish").resolve(|r: rumble::Resolve<Me, Publish>| async move {
        let Publish { slug, page } = r.args;
        Ok(Published { slug, aliases: page.map_or(vec![], |page| page.aliases), previous: None })
    });

    let rumble = built(b);
    let run = async |query: &str| rumble.execute(rumble.session(Arc::new(Me { id: "u1".into() })), query).await;

    let query = r#"{ publish(slug: " Hello World ", page: { aliases: ["Hi You"] }) { slug aliases previous } }"#;
    let res = run(query).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(
        res.data.into_json().unwrap(),
        serde_json::json!({ "publish": { "slug": "hello-world", "aliases": ["hi-you"], "previous": null } })
    );

    let res = run(r#"{ publish(slug: " ") { slug } }"#).await;
    assert_eq!(res.errors[0].message, "invalid arguments: `slug`: a slug can't be empty");

    let sdl = rumble.sdl();
    for line in
        ["publish(slug: Slug!, page: Page): Published!", "\"\"\"\nA lowercase name for URLs.\n\"\"\"\nscalar Slug"]
    {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }
}

/// Two instances sharing changes: a query subscription on one sees a write on the other.
#[cfg(any(feature = "postgres", feature = "redis"))]
async fn shares_changes(url: &str, a: impl rumble::PubSubBackend, b: impl rumble::PubSubBackend) {
    use futures_util::StreamExt;

    async fn instance(url: &str, pubsub: impl rumble::PubSubBackend) -> rumble::Rumble {
        let b = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(url).unwrap())
            .pubsub(pubsub)
            .connect()
            .await
            .unwrap();

        b.abilities::<User>().allow("read");
        b.abilities::<Post>().allow("read");
        b.implement_object::<User>();
        b.implement_object::<Post>();
        b.implement_query::<Post>();
        built(b)
    }

    let (a, b) = (instance(url, a).await, instance(url, b).await);
    let mut live = a.execute_stream(a.session(Arc::new(())), r#"subscription { post(id: "p1") { title } }"#);

    async fn next(
        s: &mut futures_util::stream::BoxStream<'static, async_graphql::Response>,
    ) -> Option<async_graphql::Response> {
        tokio::time::timeout(std::time::Duration::from_secs(3), s.next()).await.ok().flatten()
    }

    assert_eq!(next(&mut live).await.unwrap().data.into_json().unwrap()["post"]["title"], "A1");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await; // both listening
    b.raw("update posts set title = 'Shared' where id = 'p1'").await.unwrap();
    b.changed("posts"); // a table name, as after raw SQL
    assert_eq!(next(&mut live).await.unwrap().data.into_json().unwrap()["post"]["title"], "Shared");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_pubsub() {
    use rumble::pubsub::PostgresPubSub;

    let url = database("pg_pubsub");
    let (a, b) = (PostgresPubSub::connect(&url).await.unwrap(), PostgresPubSub::connect(&url).await.unwrap());
    shares_changes(&url, a, b).await;
}

#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread")]
async fn redis_pubsub() {
    use rumble::pubsub::RedisPubSub;

    let Ok(redis) = std::env::var("REDIS_URL") else { return };
    let url = database("redis_pubsub");
    let (a, b) = (RedisPubSub::connect(&redis).await.unwrap(), RedisPubSub::connect(&redis).await.unwrap());
    shares_changes(&url, a, b).await;
}

/// Lost connections, of the subscriber and the publisher.
#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread")]
async fn redis_pubsub_connects_again() {
    use rumble::PubSubBackend;
    use rumble::pubsub::RedisPubSub;

    let Ok(url) = std::env::var("REDIS_URL") else { return };
    let pubsub = RedisPubSub::connect(&url).await.unwrap().channel("rumble_rs_test_lost");
    let got: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let deliver: rumble::pubsub::Deliver = std::sync::Arc::new({
        let got = got.clone();
        move |m: &str| got.lock().unwrap().push(m.into())
    });

    let lost = pubsub.subscribe(deliver.clone()).await.unwrap();
    let mut admin = redis::Client::open(url).unwrap().get_multiplexed_async_connection().await.unwrap();
    for kind in ["pubsub", "normal"] {
        let _: i64 = redis::cmd("CLIENT").arg(&["KILL", "TYPE", kind]).query_async(&mut admin).await.unwrap();
    }

    let error = tokio::time::timeout(std::time::Duration::from_secs(3), lost).await.unwrap().unwrap_err();
    assert_eq!(error.message(), "redis pubsub: connection lost");

    let listening = tokio::spawn(pubsub.subscribe(deliver).await.unwrap());
    pubsub.publish("after".into()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(*got.lock().unwrap(), ["after"]);
    listening.abort();
}

/// Rules, filters and count guards may treat AI agents differently.
#[tokio::test(flavor = "multi_thread")]
async fn rules_filters_and_guards_know_ai_callers() {
    use rumble::{Grant, Outcome};
    use serde_json::json;

    struct Caller {
        agent: bool,
    }

    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(database("ai_rules")).unwrap())
        .is_ai(|c: &Caller| c.agent)
        .connect()
        .await
        .unwrap();

    let by_title = |title: &str| Post::fields().title().eq(title.to_string());
    b.abilities::<User>().allow("read");
    b.abilities::<User>().filter("read").by(|f: rumble::FilterArgs<Caller, User>| async move {
        Ok(f.entities.into_iter().filter(|user| !f.is_ai || user.id == "u1").collect())
    });

    // agents read one post, and update none
    b.abilities::<Post>()
        .allow("read")
        .columns(|p| (p.id(), p.title()))
        .when(move |_: &Caller, is_ai: bool| if is_ai { Grant::from(by_title("A1")) } else { Grant::all() });
    b.abilities::<Post>()
        .allow("update")
        .when(|_: Arc<Caller>, is_ai: bool| async move { Ok(if is_ai { Outcome::Deny } else { Outcome::Allow }) });

    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();
    b.implement_count::<Post>().is_allowed(|_: &Caller, is_ai: bool| !is_ai);
    b.query_field("updatable").resolve(|r: rumble::Resolve<Caller>| async move {
        let posts = r.guarded.find_many(Post::all()).action("update").await?;
        Ok(posts.len() as i32)
    });

    let r = built(b);
    let run = async |agent: bool, query: &str| {
        let res = r.execute(r.session(Arc::new(Caller { agent })), query).await;
        serde_json::to_value(res).unwrap()
    };

    let lists = "{ users(orderBy: {id: asc}) { id } posts(orderBy: {id: asc}) { title } updatable }";
    let person = run(false, lists).await["data"].clone();
    let agent = run(true, lists).await["data"].clone();
    assert!(person["users"].as_array().unwrap().len() > 1 && person["posts"].as_array().unwrap().len() > 1, "{person}");
    assert!(person["updatable"].as_i64().unwrap() > 0, "{person}");
    assert_eq!(agent, json!({ "users": [{ "id": "u1" }], "posts": [{ "title": "A1" }], "updatable": 0 }));

    assert!(run(false, "{ postsCount }").await["data"]["postsCount"].as_i64().unwrap() > 1);
    assert!(run(true, "{ postsCount }").await["errors"].is_array());
}

/// Agents over MCP: tools from the schema, through abilities, with what is
/// hidden from AI left out.
#[cfg(feature = "tower")]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_and_ai_privacy() {
    use rumble::McpConfig;

    struct Caller {
        id: String,
        agent: bool,
    }

    let url = database("mcp");

    async fn engine(url: &str, hide_posts: bool) -> rumble::Rumble {
        let b = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(url).unwrap())
            .mcp(McpConfig::default().mutations())
            .is_ai(|c: &Caller| c.agent)
            .context(|_| async { Ok(Caller { id: "u1".into(), agent: false }) })
            .connect()
            .await
            .unwrap();

        b.abilities::<User>().allow("read");
        b.abilities::<Post>().allow("read").when(|c: &Caller| Post::fields().owner_id().eq(&c.id));
        b.abilities::<User>().hide_columns_from_ai(|u| u.name());

        if hide_posts {
            b.abilities::<Post>().hide_from_ai();
        }

        b.implement_object::<User>();
        b.implement_object::<Post>();
        b.implement_query::<User>();
        b.implement_query::<Post>();
        b.query_field("isAi").resolve(|r: rumble::Resolve<Caller>| async move { Ok(r.is_ai()) });
        built(b)
    }

    async fn rpc(r: &rumble::Rumble, headers: &[(&str, &str)], body: serde_json::Value) -> (u16, serde_json::Value) {
        let headers: Vec<_> = [("content-type", "application/json")].iter().chain(headers).copied().collect();
        let (status, _, bytes) = http(r, "POST", "/mcp", &headers, body.to_string()).await;
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    let r = engine(&url, false).await;

    // the initialize handshake of older clients
    let (status, init) = rpc(&r, &[], serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }
    })).await;

    assert_eq!((status, init["result"]["protocolVersion"].as_str()), (200, Some("2025-06-18")), "{init}");

    let (status, _) =
        rpc(&r, &[], serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;

    assert_eq!(status, 202);

    let (_, list) = rpc(&r, &[], serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await;
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();

    assert!(names.contains(&"posts") && names.contains(&"user"), "{names:?}");

    let posts = list["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "posts").unwrap();
    assert_eq!(posts["annotations"]["readOnlyHint"], true);
    assert!(posts["inputSchema"]["$defs"]["PostWhereInputArgument"].is_object(), "{posts}");

    // resolvers know who calls: over MCP, or by the `is_ai` option
    let is_ai = serde_json::json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "isAi", "arguments": {} }
    });
    assert_eq!(rpc(&r, &[], is_ai).await.1["result"]["structuredContent"]["result"], true);

    for agent in [true, false] {
        let caller = Arc::new(Caller { id: "u1".into(), agent });
        let res = r.execute(r.session(caller), "{ isAi }").await;
        assert_eq!(serde_json::to_value(res).unwrap()["data"]["isAi"], agent);
    }

    // a call runs through the caller's abilities; the name is hidden from AI
    let (_, call) = rpc(
        &r,
        &[],
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "users", "arguments": { "orderBy": { "id": "asc" } } }
        }),
    )
    .await;

    let users = &call["result"]["structuredContent"]["result"];
    assert_eq!(users[0]["id"], "u1", "{call}");
    assert!(users[0].get("name").is_none(), "{call}");
    assert_eq!(users[0]["posts"].as_array().unwrap().len(), 2, "only u1's own posts: {call}");
    assert_eq!(users[1]["posts"], serde_json::json!([]));

    // the stateless protocol: headers must match the body
    let modern = |id: i64| {
        serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "post", "arguments": { "id": "p1" }, "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }
        })
    };

    let headers = [("mcp-protocol-version", "2026-07-28"), ("mcp-method", "tools/call"), ("mcp-name", "post")];
    let (status, ok) = rpc(&r, &headers, modern(4)).await;
    assert_eq!(status, 200, "{ok}");
    assert_eq!(ok["result"]["structuredContent"]["result"]["title"], "A1");
    assert_eq!(ok["result"]["resultType"], "complete");
    assert_eq!(ok["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "rumble");

    let (status, bad) = rpc(
        &r,
        &[("mcp-protocol-version", "2026-07-28"), ("mcp-method", "tools/call"), ("mcp-name", "posts")],
        modern(5),
    )
    .await;

    assert_eq!((status, bad["error"]["code"].as_i64()), (400, Some(-32020)));

    let (status, _) = rpc(&r, &[("origin", "https://evil.example"), ("host", "api.example")], modern(6)).await;
    assert_eq!(status, 403);

    // GraphQL: people see the name, agents (by context) do not
    let human = r
        .execute(r.session(Arc::new(Caller { id: "u1".into(), agent: false })), r#"{ user(id: "u1") { name } }"#)
        .await;

    assert_eq!(human.data.into_json().unwrap()["user"]["name"], "Ada");

    let agent =
        r.execute(r.session(Arc::new(Caller { id: "u1".into(), agent: true })), r#"{ user(id: "u1") { name } }"#).await;

    assert!(!agent.errors.is_empty(), "{:?}", agent.data);

    // a model hidden from AI has no tools and no fields for agents
    let hidden = engine(&url, true).await;
    let (_, list) = rpc(&hidden, &[], serde_json::json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" })).await;
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();

    assert!(!names.iter().any(|n| n.starts_with("post")), "{names:?}");

    let (_, call) = rpc(
        &hidden,
        &[],
        serde_json::json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "user", "arguments": { "id": "u1" } }
        }),
    )
    .await;

    assert!(call["result"]["structuredContent"]["result"].get("posts").is_none(), "{call}");
}

/// Letting an agent act for a person: OAuth sign-in, mutations offered one
/// by one, hidden columns that can't be
/// probed, and every call logged.
#[cfg(feature = "tower")]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_oauth_and_audit() {
    use rumble::{McpConfig, McpOAuth};
    use std::sync::Mutex;

    #[derive(rumble::Args)]
    struct Notify {
        id: String,
    }

    let url = database("mcp_safety");
    let log: Arc<Mutex<Vec<(String, bool)>>> = Default::default();
    let sent: Arc<Mutex<Vec<String>>> = Default::default();
    let oauth = McpOAuth {
        resource: "https://app.example.org/mcp".into(),
        authorization_servers: vec!["https://auth.example.org".into()],
        ..Default::default()
    };

    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .mcp(McpConfig { oauth: Some(oauth), ..Default::default() })
        .on_mcp_call({
            let log = log.clone();
            move |call, _ctx| log.lock().unwrap().push((call.tool, call.error.is_some()))
        })
        .connect()
        .await
        .unwrap();

    b.abilities::<User>().allow("read");
    b.abilities::<User>().hide_columns_from_ai(|u| u.name());
    b.implement_object::<User>();
    b.implement_query::<User>();

    let sent2 = sent.clone();
    b.mutation_field("notify").mcp().resolve(move |r: rumble::Resolve<(), Notify>| {
        let sent = sent2.clone();

        async move {
            if r.args.id == "fail" {
                return Err(rumble::Error::new("the mail server is down"));
            }

            sent.lock().unwrap().push(r.args.id.clone());
            Ok(true)
        }
    });

    b.mutation_field("wipe").resolve(|_: rumble::Resolve<(), ()>| async move { Ok(true) });

    let r = built(b);

    let request = |method: &'static str, url: &'static str, token: Option<&str>, body: serde_json::Value| {
        (method, url, token.map(|t| format!("Bearer {t}")), body.to_string())
    };

    let send = |(method, url, token, body): (&'static str, &'static str, Option<String>, String)| {
        let r = r.clone();

        async move {
            let mut headers = vec![("content-type", "application/json")];
            if let Some(token) = &token {
                headers.push(("authorization", token));
            }

            let (status, headers, bytes) = http(&r, method, url, &headers, body).await;
            let challenge = headers.get("www-authenticate").map(|v| v.to_str().unwrap().to_string());
            (status, challenge, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default())
        }
    };

    let tool = |name: &str, args: serde_json::Value| {
        request(
            "POST",
            "/mcp",
            Some("t"),
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args }
            }),
        )
    };

    // OAuth: the metadata, and a challenge for requests without a token
    let (status, _, meta) =
        send(request("GET", "/.well-known/oauth-protected-resource/mcp", None, serde_json::json!(null))).await;

    assert_eq!(status, 200);
    assert_eq!(meta["authorization_servers"], serde_json::json!(["https://auth.example.org"]));

    let (status, challenge, _) =
        send(request("POST", "/mcp", None, serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })))
            .await;

    assert_eq!(status, 401);

    assert_eq!(
        challenge.as_deref(),
        Some(r#"Bearer resource_metadata="https://app.example.org/.well-known/oauth-protected-resource/mcp""#)
    );

    // only the opted-in mutation is a tool
    let (_, _, list) = send(request(
        "POST",
        "/mcp",
        Some("t"),
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    ))
    .await;

    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();

    assert!(names.contains(&"notify") && !names.contains(&"wipe"), "{names:?}");

    let (_, _, done) = send(tool("notify", serde_json::json!({ "id": "u1" }))).await;
    assert_eq!(done["result"]["structuredContent"]["result"], true, "{done}");

    let (_, _, failed) = send(tool("notify", serde_json::json!({ "id": "fail" }))).await;
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    assert_eq!(failed["result"]["content"][0]["text"], "the mail server is down");
    assert_eq!(*sent.lock().unwrap(), vec!["u1".to_string()]);

    // a column hidden from AI can't be filtered by
    let (_, _, probe) = send(tool("users", serde_json::json!({ "where": { "name": { "eq": "Ada" } } }))).await;
    assert_eq!(probe["result"]["isError"], true, "{probe}");

    assert_eq!(
        *log.lock().unwrap(),
        [("notify", false), ("notify", true), ("users", true)].map(|(tool, failed)| (tool.to_string(), failed))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_end_and_are_counted() {
    use futures_util::StreamExt;

    let url = database("lifetime");
    let b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .max_subscription_lifetime(std::time::Duration::from_millis(200))
        .connect()
        .await
        .unwrap();

    b.abilities::<User>().allow("read");
    b.implement_object::<User>();
    b.implement_query::<User>();

    let rumble = built(b);
    let query = r#"subscription { user(id: "u1") { name } }"#;
    let mut stopped = rumble.execute_stream(rumble.session(Arc::new(())), query);
    let mut expiring = rumble.execute_stream(rumble.session(Arc::new(())), query);
    assert!(stopped.next().await.unwrap().errors.is_empty());
    assert!(expiring.next().await.unwrap().errors.is_empty());
    assert_eq!(rumble.active_subscriptions(), 2);
    drop(stopped);
    assert_eq!(rumble.active_subscriptions(), 1);

    // queries through the same call are not subscriptions
    let _ = rumble.execute_stream(rumble.session(Arc::new(())), "{ users { id } }").next().await;
    assert_eq!(rumble.active_subscriptions(), 1);

    let last = expiring.next().await.unwrap();
    assert_eq!(serde_json::to_value(&last.errors).unwrap()[0]["extensions"]["code"], rumble::SUBSCRIPTION_EXPIRED);
    assert!(expiring.next().await.is_none());
    assert_eq!(rumble.active_subscriptions(), 0);
}

/// A post by its key alone: rumble reads it again through the caller's abilities.
fn post(id: &str) -> Post {
    Post { id: id.into(), title: String::new(), published: false, owner_id: String::new(), owner: Default::default() }
}

/// Sends a request through the tower service: status, headers and body.
#[cfg(feature = "tower")]
async fn http(
    r: &Rumble,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: String,
) -> (u16, http::HeaderMap, Vec<u8>) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut req = http::Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }

    let req = req.body(http_body_util::Full::new(bytes::Bytes::from(body))).unwrap();
    let res = rumble::tower::service(r.clone()).oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    (parts.status.as_u16(), parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
}

/// The instance with its schema built (configuration errors fail the test).
fn built(r: rumble::Rumble) -> rumble::Rumble {
    r.build().unwrap();
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_sent_as_a_number_arrives_as_text() {
    #[derive(rumble::Args)]
    struct Find {
        id: rumble::Id,
        more: Option<Vec<rumble::Id>>,
    }

    let b = connect("number_ids").await;
    b.query_field("ids").resolve(|r: rumble::Resolve<Me, Find>| async move {
        Ok([vec![r.args.id], r.args.more.unwrap_or_default()].concat())
    });

    let rumble = built(b);
    let res =
        rumble.execute(rumble.session(Arc::new(Me { id: "u1".into() })), "{ ids(id: 1, more: [2, \"c\"]) }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(res.data.into_json().unwrap(), serde_json::json!({ "ids": ["1", "2", "c"] }));
}

/// Nobody could tell that such a rule never applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_context_is_ai_can_not_judge_counts_as_an_ai() {
    struct Other;
    let url = database("is_ai_type");
    let r = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .is_ai(|_: &Other| false)
        .connect()
        .await
        .unwrap();

    r.query_field("isAi").resolve(|r: rumble::Resolve<Me>| async move { Ok(r.is_ai()) });
    let res = r.execute(r.session(Arc::new(Me { id: "u1".into() })), "{ isAi }").await;
    assert_eq!(res.data.into_json().unwrap(), serde_json::json!({ "isAi": true }));
}
