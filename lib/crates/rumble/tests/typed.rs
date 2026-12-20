//! The typed Rust API against Postgres. Needs DATABASE_URL; skipped without it.

use std::sync::Arc;

use rumble::{Builder, Grant};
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

async fn connect(name: &str) -> Option<Builder> {
    let url = database(name)?;
    Some(
        rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(&url).unwrap())
            .api_docs(true)
            .build()
            .await
            .unwrap(),
    )
}

/// A fresh, seeded database; its URL.
fn database(name: &str) -> Option<String> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let db = format!("rumble_rs_test_typed_{name}");
    let _ =
        std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("drop database if exists {db}")).output();
    std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("create database {db}")).output().unwrap();
    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let sql = "create table users (id text primary key, name text not null);
        create table posts (id text primary key, title text not null, published bool not null, owner_id text not null references users(id));
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');";
    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Some(url)
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_models_abilities_and_context() {
    let Some(mut b) = connect("abilities").await else { return };
    b.allow::<User>(Action::Read).when(Grant::all().columns(["id", "name"]));
    // published posts, and your own
    b.allow::<Post>("read").when(Post::fields().published().eq(true));
    b.allow::<Post>("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.allow::<User>("update").when(|me: Arc<Me>| async move { Ok(User::fields().id().eq(&me.id)) });
    b.allow::<User>("delete").when(|_: &Me| None::<toasty::stmt::Expr<bool>>);
    b.implement_object::<User>().no_search();
    b.implement_object::<Post>().search(["title"]);
    b.implement_query::<User>();
    b.implement_query::<Post>();
    b.implement_count::<Post>();
    b.implement_count::<User>().name("people").is_allowed(|me: &Me| me.id == "u1");
    let rumble = b.finish().unwrap();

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
    let Some(mut b) = connect("tx").await else { return };
    b.allow::<Post>(["read", "update"]).when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();
    b.mutation_field("retitle").resolve(|r: rumble::Resolve<Me, Retitle>| async move {
        let tx = r.begin().await?;
        // through the caller's abilities
        let set = serde_json::json!({ "title": "engine" }).as_object().unwrap().clone();
        let post = <Post as toasty::schema::Model>::id();
        tx.session().update(post, Post::fields().id().eq("p1").into(), &set, "update").await?;
        // your own Toasty queries, filtered by the same ability
        let mut db = tx.db();
        Post::filter(Post::fields().id().eq("p2")).update().title("toasty").exec(&mut db).await?;
        let mine: Vec<Post> = Post::filter(r.ability::<Post>(Action::Read).await?).exec(&mut db).await?;
        if r.args.fail {
            return Err(rumble::Error::bad_request("undo")); // dropping rolls back
        }
        tx.commit().await?;
        Ok(mine.iter().filter(|p| p.title != "B1").count() as i32)
    });
    let rumble = b.finish().unwrap();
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
    let Some(mut b) = connect("tower").await else { return };
    b.allow::<Post>("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();
    let service = rumble::tower::service(b.finish().unwrap(), |req: rumble::tower::RequestHead| async move {
        // what middleware put on the request, else a header
        let from_middleware = req.extensions.get::<Me>().map(|me| me.id.clone());
        let id =
            from_middleware.or_else(|| req.headers.get("x-user").and_then(|v| v.to_str().ok()).map(str::to_string));
        Ok(Me { id: id.ok_or_else(|| rumble::Error::unauthenticated("who are you?"))? })
    });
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
    let Some(mut b) = connect("axum").await else { return };
    b.allow::<Post>("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<Post>();
    b.implement_query::<Post>();
    b.http.rest = Some(Default::default());
    let rumble = b.finish().unwrap();
    let app = axum::Router::new().nest(
        "/graphql",
        rumble::axum::router(rumble.clone(), |req: rumble::axum::RequestHead| async move {
            let id = match &req.connection_params {
                Some(p) => p["user"].as_str().map(str::to_string),
                None => req.headers.get("x-user").and_then(|v| v.to_str().ok()).map(str::to_string),
            };
            Ok(Me { id: id.ok_or_else(|| rumble::Error::forbidden("who are you?"))? })
        }),
    );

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
        loud: bool,
        suffix_text: Option<String>,
    }
    /// A greeting.
    #[derive(rumble::Output)]
    struct Greeting {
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
    #[derive(serde::Deserialize)]
    struct Row {
        name: String,
    }

    let Some(mut b) = connect("fields").await else { return };
    b.allow::<User>("read");
    b.allow::<Post>("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.query_field("greet").resolve(|r: rumble::Resolve<Me, Greet>| async move {
        let style = r.args.style.unwrap_or(Style { loud: false, suffix_text: None });
        let mut text = format!("hi {}, I am {}", r.args.name, r.ctx.id).repeat(r.args.times.unwrap_or(1) as usize);
        if style.loud {
            text = text.to_uppercase();
        }
        text.push_str(&style.suffix_text.unwrap_or_default());
        let word_count = text.split_whitespace().count() as i32;
        Ok(Greeting {
            text,
            word_count,
            meta: Meta { author: r.ctx.id.as_str().into(), tags: vec!["warm".into()], mood: Mood::RatherTired },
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
    b.field::<User>("shout")
        .resolve(|r: rumble::Resolve<Me, ()>| async move { Ok(Some(r.parent::<Row>()?.name.to_uppercase())) });
    // hand-written signatures still work
    b.query_field("echo")
        .arg("value", "Int!")
        .returns("Int!")
        .resolve(|r: rumble::Resolve<Me, rumble::Raw>| async move { Ok(rumble::Raw(r.args.0["value"].clone())) });
    // every post, but rumble only shows the ones the caller may read
    b.query_field("allPosts").returns_many::<Post>().resolve(|_r: rumble::Resolve<Me, ()>| async move {
        Ok(rumble::Raw(serde_json::json!([{ "id": "p1" }, { "id": "p2" }, { "id": "p3" }])))
    });
    #[derive(rumble::Args)]
    struct Countdown {
        from: i32,
    }
    b.subscription_field("countdown")
        .stream(|r: rumble::Resolve<Me, Countdown>| futures_util::stream::iter((1..=r.args.from).rev().map(Ok)));
    // events naming posts: each is read through the caller's abilities
    b.subscription_field("postEvents").returns_many::<Post>().stream(|_r: rumble::Resolve<Me, ()>| {
        futures_util::stream::iter([Ok(rumble::Raw(serde_json::json!(["p1", "p3"])))])
    });
    let rumble = b.finish().unwrap();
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
        "input Style",
        "suffixText: String",
        "feel(moods: [Mood!]!): [Mood!]!",
        "\"\"\"\nHow the greeter feels.\n\"\"\"\nenum Mood {\n\tHAPPY\n\tRATHER_TIRED\n\tMEH\n}",
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }
    assert_eq!(json["user"]["shout"], "ADA");
    assert_eq!(json["allPosts"], serde_json::json!([{ "id": "p3", "title": "B1" }]));
}

/// Two instances sharing changes: a query subscription on one sees a write on the other.
#[cfg(any(feature = "postgres", feature = "redis"))]
async fn shares_changes(url: &str, a: impl rumble::PubSubBackend, b: impl rumble::PubSubBackend) {
    use futures_util::StreamExt;
    async fn instance(url: &str, pubsub: impl rumble::PubSubBackend) -> rumble::Rumble {
        let mut b = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(url).unwrap())
            .pubsub(pubsub)
            .build()
            .await
            .unwrap();
        b.allow::<User>("read");
        b.allow::<Post>("read");
        b.implement_object::<User>();
        b.implement_object::<Post>();
        b.implement_query::<Post>();
        b.finish().unwrap()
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
    let Some(url) = database("pg_pubsub") else { return };
    let (a, b) = (PostgresPubSub::connect(&url).await.unwrap(), PostgresPubSub::connect(&url).await.unwrap());
    shares_changes(&url, a, b).await;
}

#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread")]
async fn redis_pubsub() {
    use rumble::pubsub::RedisPubSub;
    let Ok(redis) = std::env::var("REDIS_URL") else { return };
    let Some(url) = database("redis_pubsub") else { return };
    let (a, b) = (RedisPubSub::connect(&redis).await.unwrap(), RedisPubSub::connect(&redis).await.unwrap());
    shares_changes(&url, a, b).await;
}

/// Agents over MCP: tools from the schema, through abilities, with what is
/// hidden from AI left out.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_and_ai_privacy() {
    use rumble::{Body, HttpRequest, McpConfig};
    struct Caller {
        id: String,
        agent: bool,
    }
    let Some(url) = database("mcp") else { return };
    async fn engine(url: &str, hide_posts: bool) -> rumble::Rumble {
        let mut b = rumble::rumble()
            .models(toasty::models!(User, Post))
            .driver(PostgreSQL::new(url).unwrap())
            .mcp(McpConfig::default().mutations())
            .build()
            .await
            .unwrap();
        b.allow::<User>("read");
        b.allow::<Post>("read").when(|c: &Caller| Post::fields().owner_id().eq(&c.id));
        b.hide_columns_from_ai::<User>(["name"]);
        if hide_posts {
            b.hide_from_ai::<Post>();
        }
        b.is_ai(|c: &Caller| c.agent);
        b.implement_object::<User>();
        b.implement_object::<Post>();
        b.implement_query::<User>();
        b.implement_query::<Post>();
        b.finish().unwrap()
    }
    async fn rpc(r: &rumble::Rumble, headers: &[(&str, &str)], body: serde_json::Value) -> (u16, serde_json::Value) {
        let req = HttpRequest {
            method: "POST".into(),
            url: "/mcp".into(),
            headers: [("content-type", "application/json")]
                .iter()
                .chain(headers)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_string().into_bytes(),
        };
        let res =
            r.handle(req, |_| async { Ok(Arc::new(Caller { id: "u1".into(), agent: false }) as rumble::Ctx) }).await;
        let Body::Bytes(bytes) = res.body else { panic!("stream") };
        (res.status, serde_json::from_slice(&bytes).unwrap_or_default())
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
/// by one (confirmed ones preview first), hidden columns that can't be
/// probed, and every call logged.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_confirmation_oauth_and_audit() {
    use rumble::{Body, HttpRequest, McpConfig, McpOAuth};
    use std::sync::Mutex;
    #[derive(rumble::Args)]
    struct Notify {
        id: String,
    }
    let Some(url) = database("mcp_safety") else { return };
    let log: Arc<Mutex<Vec<(String, &'static str)>>> = Default::default();
    let sent: Arc<Mutex<Vec<String>>> = Default::default();
    let oauth = McpOAuth {
        resource: "https://app.example.org/mcp".into(),
        authorization_servers: vec!["https://auth.example.org".into()],
        ..Default::default()
    };
    let mut b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .mcp(McpConfig { oauth: Some(oauth), ..Default::default() })
        .on_mcp_call({
            let log = log.clone();
            move |call, _ctx| log.lock().unwrap().push((call.tool, call.outcome))
        })
        .build()
        .await
        .unwrap();
    b.allow::<User>("read");
    b.hide_columns_from_ai::<User>(["name"]);
    b.implement_object::<User>();
    b.implement_query::<User>();
    let sent2 = sent.clone();
    b.mutation_field("notify").mcp_tool_confirmed().resolve(move |r: rumble::Resolve<(), Notify>| {
        let sent = sent2.clone();
        async move {
            if r.args.id == "fail" {
                return Err(rumble::Error::new("the mail server is down"));
            }
            sent.lock().unwrap().push(r.args.id.clone());
            Ok(true)
        }
    });
    static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000_000);
    b.clock = Some(Arc::new(|| NOW.load(std::sync::atomic::Ordering::SeqCst) as f64));
    b.mutation_field("wipe").resolve(|_: rumble::Resolve<(), ()>| async move { Ok(true) });
    let r = b.finish().unwrap();

    let request = |method: &str, url: &str, token: Option<&str>, body: serde_json::Value| HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: [("content-type".to_string(), "application/json".to_string())]
            .into_iter()
            .chain(token.map(|t| ("authorization".to_string(), format!("Bearer {t}"))))
            .collect(),
        body: body.to_string().into_bytes(),
    };
    let send = |req: HttpRequest| {
        let r = r.clone();
        async move {
            let res = r.handle(req, |_| async { Ok(Arc::new(()) as rumble::Ctx) }).await;
            let challenge = res.headers.iter().find(|(k, _)| k == "www-authenticate").map(|(_, v)| v.clone());
            let Body::Bytes(bytes) = res.body else { panic!("stream") };
            (res.status, challenge, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default())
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

    // only the opted-in mutation is a tool; it previews until confirmed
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
    let (_, _, preview) = send(tool("notify", serde_json::json!({ "id": "u1" }))).await;
    assert_eq!(preview["result"]["structuredContent"]["preview"], true, "{preview}");
    assert!(sent.lock().unwrap().is_empty());
    // `confirm` must be the preview's token, for the same arguments, once
    let token = preview["result"]["structuredContent"]["confirm"].as_str().unwrap().to_string();
    let (_, _, guessed) = send(tool("notify", serde_json::json!({ "id": "u1", "confirm": true }))).await;
    assert_eq!(guessed["result"]["isError"], true, "{guessed}");
    let (_, _, other) = send(tool("notify", serde_json::json!({ "id": "u2", "confirm": token }))).await;
    assert_eq!(other["result"]["isError"], true, "{other}");
    assert!(sent.lock().unwrap().is_empty());
    let (_, _, done) = send(tool("notify", serde_json::json!({ "id": "u1", "confirm": token }))).await;
    assert_eq!(done["result"]["structuredContent"]["result"], true, "{done}");
    assert_eq!(*sent.lock().unwrap(), vec!["u1".to_string()]);
    let (_, _, again) = send(tool("notify", serde_json::json!({ "id": "u1", "confirm": token }))).await;
    assert_eq!(again["result"]["isError"], true, "{again}");
    // the same action again: a new preview, a new token
    let (_, _, preview2) = send(tool("notify", serde_json::json!({ "id": "u1" }))).await;
    let token2 = preview2["result"]["structuredContent"]["confirm"].as_str().unwrap().to_string();
    assert_ne!(token, token2);
    let (_, _, done2) = send(tool("notify", serde_json::json!({ "id": "u1", "confirm": token2 }))).await;
    assert_eq!(done2["result"]["structuredContent"]["result"], true, "{done2}");
    // a call that failed may be confirmed again
    let (_, _, preview3) = send(tool("notify", serde_json::json!({ "id": "fail" }))).await;
    let token3 = preview3["result"]["structuredContent"]["confirm"].as_str().unwrap().to_string();
    for _ in 0..2 {
        let (_, _, failed) = send(tool("notify", serde_json::json!({ "id": "fail", "confirm": token3 }))).await;
        let text = failed["result"]["content"][0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("mail server") || text.contains("Internal"), "{text}");
    }
    // tokens expire
    let (_, _, preview4) = send(tool("notify", serde_json::json!({ "id": "u4" }))).await;
    let token4 = preview4["result"]["structuredContent"]["confirm"].as_str().unwrap().to_string();
    NOW.fetch_add(11 * 60 * 1000, std::sync::atomic::Ordering::SeqCst);
    let (_, _, late) = send(tool("notify", serde_json::json!({ "id": "u4", "confirm": token4 }))).await;
    assert!(late["result"]["content"][0]["text"].as_str().unwrap().contains("10 minutes"), "{late}");
    assert_eq!(*sent.lock().unwrap(), vec!["u1".to_string(), "u1".to_string()]);

    // a column hidden from AI can't be filtered by
    let (_, _, probe) = send(tool("users", serde_json::json!({ "where": { "name": { "eq": "Ada" } } }))).await;
    assert_eq!(probe["result"]["isError"], true, "{probe}");

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("notify".to_string(), "preview"),
            ("notify".to_string(), "failed"),
            ("notify".to_string(), "failed"),
            ("notify".to_string(), "done"),
            ("notify".to_string(), "failed"),
            ("notify".to_string(), "preview"),
            ("notify".to_string(), "done"),
            ("notify".to_string(), "preview"),
            ("notify".to_string(), "failed"),
            ("notify".to_string(), "failed"),
            ("notify".to_string(), "preview"),
            ("notify".to_string(), "failed"),
            ("users".to_string(), "failed")
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_end_and_are_counted() {
    use futures_util::StreamExt;
    let Some(url) = database("lifetime") else { return };
    let mut b = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(&url).unwrap())
        .max_subscription_lifetime(std::time::Duration::from_millis(200))
        .build()
        .await
        .unwrap();
    b.allow::<User>("read");
    b.implement_object::<User>();
    b.implement_query::<User>();
    let rumble = b.finish().unwrap();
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
