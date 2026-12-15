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
    let url = std::env::var("DATABASE_URL").ok()?;
    let db = format!("rumble_rs_test_typed_{name}");
    let _ = std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("drop database if exists {db}")).output();
    std::process::Command::new("psql").arg(&url).arg("-c").arg(format!("create database {db}")).output().unwrap();
    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let sql = "create table users (id text primary key, name text not null);
        create table posts (id text primary key, title text not null, published bool not null, owner_id text not null references users(id));
        insert into users values ('u1','Ada'),('u2','Bob');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',false,'u2');";
    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Some(Builder::connect(toasty::models!(User, Post), PostgreSQL::new(&url).unwrap()).await.unwrap())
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
    b.implement_object::<User>();
    b.implement_object::<Post>();
    b.implement_query::<User>();
    b.implement_query::<Post>();
    b.implement_count::<Post>();
    let rumble = b.build().unwrap();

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

    // a context of the wrong type is an internal error, not a panic
    let wrong = rumble.execute(rumble.session(Arc::new(42u32)), "{ posts { id } }").await;
    assert!(wrong.errors[0].message.contains("context is not"), "{:?}", wrong.errors);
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
    let rumble = b.build().unwrap();
    let config = rumble::HttpConfig { rest: Some(Default::default()), ..Default::default() };
    let app = axum::Router::new().nest(
        "/graphql",
        rumble::axum::router(rumble.clone(), config, |req: rumble::axum::RequestHead| async move {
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
    let request = axum::http::Request::get("/graphql/api/post/p1").header("x-user", "u1").body(axum::body::Body::empty()).unwrap();
    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), 200, "{:?}", axum::body::to_bytes(res.into_body(), 1 << 20).await);

    // WebSocket over a real socket
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let mut req = format!("ws://{addr}/graphql").into_client_request().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", "graphql-transport-ws".parse().unwrap());
    let (mut socket, response) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "graphql-transport-ws");
    socket.send(Message::text(r#"{"type":"connection_init","payload":{"user":"u1"}}"#)).await.unwrap();
    let ack = socket.next().await.unwrap().unwrap();
    assert_eq!(ack.to_text().unwrap(), r#"{"type":"connection_ack"}"#);
    socket.send(Message::text(r#"{"type":"subscribe","id":"1","payload":{"query":"subscription { posts(orderBy: {id: asc}) { id title } }"}}"#)).await.unwrap();
    let first: serde_json::Value = serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(first["payload"]["data"]["posts"], serde_json::json!([{ "id": "p1", "title": "A1" }, { "id": "p2", "title": "A2" }]));
    rumble.raw("update posts set title = 'A2!' where id = 'p2'").await.unwrap();
    rumble.changed("post");
    let next: serde_json::Value = serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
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
        Ok(Greeting { text, word_count, meta: Meta { author: r.ctx.id.as_str().into(), tags: vec!["warm".into()] } })
    });
    b.field::<User>("shout").resolve(|r: rumble::Resolve<Me, ()>| async move {
        Ok(Some(r.parent::<Row>()?.name.to_uppercase()))
    });
    // hand-written signatures still work
    b.query_field("echo").arg("value", "Int!").returns("Int!").resolve(|r: rumble::Resolve<Me, rumble::Raw>| async move {
        Ok(rumble::Raw(r.args.0["value"].clone()))
    });
    // every post, but rumble only shows the ones the caller may read
    b.query_field("allPosts").returns_many::<Post>().resolve(|_r: rumble::Resolve<Me, ()>| async move {
        Ok(rumble::Raw(serde_json::json!([{ "id": "p1" }, { "id": "p2" }, { "id": "p3" }])))
    });
    let rumble = b.build().unwrap();
    let res = rumble
        .execute(
            rumble.session(Arc::new(Me { id: "u2".into() })),
            r#"{ greet(name: "Ada", style: { loud: true, suffixText: "!" }) { text wordCount meta { by tags } }
                 user(id: "u1") { shout } echo(value: 7) allPosts { id title } }"#,
        )
        .await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    let json = serde_json::to_value(&res.data).unwrap();
    assert_eq!(
        json["greet"],
        serde_json::json!({ "text": "HI ADA, I AM U2!", "wordCount": 5, "meta": { "by": "u2", "tags": ["warm"] } })
    );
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
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }
    assert_eq!(json["user"]["shout"], "ADA");
    assert_eq!(json["allPosts"], serde_json::json!([{ "id": "p3", "title": "B1" }]));
}
