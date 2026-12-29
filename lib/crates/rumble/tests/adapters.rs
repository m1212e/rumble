//! The tower service and the axum router against Postgres: DATABASE_URL or the
//! local dev database.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rumble::{Error, McpConfig};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

const INIT: &str = r#"{"type":"connection_init"}"#;

fn tool_call(id: i64, name: &str, arguments: Json) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
}

/// The test database: DATABASE_URL, or the local one from dev.docker-compose.yml.
fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

fn psql(url: &str, sql: &str) -> std::process::Output {
    std::process::Command::new("psql").arg(url).arg("-v").arg("ON_ERROR_STOP=1").arg("-c").arg(sql).output().unwrap()
}

/// A fresh, seeded database of its own for one test; its URL.
fn fresh(name: &str) -> String {
    let url = database_url();
    let db = format!("rumble_rs_test_ad_{name}");
    let _ = psql(&url, &format!("drop database if exists {db} with (force)"));
    let out = psql(&url, &format!("create database {db}"));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let sql = "create table users (id text primary key, first_name text, email text not null);
        create table posts (id text primary key, title text, published bool not null, owner_id text references users(id));
        insert into users values ('u1','Ada','ada@x'),('u2','Bob','bob@x');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',true,'u2');";

    let out = psql(&url, sql);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    url
}

#[derive(Debug, toasty::Model)]
#[table = "users"]
struct User {
    #[key]
    id: String,
    first_name: Option<String>,
    email: String,
    #[has_many(pair = author)]
    posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "posts"]
struct Post {
    #[key]
    id: String,
    title: Option<String>,
    published: bool,
    #[index]
    owner_id: Option<String>,
    #[belongs_to(key = owner_id, references = id)]
    author: toasty::Deferred<Option<User>>,
}

/// An instance on a fresh database where everyone reads everything.
async fn instance<C, F, Fut>(name: &str, max_body_bytes: usize, mcp: Option<McpConfig>, context: F) -> rumble::Rumble
where
    C: Send + Sync + 'static,
    F: Fn(rumble::RequestHead) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C, Error>> + Send + 'static,
{
    let r = rumble::rumble()
        .models(toasty::models!(User, Post))
        .driver(PostgreSQL::new(fresh(name)).unwrap())
        .limits(rumble::Limits { max_body_bytes: Some(max_body_bytes), ..Default::default() })
        .maybe_mcp(mcp)
        .context(context)
        .connect()
        .await
        .unwrap();

    r.abilities::<User>().allow("read");
    r.abilities::<Post>().allow("read");
    r.implement_object::<User>();
    r.implement_object::<Post>();
    r.implement_query::<User>();
    r.implement_query::<Post>();
    r.implement_count::<Post>();
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn tower_service_adapts_http_types() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use tower::ServiceExt;

    #[derive(Clone)]
    struct User(&'static str);

    // path, over MCP, the signed-in user
    type Seen = Vec<(String, bool, Option<&'static str>)>;
    let seen: Arc<Mutex<Seen>> = Default::default();
    let seen2 = seen.clone();
    let r = instance("tower", 256, Some(McpConfig::default()), move |head: rumble::RequestHead| {
        let seen = seen2.clone();

        async move {
            let user = head.extensions.get::<User>().map(|u| u.0);
            seen.lock().unwrap().push((head.uri.path().to_string(), head.mcp, user));
            if head.headers.get("x-refuse").is_some() { Err(Error::unauthenticated("refused")) } else { Ok(()) }
        }
    })
    .await;

    let service = rumble::tower::service(r.clone());
    let call = |req: http::Request<Full<Bytes>>| {
        let service = service.clone();

        async move {
            let res = service.oneshot(req).await.unwrap();
            let status = res.status().as_u16();
            let headers = res.headers().clone();
            (status, headers, res.into_body())
        }
    };

    let json_post = |uri: &str, body: String| {
        let mut req = http::Request::post(uri)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body)))
            .unwrap();

        req.extensions_mut().insert(User("u1"));
        req
    };

    let (status, headers, body) = call(json_post("/graphql", r#"{"query":"{ postsCount }"}"#.into())).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json; charset=utf-8");
    assert_eq!(headers["x-content-type-options"], "nosniff");

    let bytes = body.collect().await.unwrap().to_bytes();
    assert_eq!(serde_json::from_slice::<Json>(&bytes).unwrap()["data"]["postsCount"], 3);

    let (status, headers, _) = call(json_post("/mcp", tool_call(1, "postsCount", json!({})).to_string())).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");

    assert_eq!(
        *seen.lock().unwrap(),
        vec![("/graphql".to_string(), false, Some("u1")), ("/mcp".to_string(), true, Some("u1"))],
        "the context sees the request's path, extensions and whether an agent calls"
    );

    // the body limit while reading, without a declared length
    let (status, _, body) =
        call(json_post("/graphql", format!(r#"{{"query":"{{ postsCount }}","x":"{}"}}"#, "x".repeat(300)))).await;

    assert_eq!(status, 413);
    assert_eq!(body.collect().await.unwrap().to_bytes(), "request body too large");

    // a client that goes away while it sends
    let broken = futures_util::stream::iter([Err::<http_body::Frame<Bytes>, _>(std::io::Error::other("cut off"))]);
    let request = http::Request::post("/graphql").body(http_body_util::StreamBody::new(broken)).unwrap();
    assert_eq!(service.clone().oneshot(request).await.unwrap().status(), 400);

    let mut refused = json_post("/graphql", r#"{"query":"{ postsCount }"}"#.into());
    refused.headers_mut().insert("x-refuse", "1".parse().unwrap());
    assert_eq!(call(refused).await.0, 401);

    // event streams stay streams
    let mut sse = json_post("/graphql", r#"{"query":"subscription { posts { id } }"}"#.into());
    sse.headers_mut().insert("accept", "text/event-stream".parse().unwrap());

    let (status, headers, mut body) = call(sse).await;
    assert_eq!(
        (status, &headers["content-type"]),
        (200, &"text/event-stream; charset=utf-8".parse::<http::HeaderValue>().unwrap())
    );

    let mut data = Vec::new();
    while data.len() <= b":\n\n".len() {
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame()).await.unwrap().unwrap().unwrap();
        data.extend(frame.into_data().unwrap());
    }

    assert!(data.starts_with(b":\n\nevent: next\ndata: {\"data\":{\"posts\":"), "{data:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn axum_router_serves_http_and_websockets() {
    use futures_util::SinkExt;
    use http_body_util::BodyExt;
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
    use tower::ServiceExt;

    let r = instance("axum", 512, None, |head: rumble::axum::RequestHead| async move {
        match head.connection_params {
            Some(p) if p["token"] == "no" => Err(Error::forbidden("no")),
            _ => Ok(()),
        }
    })
    .await;

    let app = axum::Router::new().nest("/graphql", rumble::axum::router(r.clone()));

    // plain HTTP; a protocol header without an upgrade is plain HTTP too
    let req = axum::http::Request::post("/graphql")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"query":"{ postsCount }"}"#))
        .unwrap();

    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200);

    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(serde_json::from_slice::<Json>(&bytes).unwrap()["data"]["postsCount"], 3);

    let req = axum::http::Request::get("/graphql")
        .header("sec-websocket-protocol", "graphql-transport-ws")
        .body(axum::body::Body::empty())
        .unwrap();

    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 400, "no upgrade: GraphQL's GET without a query");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let ws_request = |protocol: Option<&str>, origin: Option<&str>| {
        let mut req = format!("ws://{addr}/graphql").into_client_request().unwrap();
        if let Some(p) = protocol {
            req.headers_mut().insert("sec-websocket-protocol", p.parse().unwrap());
        }

        if let Some(o) = origin {
            req.headers_mut().insert("origin", o.parse().unwrap());
        }

        req
    };

    async fn recv<S>(ws: &mut S) -> Message
    where
        S: futures_util::Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
    {
        tokio::time::timeout(Duration::from_secs(2), ws.next()).await.expect("a message within 2s").unwrap().unwrap()
    }

    let json_of = |m: Message| -> Json { serde_json::from_str(m.to_text().unwrap()).unwrap() };

    // a session, from this server's own page
    let own = format!("http://{addr}");
    let (mut ws, res) =
        tokio_tungstenite::connect_async(ws_request(Some("graphql-ws, graphql-transport-ws"), Some(&own)))
            .await
            .unwrap();

    assert_eq!(res.headers()["sec-websocket-protocol"], "graphql-transport-ws");
    ws.send(Message::Text(INIT.into())).await.unwrap();
    assert_eq!(json_of(recv(&mut ws).await), json!({ "type": "connection_ack" }));
    ws.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();

    ws.send(Message::Text(
        r#"{"type":"subscribe","id":"1","payload":{"query":"subscription { post(id: \"p1\") { title } }"}}"#.into(),
    ))
    .await
    .unwrap();

    assert_eq!(
        json_of(recv(&mut ws).await),
        json!({ "type": "next", "id": "1", "payload": { "data": { "post": { "title": "A1" } } } })
    );

    r.raw("update posts set title = 'Axum' where id = 'p1'").await.unwrap();
    r.changed("posts");
    assert_eq!(json_of(recv(&mut ws).await)["payload"]["data"]["post"]["title"], "Axum");
    assert_eq!(r.active_subscriptions(), 1);
    ws.close(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.active_subscriptions(), 0, "closing the socket ends its subscriptions");

    // a refused init arrives as a close frame
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(Some(PROTOCOL_NAME), None)).await.unwrap();
    ws.send(Message::Text(r#"{"type":"connection_init","payload":{"token":"no"}}"#.into())).await.unwrap();

    match recv(&mut ws).await {
        Message::Close(Some(frame)) => assert_eq!((u16::from(frame.code), frame.reason.as_str()), (4403, "Forbidden")),
        other => panic!("{other:?}"),
    }

    // too big for the limit: the socket ends
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(Some(PROTOCOL_NAME), None)).await.unwrap();
    ws.send(Message::Text(INIT.into())).await.unwrap();
    recv(&mut ws).await;
    ws.send(Message::Text(format!(r#"{{"type":"ping","payload":"{}"}}"#, "x".repeat(600)).into())).await.unwrap();

    let after = tokio::time::timeout(Duration::from_secs(2), ws.next()).await.expect("the server ends the socket");
    assert!(!matches!(after, Some(Ok(Message::Text(_)))), "{after:?}");

    // other sites may not open one: browsers send cookies along
    match tokio_tungstenite::connect_async(ws_request(Some(PROTOCOL_NAME), Some("https://evil.example"))).await {
        Err(tungstenite::Error::Http(res)) => assert_eq!(res.status(), 403),
        other => panic!("{:?}", other.map(|(_, r)| r.status())),
    }

    // clients of another protocol are not upgraded
    match tokio_tungstenite::connect_async(ws_request(Some("graphql-ws"), None)).await {
        Err(tungstenite::Error::Http(res)) => assert_eq!(res.status(), 400),
        other => panic!("{:?}", other.map(|(_, r)| r.status())),
    }
}

const PROTOCOL_NAME: &str = "graphql-transport-ws";
