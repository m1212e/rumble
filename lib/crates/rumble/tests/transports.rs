//! The transports against Postgres: GraphQL over HTTP (limits, methods,
//! CORS, compression, GraphiQL, SSE), REST and its OpenAPI document,
//! webhooks, MCP, the WebSocket protocol, and the tower and axum adapters.
//! DATABASE_URL or the local dev database.

use std::future::{Ready, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use rumble::{
    Body, Builder, Catalog, Cors, CountConfig, Ctx, Engine, Error, Grant, HttpRequest, HttpResponse, McpConfig,
    McpOAuth, ObjectConfig, QueryConfig, Raw, RestConfig, Rule, WsOutput, filter,
};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

const CATALOG: &str = r#"{"models":[
 {"name":"users","table":"users","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"firstName","column":"first_name","type":"string","nullable":true},
   {"name":"email","type":"string"},
   {"name":"posts","hasMany":{"target":"posts","pair":"author"}}]},
 {"name":"posts","table":"posts","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"title","type":"string","nullable":true},
   {"name":"published","type":"bool"},
   {"name":"ownerId","column":"owner_id","type":"string","nullable":true},
   {"name":"author","belongsTo":{"target":"users","key":"ownerId","references":"id"}}]}
]}"#;

// ---------------------------------------------------------------------------
// helpers

/// What a raw field's resolver gets: its arguments as JSON.
struct Call {
    args: Raw,
}

enum Place {
    Query,
    Mutation,
}

/// A field on the engine, added the way the wasm crate adds them.
struct Field<'b> {
    b: &'b mut Builder,
    place: Place,
    name: String,
    args: Vec<(String, String)>,
    output: Option<String>,
    description: Option<String>,
    mcp: Option<rumble::McpTool>,
}

fn field<'b>(b: &'b mut Builder, place: Place, name: &str) -> Field<'b> {
    Field { b, place, name: name.into(), args: vec![], output: None, description: None, mcp: None }
}

impl Field<'_> {
    fn arg(mut self, name: &str, ty: &str) -> Self {
        self.args.push((name.into(), ty.into()));
        self
    }
    fn returns(mut self, ty: &str) -> Self {
        self.output = Some(ty.into());
        self
    }
    fn description(mut self, text: &str) -> Self {
        self.description = Some(text.into());
        self
    }
    fn mcp(mut self, confirm: bool) -> Self {
        self.mcp = Some(rumble::McpTool { confirm });
        self
    }
    fn resolve<T: serde::Serialize, F>(self, f: impl Fn(Call) -> F + Send + Sync + 'static)
    where
        F: std::future::Future<Output = Result<T, Error>> + Send + 'static,
    {
        let Field { b, place, name, args, output, description, mcp } = self;
        let field = rumble::CustomField {
            name,
            output: rumble::Output::Type(output.expect("returns")),
            args,
            arg_descriptions: vec![],
            description,
            resolve: Arc::new(move |p: rumble::ResolveParams| {
                let fut = f(Call { args: Raw(p.args) });
                Box::pin(async move { Ok(serde_json::to_value(fut.await?).unwrap()) })
            }),
            mcp,
        };
        match place {
            Place::Query => b.schema.query_fields.push(field),
            Place::Mutation => b.schema.mutation_fields.push(field),
        }
    }
}

/// A subscription field on the engine, added the way the wasm crate adds them.
fn subscription<'b>(b: &'b mut Builder, name: &str) -> Field<'b> {
    field(b, Place::Query, name)
}

impl Field<'_> {
    fn stream<T: serde::Serialize, S>(self, f: impl Fn(Call) -> S + Send + Sync + 'static)
    where
        S: futures_util::Stream<Item = Result<T, Error>> + Send + 'static,
    {
        let Field { b, name, args, output, description, .. } = self;
        b.schema.subscription_fields.push(rumble::SubscriptionDef {
            name,
            output: rumble::Output::Type(output.expect("returns")),
            args,
            arg_descriptions: vec![],
            description,
            subscribe: Arc::new(move |p: rumble::ResolveParams| {
                f(Call { args: Raw(p.args) }).map(|r| r.map(|v| serde_json::to_value(v).unwrap())).boxed()
            }),
        });
    }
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
    let db = format!("rumble_rs_test_tr_{name}");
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

/// A builder on a database made by [`fresh`], with users and posts as
/// objects, their queries and a post count (no abilities yet).
async fn builder(url: &str) -> Builder {
    let driver = PostgreSQL::new(url).unwrap();
    let mut b = Builder::from_catalog(&Catalog::from_json(CATALOG).unwrap(), driver).await.unwrap();
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.objects.push(ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(QueryConfig::new(users));
    b.schema.queries.push(QueryConfig::new(posts));
    b.schema.counts.push(CountConfig { model: posts, name: None, is_allowed: None, list_action: None });
    b
}

/// Everyone reads every user and post.
fn read_all(b: &mut Builder) {
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);
}

/// A builder on a fresh database where everyone reads everything.
async fn open(name: &str) -> Builder {
    let mut b = builder(&fresh(name)).await;
    read_all(&mut b);
    b
}

type CtxFuture = Ready<Result<Ctx, Error>>;

/// A context function letting everyone in.
fn anyone(_: &HttpRequest) -> CtxFuture {
    ready(Ok(Arc::new(()) as Ctx))
}

/// A context function letting everyone in, counting the contexts built
/// (awaited: rumble may create the future before it knows it needs one).
fn counted(
    calls: &Arc<AtomicUsize>,
) -> impl Fn(&HttpRequest) -> rumble::BoxFuture<Result<Ctx, Error>> + Send + Sync + 'static {
    let calls = calls.clone();
    move |_| {
        let calls = calls.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(()) as Ctx)
        })
    }
}

/// A context function refusing everyone with `error`.
fn refusing(error: Error) -> impl Fn(&HttpRequest) -> CtxFuture + Send + Sync + 'static {
    move |_| ready(Err(error.clone()))
}

fn request(method: &str, url: &str, headers: &[(&str, &str)], body: impl Into<Vec<u8>>) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: body.into(),
    }
}

/// A JSON POST.
fn post(url: &str, body: &str) -> HttpRequest {
    request("POST", url, &[("content-type", "application/json")], body)
}

async fn send(r: &Engine, req: HttpRequest) -> HttpResponse {
    r.handle(req, anyone).await
}

/// Every value of a header, case-insensitively.
fn headers<'a>(res: &'a HttpResponse, name: &str) -> Vec<&'a str> {
    res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
}

fn header<'a>(res: &'a HttpResponse, name: &str) -> Option<&'a str> {
    headers(res, name).first().copied()
}

fn text(res: &HttpResponse) -> String {
    String::from_utf8_lossy(res.body.bytes().expect("a whole body")).into_owned()
}

fn body(res: &HttpResponse) -> Json {
    serde_json::from_slice(res.body.bytes().expect("a whole body")).unwrap_or(Json::Null)
}

/// The first error message of a GraphQL-shaped error body.
fn message(res: &HttpResponse) -> String {
    body(res)["errors"][0]["message"].as_str().unwrap_or_default().to_string()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
    out
}

/// Percent-encodes a query string value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The next chunk of an event stream, within two seconds.
async fn chunk(events: &mut BoxStream<'static, Vec<u8>>) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("an event within 2s")
        .map(|c| String::from_utf8(c).unwrap())
}

fn stream(res: HttpResponse) -> BoxStream<'static, Vec<u8>> {
    match res.body {
        Body::Stream(s) => s,
        Body::Bytes(b) => panic!("expected a stream, got {}", String::from_utf8_lossy(&b)),
    }
}

/// A sleep that turns the 15 s keep-alive of event streams into 40 ms.
fn quick_pings() -> rumble::webhook::Sleep {
    Arc::new(|d: Duration| {
        let d = if d == Duration::from_secs(15) { Duration::from_millis(40) } else { d };
        Box::pin(tokio::time::sleep(d))
    })
}

// ---------------------------------------------------------------------------
// GraphQL over HTTP

/// Bodies over the limit and POSTs that are not JSON never reach a route
/// (cross-site forms and `text/plain` can't run operations with cookies).
#[tokio::test(flavor = "multi_thread")]
async fn http_refuses_large_and_non_json_bodies() {
    let mut b = open("refuse").await;
    b.schema.limits.max_body_bytes = Some(64);
    b.http.rest = Some(RestConfig::default());
    b.http.mcp = Some(McpConfig::default());
    let r = b.finish().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let small = r#"{"query":"{ postsCount }"}"#;
    let large = format!(r#"{{"query":"{{ postsCount }}","variables":{{"pad":"{}"}}}}"#, "x".repeat(64));

    let res = r.handle(post("/graphql", &large), counted(&calls)).await;
    assert_eq!(res.status, 413);
    assert_eq!(message(&res), "the request body is larger than 64 bytes");
    assert_eq!(header(&res, "content-type"), Some("application/json; charset=utf-8"));
    assert_eq!(header(&res, "x-content-type-options"), Some("nosniff"));
    // a declared length over the limit is refused before the body arrives
    let declared =
        request("POST", "/graphql", &[("content-type", "application/json"), ("content-length", "65")], small);
    assert_eq!(r.handle(declared, counted(&calls)).await.status, 413);
    // an unreadable length is no reason to refuse
    let odd = request("POST", "/graphql", &[("content-type", "application/json"), ("content-length", "lots")], small);
    assert_eq!(r.handle(odd, counted(&calls)).await.status, 200);
    // the limit comes first: a large form is 413, not 415
    let form = request("POST", "/graphql", &[("content-type", "text/plain")], large.as_bytes());
    assert_eq!(r.handle(form, counted(&calls)).await.status, 413);
    assert_eq!(calls.swap(0, Ordering::SeqCst), 1, "only the request that ran built a context");

    for content_type in
        [Some("text/plain"), Some("text/plain; a=json"), Some("application/x-www-form-urlencoded"), None]
    {
        let headers: Vec<(&str, &str)> = content_type.map(|c| ("content-type", c)).into_iter().collect();
        for url in ["/graphql", "/api/posts", "/mcp"] {
            let res = r.handle(request("POST", url, &headers, small), counted(&calls)).await;
            assert_eq!(res.status, 415, "{url} {content_type:?}");
            assert_eq!(message(&res), "send the request as application/json");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // JSON by its essence, whatever the case and parameters
    for content_type in ["application/json", "Application/JSON; charset=utf-8", "application/graphql-response+json"] {
        let res = send(&r, request("POST", "/graphql", &[("content-type", content_type)], small)).await;
        assert_eq!((res.status, body(&res)["data"]["postsCount"].as_i64()), (200, Some(3)), "{content_type}");
    }
}

/// GET and QUERY are safe: they never run mutations. Other methods get 405
/// with the methods the endpoint takes.
#[tokio::test(flavor = "multi_thread")]
async fn http_methods_and_query_strings() {
    let mut b = open("methods").await;
    let ran = Arc::new(AtomicUsize::new(0));
    let ran2 = ran.clone();
    field(&mut b, Place::Mutation, "touch").returns("Boolean!").resolve(move |_: Call| {
        ran2.fetch_add(1, Ordering::SeqCst);
        async { Ok(true) }
    });
    let r = b.finish().unwrap();
    let get = |q: &str| request("GET", &format!("/graphql?{q}"), &[], "");

    let res = send(&r, get(&format!("query={}", enc("{ postsCount }")))).await;
    assert_eq!((res.status, body(&res)["data"]["postsCount"].as_i64()), (200, Some(3)), "{}", text(&res));
    let q = enc("query($id: ID!) { post(id: $id) { title } }");
    let res = send(&r, get(&format!("query={q}&variables={}", enc(r#"{"id":"p3"}"#)))).await;
    assert_eq!(body(&res)["data"]["post"]["title"], "B1", "{}", text(&res));
    // a full URL, lowercase method
    let res =
        send(&r, request("get", &format!("https://api.example/graphql?query={}", enc("{ postsCount }")), &[], ""))
            .await;
    assert_eq!(body(&res)["data"]["postsCount"], 3);

    let res = send(&r, get(&format!("query={q}&variables={}", enc("{nope")))).await;
    assert_eq!((res.status, message(&res)), (400, "`variables` is not valid JSON".into()));
    let res = send(&r, request("GET", "/graphql", &[("accept", "text/html")], "")).await;
    assert_eq!((res.status, message(&res)), (400, "missing `query`".into()), "no GraphiQL unless configured");

    // mutations need POST: a link or an image must not run them
    let res = send(&r, get(&format!("query={}", enc("mutation { touch }")))).await;
    assert_eq!((res.status, message(&res)), (405, "mutations need a POST request".into()));
    assert_eq!(header(&res, "allow"), Some("POST"));
    let doc = enc("query Q { postsCount } mutation M { touch }");
    let res = send(&r, get(&format!("query={doc}&operationName=M"))).await;
    assert_eq!(res.status, 405, "the named operation counts");
    let res = send(&r, get(&format!("query={doc}&operationName=Q"))).await;
    assert_eq!((res.status, body(&res)["data"]["postsCount"].as_i64()), (200, Some(3)));
    let query = |body: &str| request("QUERY", "/graphql", &[("content-type", "application/json")], body);
    let res = send(&r, query(r#"{"query":"mutation { touch }"}"#)).await;
    assert_eq!((res.status, header(&res, "allow")), (405, Some("POST")));
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    let res = send(&r, query(r#"{"query":"{ postsCount }"}"#)).await;
    assert_eq!(body(&res)["data"]["postsCount"], 3);
    let res = send(&r, post("/graphql", r#"{"query":"mutation { touch }"}"#)).await;
    assert_eq!((res.status, body(&res)["data"]["touch"].as_bool()), (200, Some(true)));
    assert_eq!(ran.load(Ordering::SeqCst), 1);

    // QUERY bodies must be JSON as well
    let res =
        send(&r, request("QUERY", "/graphql", &[("content-type", "text/plain")], r#"{"query":"{ postsCount }"}"#))
            .await;
    assert_eq!(res.status, 415);
    let res = send(&r, post("/graphql", "{not json")).await;
    assert_eq!(res.status, 400);
    assert!(message(&res).starts_with("invalid request body"), "{}", text(&res));

    for method in ["PUT", "DELETE", "PATCH"] {
        let res = send(&r, request(method, "/graphql", &[("content-type", "application/json")], "{}")).await;
        assert_eq!((res.status, header(&res, "allow")), (405, Some("GET, POST, QUERY")), "{method}");
        assert_eq!(message(&res), "use GET, POST or QUERY");
    }
    let res = send(&r, request("OPTIONS", "/graphql", &[], "")).await;
    assert_eq!((res.status, res.body.bytes()), (204, Some(&[][..])));
}

/// `application/graphql-response+json` answers requests that never ran with
/// 400; plain JSON is always 200.
#[tokio::test(flavor = "multi_thread")]
async fn http_response_media_types() {
    let mut b = open("media").await;
    field(&mut b, Place::Query, "boom")
        .returns("String")
        .resolve(|_: Call| async { Err::<String, _>(Error::new("kaboom")) });
    let r = b.finish().unwrap();
    let ask = |query: &str, accept: &str| {
        request(
            "POST",
            "/graphql",
            &[("content-type", "application/json"), ("accept", accept)],
            json!({ "query": query }).to_string(),
        )
    };
    let gql = "application/graphql-response+json";
    for broken in ["{ postsCount", "{ nope }"] {
        let res = send(&r, ask(broken, gql)).await;
        assert_eq!(res.status, 400, "{broken}");
        assert_eq!(header(&res, "content-type"), Some("application/graphql-response+json; charset=utf-8"));
        assert!(body(&res)["errors"].is_array());
        let res = send(&r, ask(broken, "application/json")).await;
        assert_eq!(res.status, 200, "{broken}");
        assert_eq!(header(&res, "content-type"), Some("application/json; charset=utf-8"));
    }
    let res = send(&r, ask("{ postsCount }", gql)).await;
    assert_eq!(
        (res.status, header(&res, "content-type")),
        (200, Some("application/graphql-response+json; charset=utf-8"))
    );
    // it ran, partly: 200 with the error
    let res = send(&r, ask("{ postsCount boom }", gql)).await;
    assert_eq!(res.status, 200, "{}", text(&res));
    assert_eq!(body(&res)["data"]["postsCount"], 3);
    assert_eq!(message(&res), "kaboom");
}

/// A context that fails answers with its code's status; internal errors are
/// reported and masked. Requests that run nothing never build a context.
#[tokio::test(flavor = "multi_thread")]
async fn http_context_failures() {
    let url = fresh("context");
    let reported: Arc<Mutex<Vec<String>>> = Default::default();
    let engine = |mask: bool| {
        let (url, reported) = (url.clone(), reported.clone());
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.schema.errors.mask = mask;
            b.schema.errors.report = Some(Arc::new(move |e: &Error| reported.lock().unwrap().push(e.message().into())));
            b.finish().unwrap()
        }
    };
    let r = engine(true).await;
    let q = || post("/graphql", r#"{"query":"{ postsCount }"}"#);
    let cases = [
        (Error::unauthenticated("who are you"), 401, "who are you", "UNAUTHENTICATED"),
        (Error::forbidden("not you"), 403, "not you", "FORBIDDEN"),
        (Error::new("refused"), 401, "refused", "UNAUTHENTICATED"),
        (Error::bad_request("odd token"), 400, "odd token", "BAD_REQUEST"),
        (Error::internal("db password wrong"), 500, "Unexpected error.", "INTERNAL_SERVER_ERROR"),
    ];
    for (error, status, text, code) in cases {
        let res = r.handle(q(), refusing(error)).await;
        assert_eq!(res.status, status, "{text}");
        let b = body(&res);
        assert_eq!(b["errors"][0]["message"], text);
        assert_eq!(b["errors"][0]["extensions"]["code"], code);
    }
    assert_eq!(*reported.lock().unwrap(), vec!["db password wrong".to_string()], "only internal errors are reported");
    let r = engine(false).await;
    let res = r.handle(q(), refusing(Error::internal("db password wrong"))).await;
    assert_eq!((res.status, message(&res)), (500, "db password wrong".into()), "unmasked in development");

    let calls = Arc::new(AtomicUsize::new(0));
    for req in [
        request("GET", "/graphql", &[], ""),
        request("PUT", "/graphql", &[], ""),
        post("/graphql", "nope"),
        request("OPTIONS", "/graphql", &[], ""),
        post("/graphql", r#"{"query":"subscription { users { id } }"}"#),
    ] {
        let res = r.handle(req, counted(&calls)).await;
        assert!(res.status >= 204, "{}", res.status);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// CORS headers only for listed origins; `*` never with credentials.
#[tokio::test(flavor = "multi_thread")]
async fn cors_headers_follow_the_configuration() {
    let url = fresh("cors");
    let engine = |cors: Option<Cors>| {
        let url = url.clone();
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.http.cors = cors;
            b.http.rest = Some(RestConfig::default());
            b.finish().unwrap()
        }
    };
    let preflight = |origin: &str, asked: Option<&str>| {
        let mut h = vec![("origin", origin), ("access-control-request-method", "POST")];
        if let Some(a) = asked {
            h.push(("access-control-request-headers", a));
        }
        request("OPTIONS", "/graphql", &h, "")
    };
    let cors_of = |res: &HttpResponse| -> Vec<(String, String)> {
        let mut h: Vec<(String, String)> = res
            .headers
            .iter()
            .filter(|(k, _)| k.starts_with("access-control-") || k == "vary")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        h.sort();
        h
    };
    let pairs = |h: &[(&str, &str)]| -> Vec<(String, String)> {
        let mut h: Vec<(String, String)> = h.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        h.sort();
        h
    };

    let listed = Cors::origins(["https://app.example"])
        .credentials()
        .allowed_headers(["content-type", "authorization"])
        .max_age(600);
    let r = engine(Some(listed)).await;
    let res = send(&r, preflight("https://app.example", Some("x-custom"))).await;
    assert_eq!(res.status, 204);
    assert_eq!(
        cors_of(&res),
        pairs(&[
            ("access-control-allow-origin", "https://app.example"),
            ("vary", "Origin"),
            ("access-control-allow-credentials", "true"),
            ("access-control-allow-methods", "GET, POST, QUERY, PUT, PATCH, DELETE, OPTIONS"),
            // the configured headers, not what the browser asked for
            ("access-control-allow-headers", "content-type, authorization"),
            ("access-control-max-age", "600"),
        ])
    );
    let get =
        request("GET", &format!("/graphql?query={}", enc("{ postsCount }")), &[("origin", "https://app.example")], "");
    let res = send(&r, get).await;
    assert_eq!(
        cors_of(&res),
        pairs(&[
            ("access-control-allow-origin", "https://app.example"),
            ("vary", "Origin"),
            ("access-control-allow-credentials", "true"),
        ]),
        "no preflight headers on actual requests"
    );
    // REST answers get them too
    let res = send(&r, request("GET", "/api/posts", &[("origin", "https://app.example")], "")).await;
    assert_eq!((res.status, header(&res, "access-control-allow-origin")), (200, Some("https://app.example")));
    for origin in ["https://evil.example", "https://app.example.evil", "http://app.example"] {
        let res = send(&r, preflight(origin, Some("x-custom"))).await;
        assert_eq!(res.status, 204);
        assert!(cors_of(&res).is_empty(), "{origin}");
    }

    let r = engine(Some(Cors::any())).await;
    let res = send(&r, preflight("https://anyone.example", Some("x-custom"))).await;
    assert_eq!(
        cors_of(&res),
        pairs(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "GET, POST, QUERY, PUT, PATCH, DELETE, OPTIONS"),
            ("access-control-allow-headers", "x-custom"),
        ])
    );
    let res = send(&r, preflight("https://anyone.example", None)).await;
    assert!(header(&res, "access-control-allow-headers").is_none());

    // a listed origin next to `*` gets credentials, others only `*`
    let r = engine(Some(Cors { origins: vec!["*".into(), "https://app.example".into()], ..Default::default() })).await;
    let res = send(&r, preflight("https://app.example", None)).await;
    assert_eq!(header(&res, "access-control-allow-origin"), Some("https://app.example"));
    let res = send(&r, preflight("https://other.example", None)).await;
    assert_eq!(header(&res, "access-control-allow-origin"), Some("*"));
    assert!(header(&res, "vary").is_none());

    let r = engine(None).await;
    let res = send(&r, preflight("https://app.example", Some("x"))).await;
    assert_eq!((res.status, cors_of(&res).len()), (204, 0));
}

/// GraphiQL for browsers, its files from rumble itself, and the security
/// headers of HTML pages.
#[tokio::test(flavor = "multi_thread")]
async fn graphiql_and_api_reference() {
    let url = fresh("graphiql");
    let engine = |graphiql: bool, assets: Option<Option<rumble::ui::Assets>>| {
        let url = url.clone();
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.http.graphiql = graphiql;
            b.http.rest = Some(RestConfig::default());
            if let Some(assets) = assets {
                b.ui_assets = assets;
            }
            b.finish().unwrap()
        }
    };
    let html = [("accept", "text/html,application/xhtml+xml")];
    let r = engine(true, None).await;
    for url in ["/graphql", "/graphql/", "http://api.example/graphql?debug=1"] {
        let res = send(&r, request("GET", url, &html, "")).await;
        assert_eq!(res.status, 200, "{url}");
        assert_eq!(header(&res, "content-type"), Some("text/html; charset=utf-8"));
        let page = text(&res);
        assert!(page.contains(r#"<script src="/graphql/_assets/graphiql.js">"#), "{url}: {page}");
        assert!(!page.contains("://"), "nothing from a CDN");
        assert!(header(&res, "content-security-policy").unwrap().starts_with("default-src 'self'"));
        assert!(header(&res, "content-security-policy").unwrap().contains("frame-ancestors 'none'"));
        assert_eq!(header(&res, "x-frame-options"), Some("DENY"));
        assert_eq!(header(&res, "referrer-policy"), Some("no-referrer"));
        assert_eq!(header(&res, "x-content-type-options"), Some("nosniff"));
    }
    // not for API clients, and a query still runs
    let res = send(&r, request("GET", "/graphql", &[("accept", "application/json")], "")).await;
    assert_eq!(res.status, 400);
    assert!(header(&res, "content-security-policy").is_none(), "only HTML pages get the CSP");
    let res = send(&r, request("GET", &format!("/graphql?query={}", enc("{ postsCount }")), &html, "")).await;
    assert_eq!(body(&res)["data"]["postsCount"], 3);

    // the files, gzipped once
    let gz = [("accept-encoding", "gzip")];
    for (name, ty) in
        [("graphiql.js", "text/javascript"), ("graphiql.css", "text/css"), ("react.js", "text/javascript")]
    {
        let res = send(&r, request("GET", &format!("/graphql/_assets/{name}?v=2"), &gz, "")).await;
        assert_eq!(res.status, 200, "{name}");
        assert_eq!(header(&res, "content-type"), Some(format!("{ty}; charset=utf-8").as_str()));
        assert_eq!(headers(&res, "content-encoding"), vec!["gzip"], "{name}");
        assert_eq!(header(&res, "cache-control"), Some("public, max-age=86400"));
        assert!(gunzip(res.body.bytes().unwrap()).len() > 1000, "{name}");
    }
    let res = send(&r, request("GET", "/graphql/_assets/secrets.js", &[], "")).await;
    assert_eq!((res.status, text(&res)), (404, "no such file".into()));
    let res = send(&r, request("GET", "/graphql/_assets/../Cargo.toml", &[], "")).await;
    assert_eq!(res.status, 400, "not an asset name: an ordinary GET without a query");

    // the API reference on the REST base path
    for url in ["/api", "/api/", "/api/docs"] {
        let res = send(&r, request("GET", url, &html, "")).await;
        assert_eq!(res.status, 200, "{url}");
        let page = text(&res);
        assert!(page.contains(r#"url: "/api/openapi.json""#) && page.contains("/api/_assets/scalar.js"), "{page}");
        assert_eq!(header(&res, "x-frame-options"), Some("DENY"));
    }
    let res = send(&r, request("GET", "/api/_assets/scalar.js", &[], "")).await;
    assert_eq!((res.status, header(&res, "content-encoding")), (200, Some("gzip")));
    let res = send(&r, request("GET", "/api/_assets/evil.js", &[], "")).await;
    assert_eq!(res.status, 404);
    let res = send(&r, request("GET", "/api", &[], "")).await;
    assert_eq!((res.status, message(&res)), (404, "no such route".into()));

    // without graphiql: neither pages nor files
    let r = engine(false, None).await;
    assert_eq!(send(&r, request("GET", "/graphql", &html, "")).await.status, 400);
    assert_eq!(send(&r, request("GET", "/graphql/_assets/graphiql.js", &[], "")).await.status, 400);
    assert_eq!(send(&r, request("GET", "/api/docs", &html, "")).await.status, 404);
    assert_eq!(send(&r, request("GET", "/api/_assets/scalar.js", &[], "")).await.status, 404);
    // without files: no pages either
    let r = engine(true, Some(None)).await;
    assert_eq!(send(&r, request("GET", "/graphql", &html, "")).await.status, 400);
    assert_eq!(send(&r, request("GET", "/api", &html, "")).await.status, 404);
    // the host's files, which may lack one
    let asked: Arc<Mutex<Vec<String>>> = Default::default();
    let asked2 = asked.clone();
    let assets: rumble::ui::Assets = Arc::new(move |name: String| {
        asked2.lock().unwrap().push(name.clone());
        Box::pin(async move { (name == "react.js").then(|| b"gz".to_vec()) })
    });
    let r = engine(true, Some(Some(assets))).await;
    let res = send(&r, request("GET", "/graphql/_assets/react.js", &[], "")).await;
    assert_eq!((res.status, res.body.bytes()), (200, Some(&b"gz"[..])));
    assert_eq!(send(&r, request("GET", "/graphql/_assets/graphiql.js", &[], "")).await.status, 404);
    assert_eq!(send(&r, request("GET", "/graphql/_assets/x.js", &[], "")).await.status, 404);
    assert_eq!(*asked.lock().unwrap(), vec!["react.js".to_string(), "graphiql.js".to_string()], "unknown names never");
}

/// Whole bodies over 1 KiB are gzipped for clients that take gzip; event
/// streams never are.
#[tokio::test(flavor = "multi_thread")]
async fn compresses_large_responses() {
    let url = fresh("gzip");
    let engine = |compression: bool| {
        let url = url.clone();
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.http.compression = compression;
            field(&mut b, Place::Query, "big").returns("String!").resolve(|_: Call| async { Ok("x".repeat(4000)) });
            b.finish().unwrap()
        }
    };
    let ask = |query: &str, encoding: Option<&str>| {
        let mut h = vec![("content-type", "application/json"), ("accept", "application/json, text/event-stream")];
        if let Some(e) = encoding {
            h.push(("accept-encoding", e));
        }
        request("POST", "/graphql", &h, json!({ "query": query }).to_string())
    };
    let r = engine(true).await;
    for encoding in ["gzip", "br;q=1.0, gzip;q=0.5", "*", "x-gzip"] {
        let res = send(&r, ask("{ big }", Some(encoding))).await;
        assert_eq!(header(&res, "content-encoding"), Some("gzip"), "{encoding}");
        assert_eq!(header(&res, "vary"), Some("Accept-Encoding"));
        let json: Json = serde_json::from_slice(&gunzip(res.body.bytes().unwrap())).unwrap();
        assert_eq!(json["data"]["big"].as_str().map(str::len), Some(4000));
        assert!(res.body.bytes().unwrap().len() < 1000, "compressed");
    }
    for encoding in [None, Some("gzip;q=0"), Some("identity"), Some("br")] {
        let res = send(&r, ask("{ big }", encoding)).await;
        assert_eq!(header(&res, "content-encoding"), None, "{encoding:?}");
        assert_eq!(body(&res)["data"]["big"].as_str().map(str::len), Some(4000));
    }
    let res = send(&r, ask("{ postsCount }", Some("gzip"))).await;
    assert_eq!((header(&res, "content-encoding"), body(&res)["data"]["postsCount"].as_i64()), (None, Some(3)), "small");
    let res = send(&r, ask("subscription { posts { id title } }", Some("gzip"))).await;
    assert_eq!(header(&res, "content-encoding"), None);
    assert!(chunk(&mut stream(res)).await.unwrap().starts_with("event: next"));

    let r = engine(false).await;
    let res = send(&r, ask("{ big }", Some("gzip"))).await;
    assert_eq!(header(&res, "content-encoding"), None);
}

/// Subscriptions over server-sent events: pings while quiet, an error and
/// `complete` when they end.
#[tokio::test(flavor = "multi_thread")]
async fn sse_pings_and_completes() {
    let mut b = open("sse").await;
    b.sleep = Some(quick_pings());
    b.max_subscription_lifetime = Some(Duration::from_millis(400));
    let r = b.finish().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let q = enc(r#"subscription { post(id: "p1") { title } }"#);
    let res = r.handle(request("GET", &format!("/graphql?query={q}"), &[], ""), counted(&calls)).await;
    assert_eq!((res.status, calls.load(Ordering::SeqCst)), (406, 0));
    assert_eq!(message(&res), "subscriptions need `accept: text/event-stream` or a WebSocket");

    let res = r
        .handle(request("GET", &format!("/graphql?query={q}"), &[("accept", "text/event-stream")], ""), counted(&calls))
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(header(&res, "content-type"), Some("text/event-stream; charset=utf-8"));
    assert_eq!(header(&res, "cache-control"), Some("no-cache"));
    assert_eq!(header(&res, "x-accel-buffering"), Some("no"));
    let mut events = stream(res);
    assert_eq!(chunk(&mut events).await.unwrap(), "event: next\ndata: {\"data\":{\"post\":{\"title\":\"A1\"}}}\n\n");
    assert_eq!(chunk(&mut events).await.unwrap(), ": ping\n\n", "a comment while quiet");
    let mut rest = vec![];
    while let Some(c) = chunk(&mut events).await {
        rest.push(c);
    }
    let rest: Vec<&String> = rest.iter().filter(|c| *c != ": ping\n\n").collect();
    assert_eq!(rest.len(), 2, "{rest:?}");
    assert!(
        rest[0].starts_with("event: next\ndata: ") && rest[0].contains(rumble::SUBSCRIPTION_EXPIRED),
        "{}",
        rest[0]
    );
    assert_eq!(rest[1], "event: complete\ndata:\n\n");

    // bodies print as what they are
    let whole = Body::Bytes(b"{}".to_vec());
    assert_eq!((format!("{whole:?}"), whole.bytes()), ("Body::Bytes({})".to_string(), Some(&b"{}"[..])));
    let streamed = Body::Stream(futures_util::stream::empty().boxed());
    assert_eq!((format!("{streamed:?}"), streamed.bytes()), ("Body::Stream".to_string(), None));
}

// ---------------------------------------------------------------------------
// REST

/// A REST engine: queries, mutations by verb, and a field echoing its
/// arguments.
async fn rest_engine(url: &str, rest: RestConfig, deleted: Arc<Mutex<Vec<String>>>) -> Engine {
    let mut b = builder(url).await;
    read_all(&mut b);
    b.http.rest = Some(rest);
    field(&mut b, Place::Query, "echo")
        .arg("n", "Int")
        .arg("f", "Float")
        .arg("b", "Boolean")
        .arg("list", "[Int!]")
        .arg("j", "JSON")
        .arg("s", "String")
        .arg("mail", "EmailAddress")
        .returns("JSON")
        .description("Sends the arguments back.")
        .resolve(|r: Call| async move { Ok(r.args.0) });
    field(&mut b, Place::Mutation, "deletePost").arg("id", "ID!").returns("Boolean!").resolve(move |r: Call| {
        let deleted = deleted.clone();
        async move {
            let id = r.args.0["id"].as_str().unwrap_or_default().to_string();
            match id.as_str() {
                "p3" => Err(Error::forbidden("not yours")),
                "gone" => Err(Error::not_found("no such post")),
                "bad" => Err(Error::new("bad id")),
                _ => {
                    deleted.lock().unwrap().push(id);
                    Ok(true)
                }
            }
        }
    });
    for name in ["putPost", "patchPost"] {
        field(&mut b, Place::Mutation, name)
            .arg("id", "ID!")
            .arg("title", "String")
            .returns("JSON")
            .resolve(|r: Call| async move { Ok(r.args.0) });
    }
    field(&mut b, Place::Mutation, "createPost")
        .arg("title", "String!")
        .returns("JSON")
        .resolve(|r: Call| async move { Ok(r.args.0) });
    b.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_methods_arguments_and_errors() {
    let url = fresh("rest");
    let deleted: Arc<Mutex<Vec<String>>> = Default::default();
    let r = rest_engine(&url, RestConfig::default(), deleted.clone()).await;
    let call = |method: &str, url: &str, body: &str| {
        let r = r.clone();
        let req = request(method, url, &[("content-type", "application/json")], body);
        async move { send(&r, req).await }
    };

    // GET reads query string arguments as their types
    let q = format!("/api/echo?n=5&f=1.5&b=true&list={}&j={}&s={}", enc("[1,2]"), enc(r#"{"a":[1]}"#), enc("hi there"));
    let res = call("GET", &q, "").await;
    assert_eq!(res.status, 200, "{}", text(&res));
    assert_eq!(body(&res), json!({ "n": 5, "f": 1.5, "b": true, "list": [1, 2], "j": { "a": [1] }, "s": "hi there" }));
    for (query, error) in [
        ("n=five", "argument `n`: not an integer"),
        ("f=x", "argument `f`: not a number"),
        ("b=yes", "argument `b`: not true or false"),
        ("list=%5B1", "argument `list`: not valid JSON"),
        ("j=%7B", "argument `j`: not valid JSON"),
        ("zzz=1", "unknown argument `zzz`"),
    ] {
        let res = call("GET", &format!("/api/echo?{query}"), "").await;
        assert_eq!(res.status, 400, "{query}");
        assert!(message(&res).starts_with(error), "{query}: {}", message(&res));
    }
    // QUERY takes a body; GET ignores one
    let res = call("QUERY", "/api/echo?n=1", r#"{"s":"x"}"#).await;
    assert_eq!(body(&res), json!({ "n": 1, "s": "x" }));
    assert_eq!(call("GET", "/api/echo", r#"{"zzz":1}"#).await.status, 200);
    let res = call("QUERY", "/api/echo", "[1]").await;
    assert_eq!((res.status, message(&res)), (400, "send the arguments as a JSON object".into()));
    let res = call("QUERY", "/api/echo", r#"{"zzz":1}"#).await;
    assert_eq!((res.status, message(&res)), (400, "unknown argument `zzz`".into()));
    // GraphQL errors of a bad argument: 400
    let res = call("QUERY", "/api/posts", r#"{"limit":"many"}"#).await;
    assert_eq!(res.status, 400);
    assert!(body(&res)["errors"].is_array());

    // mutations by the verb their name starts with; ids in the path
    let res = call("DELETE", "/api/deletePost/p1", "").await;
    assert_eq!((res.status, body(&res)), (200, json!(true)));
    let res = call("PUT", "/api/putPost/p%20x", r#"{"title":"T"}"#).await;
    assert_eq!(body(&res), json!({ "id": "p x", "title": "T" }), "decoded path segment");
    let res = call("PATCH", "/api/patchPost/p2", "").await;
    assert_eq!(body(&res), json!({ "id": "p2" }));
    let res = call("POST", "/api/createPost", r#"{"title":"New"}"#).await;
    assert_eq!(body(&res), json!({ "title": "New" }));
    for (method, url, allow) in [
        ("GET", "/api/deletePost/p1", "DELETE"),
        ("POST", "/api/deletePost/p1", "DELETE"),
        ("PATCH", "/api/putPost/p1", "PUT"),
        ("PUT", "/api/createPost", "POST"),
        ("POST", "/api/posts", "QUERY, GET"),
        ("DELETE", "/api/post/p1", "QUERY, GET"),
    ] {
        let res = call(method, url, "{}").await;
        assert_eq!((res.status, header(&res, "allow")), (405, Some(allow)), "{method} {url}");
        assert_eq!(message(&res), format!("use {allow}"));
    }
    assert_eq!(*deleted.lock().unwrap(), vec!["p1".to_string()], "refused methods ran nothing");

    // resolver errors answer with their code's status
    for (id, status) in [("p3", 403), ("gone", 404), ("bad", 400)] {
        let res = call("DELETE", &format!("/api/deletePost/{id}"), "").await;
        assert_eq!(res.status, status, "{id}: {}", text(&res));
    }

    // routes need their path segments, no more and no fewer
    for (url, error) in [
        ("/api/nope", "no route `nope`"),
        ("/api/post", "no route `post`"),
        ("/api/post/p1/extra", "no route `post`"),
        ("/api/createPost/x", "no route `createPost`"),
    ] {
        let res = call("GET", url, "").await;
        assert_eq!((res.status, message(&res)), (404, error.into()), "{url}");
    }
    let res = call("GET", "http://api.example/api/post/p%31?#frag", "").await;
    assert_eq!(body(&res)["title"], "A1", "{}", text(&res));
    let res = call("GET", "/api/webhook", "").await;
    assert_eq!((res.status, message(&res)), (404, "no route `webhook`".into()), "no webhooks configured");

    // the context only for routes that run
    let calls = Arc::new(AtomicUsize::new(0));
    for req in [
        request("GET", "/api/nope", &[], ""),
        request("POST", "/api/posts", &[("content-type", "application/json")], ""),
    ] {
        r.handle(req, counted(&calls)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let res = r.handle(request("GET", "/api/posts", &[], ""), refusing(Error::unauthenticated("sign in"))).await;
    assert_eq!((res.status, body(&res)["errors"][0]["extensions"]["code"].as_str()), (401, Some("UNAUTHENTICATED")));

    // another base path; paths that only start alike are not under it
    let r = rest_engine(&url, RestConfig::default().base_path("/v1/"), deleted.clone()).await;
    let res = send(&r, request("GET", "/v1/posts?limit=1", &[], "")).await;
    assert_eq!((res.status, body(&res).as_array().map(Vec::len)), (200, Some(1)));
    let res = send(&r, request("GET", "/v1x/posts", &[], "")).await;
    assert_eq!((res.status, message(&res)), (400, "missing `query`".into()), "GraphQL's GET, not REST");
    let doc = r.openapi();
    assert!(doc["paths"]["/v1/posts"].is_object(), "{}", doc["paths"]);
}

/// The OpenAPI document: one path per route, its methods and schemas.
#[tokio::test(flavor = "multi_thread")]
async fn openapi_describes_every_route() {
    let url = fresh("openapi");
    let r = rest_engine(&url, RestConfig::default(), Default::default()).await;
    let res = send(&r, request("GET", "/api/openapi.json", &[], "")).await;
    assert_eq!(res.status, 200);
    let doc = body(&res);
    assert_eq!(doc, r.openapi());

    let paths = doc["paths"].as_object().unwrap();
    let mut names: Vec<&str> = paths.keys().map(String::as_str).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "/api/createPost",
            "/api/deletePost/{id}",
            "/api/echo",
            "/api/patchPost/{id}",
            "/api/post/{id}",
            "/api/posts",
            "/api/postsCount",
            "/api/putPost/{id}",
            "/api/user/{id}",
            "/api/users",
        ]
    );
    let delete = &paths["/api/deletePost/{id}"];
    assert_eq!(delete.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["delete"]);
    assert_eq!(
        delete["delete"]["parameters"],
        json!([{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }])
    );
    assert!(delete["delete"].get("requestBody").is_none(), "the id is in the path");
    assert_eq!(delete["delete"]["tags"], json!(["Other"]));
    let create = &paths["/api/createPost"]["post"];
    assert_eq!(create["requestBody"]["required"], true);
    assert_eq!(create["requestBody"]["content"]["application/json"]["schema"]["required"], json!(["title"]));
    assert!(paths["/api/putPost/{id}"]["put"].is_object() && paths["/api/patchPost/{id}"]["patch"].is_object());

    let echo = &paths["/api/echo"];
    assert_eq!(echo["get"]["operationId"], "echo_get");
    assert_eq!(echo["query"]["operationId"], "echo");
    assert_eq!(echo["query"]["description"], "Sends the arguments back.");
    let params = echo["get"]["parameters"].as_array().unwrap();
    let param = |n: &str| params.iter().find(|p| p["name"] == n).unwrap().clone();
    assert_eq!(param("n"), json!({ "name": "n", "in": "query", "required": false, "schema": { "type": "integer" } }));
    assert_eq!(param("b")["schema"], json!({ "type": "boolean" }));
    assert_eq!(param("f")["schema"], json!({ "type": "number" }));
    assert_eq!(param("j")["schema"], json!({}));
    assert_eq!(param("mail")["schema"], json!({ "type": "string" }), "host scalars are strings");
    // lists and input objects travel as JSON
    assert_eq!(
        param("list")["content"]["application/json"]["schema"],
        json!({ "type": "array", "items": { "type": "integer" } })
    );
    assert!(echo["query"]["requestBody"]["content"]["application/json"]["schema"]["properties"]["list"].is_object());
    assert!(echo["get"].get("requestBody").is_none());

    // relations past the depth are keys
    let post = &paths["/api/post/{id}"]["query"]["responses"]["200"]["content"]["application/json"]["schema"];
    assert_eq!(post["properties"]["author"], json!({ "type": "object", "properties": { "id": { "type": "string" } } }));
    assert_eq!(post["properties"]["title"], json!({ "type": "string" }));
    let user = &paths["/api/user/{id}"]["query"]["responses"]["200"]["content"]["application/json"]["schema"];
    assert_eq!(user["properties"]["posts"]["type"], "array");
    assert_eq!(paths["/api/postsCount"]["query"]["tags"], json!(["Post"]), "counts go with their entity");

    // every reference resolves
    fn refs(v: &Json, out: &mut Vec<String>) {
        match v {
            Json::Object(m) => {
                if let Some(Json::String(r)) = m.get("$ref") {
                    out.push(r.clone());
                }
                m.values().for_each(|v| refs(v, out));
            }
            Json::Array(a) => a.iter().for_each(|v| refs(v, out)),
            _ => {}
        }
    }
    let mut all = vec![];
    refs(&doc, &mut all);
    assert!(!all.is_empty());
    for r in &all {
        let name = r.strip_prefix("#/components/schemas/").unwrap();
        assert!(doc["components"]["schemas"][name].is_object(), "{r} is not defined");
    }
    let schemas = doc["components"]["schemas"].as_object().unwrap();
    assert!(schemas.values().any(|s| s["enum"].is_array()), "enums are components");
    assert!(schemas.values().any(|s| s["type"] == "object" && s["properties"].is_object()), "input objects too");

    let tags: Vec<&str> = doc["tags"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tags, vec!["Post", "User", "Other"], "the catch-all last, no webhooks without the config");
    assert_eq!(doc["tags"][2]["description"], "Fields that serve no single entity.");

    // relation depth reaches the documented responses
    let r = rest_engine(&url, RestConfig::default().relation_depth(1), Default::default()).await;
    let doc = r.openapi();
    let author = &doc["paths"]["/api/post/{id}"]["query"]["responses"]["200"]["content"]["application/json"]["schema"]
        ["properties"]["author"];
    assert_eq!(author["properties"]["firstName"], json!({ "type": "string" }), "{author}");
    assert_eq!(
        author["properties"]["posts"]["items"],
        json!({ "type": "object", "properties": { "id": { "type": "string" } } })
    );
}

// ---------------------------------------------------------------------------
// webhooks

type Deliveries = tokio::sync::mpsc::UnboundedReceiver<(String, Json)>;

fn deliveries() -> (rumble::WebhookConfig, Deliveries) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(String, Json)>();
    let config = rumble::WebhookConfig::new(move |url, body| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((url, body));
            Ok(())
        }
    });
    (config, rx)
}

async fn delivery(rx: &mut Deliveries) -> (String, Json) {
    tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.expect("a delivery within 3s").unwrap()
}

async fn quiet(rx: &mut Deliveries) {
    let late = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
    assert!(late.is_err(), "{late:?}");
}

async fn webhook_engine(url: &str, hooks: rumble::WebhookConfig) -> Engine {
    let mut b = builder(url).await;
    read_all(&mut b);
    b.http.rest = Some(RestConfig::default().webhooks(hooks));
    subscription(&mut b, "ticks")
        .returns("Int!")
        .stream(|_: Call| futures_util::stream::iter(vec![Ok::<i32, Error>(1), Ok(2)]));
    b.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn webhook_requests_and_terminations() {
    use rumble::Termination;
    let url = fresh("webhooks");
    let (mut hooks, mut rx) = deliveries();
    let shown = format!(
        "{:?}",
        hooks.clone().max_lifetime(Duration::from_secs(5)).termination(Termination::Text("bye".into()))
    );
    assert!(shown.starts_with("WebhookConfig { max_lifetime: Some(5s), termination: Some(\"bye\")"), "{shown}");
    let shown = format!("{:?}", hooks.clone().termination(Termination::Custom(Arc::new(|_: &str| json!(null)))));
    assert!(shown.contains("termination: Some(\"custom\")"), "{shown}");
    let ids = Arc::new(AtomicUsize::new(0));
    let ids2 = ids.clone();
    hooks.new_id = Arc::new(move || format!("hook-{}", ids2.fetch_add(1, Ordering::SeqCst) + 1));
    let spawned = Arc::new(AtomicUsize::new(0));
    let spawned2 = spawned.clone();
    hooks.spawn = Arc::new(move |f| {
        spawned2.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(f);
    });
    let r = webhook_engine(&url, hooks.termination(Termination::Text("bye".into()))).await;
    let call = |method: &str, url: &str, body: &str| {
        let r = r.clone();
        let req = request(method, url, &[("content-type", "application/json")], body);
        async move { send(&r, req).await }
    };

    for (method, url, body, status, error) in [
        ("POST", "/api/webhook", "[]", 400, "send a JSON object"),
        ("POST", "/api/webhook", "", 400, "send a JSON object"),
        ("POST", "/api/webhook", r#"{"subscription":"users"}"#, 400, "send `subscription` and `url`"),
        ("POST", "/api/webhook", r#"{"subscription":1,"url":"http://h"}"#, 400, "send `subscription` and `url`"),
        (
            "POST",
            "/api/webhook",
            r#"{"subscription":"users","url":"http://h","variables":5}"#,
            400,
            "`variables` must be an object",
        ),
        ("POST", "/api/webhook", r#"{"subscription":"nope","url":"http://h"}"#, 404, "no subscription `nope`"),
        ("POST", "/api/webhook/unknown", "{}", 404, "no subscription `unknown`"),
        ("POST", "/api/webhook/unknown", "1", 400, "send a JSON object"),
        ("POST", "/api/webhook/unknown", r#"{"variables":[]}"#, 400, "`variables` must be an object"),
        ("POST", "/api/webhook/a/b", "{}", 404, "no such route"),
        ("DELETE", "/api/webhook", "", 404, "no such route"),
        ("PUT", "/api/webhook", "{}", 405, "use POST or DELETE"),
        ("GET", "/api/webhook/x", "", 405, "use POST or DELETE"),
    ] {
        let res = call(method, url, body).await;
        assert_eq!((res.status, message(&res)), (status, error.into()), "{method} {url} {body}");
        if status == 405 {
            assert_eq!(header(&res, "allow"), Some("POST, DELETE"));
        }
    }
    assert_eq!(spawned.load(Ordering::SeqCst), 0, "nothing started");
    // (an unknown subscription used up an id)
    ids.store(0, Ordering::SeqCst);
    // a refused context starts nothing
    let start = request(
        "POST",
        "/api/webhook",
        &[("content-type", "application/json")],
        r#"{"subscription":"users","url":"http://h"}"#,
    );
    let res = r.handle(start.clone(), refusing(Error::unauthenticated("sign in"))).await;
    assert_eq!(res.status, 401);
    let res = r
        .handle(
            request("POST", "/api/webhook/x", &[("content-type", "application/json")], "{}"),
            refusing(Error::forbidden("no")),
        )
        .await;
    assert_eq!(res.status, 403);
    quiet(&mut rx).await;

    // variables may be null; the configured id, spawn and termination text
    let res =
        call("POST", "/api/webhook", r#"{"subscription":"post","variables":{"id":"p1"},"url":"http://h/1"}"#).await;
    assert_eq!((res.status, body(&res)), (200, json!({ "id": "hook-1" })));
    assert_eq!(
        delivery(&mut rx).await,
        (
            "http://h/1".into(),
            json!({ "data": { "post": { "id": "p1", "title": "A1", "published": true, "ownerId": "u1", "author": { "id": "u1" } } } })
        )
    );
    let res = call("POST", "/api/webhook/hook-1", r#"{"variables":{"id":"p3"}}"#).await;
    assert_eq!((res.status, body(&res)), (200, json!({ "id": "hook-1" })), "the same id");
    let (to, restarted) = delivery(&mut rx).await;
    assert_eq!((to.as_str(), &restarted["data"]["post"]["title"]), ("http://h/1", &json!("B1")), "the same URL");
    assert_eq!(spawned.load(Ordering::SeqCst), 2);
    let res = call("DELETE", "/api/webhook/hook-1", "").await;
    assert_eq!(res.status, 200);
    let (to, last) = delivery(&mut rx).await;
    assert_eq!(
        (to.as_str(), last),
        ("http://h/1", json!({ "extensions": { "webhook": { "termination": { "reason": "bye" } } } }))
    );
    quiet(&mut rx).await;

    // a finite subscription completes on its own
    let r = webhook_engine(&url, deliveries_with(&mut rx, Some(Termination::Reason), None)).await;
    let res = send(&r, post("/api/webhook", r#"{"subscription":"ticks","url":"http://h/t"}"#)).await;
    assert_eq!(res.status, 200, "{}", text(&res));
    let id = body(&res)["id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 36, "a UUID by default: {id}");
    assert_eq!(delivery(&mut rx).await.1, json!({ "data": { "ticks": 1 } }));
    assert_eq!(delivery(&mut rx).await.1, json!({ "data": { "ticks": 2 } }));
    assert_eq!(
        delivery(&mut rx).await.1["extensions"]["webhook"]["termination"]["reason"],
        "Subscription completed gracefully"
    );
    // gone already: stopping sends nothing more
    assert_eq!(send(&r, request("DELETE", &format!("/api/webhook/{id}"), &[], "")).await.status, 200);
    let res = send(&r, post(&format!("/api/webhook/{id}"), "{}")).await;
    assert_eq!(res.status, 404, "ended subscriptions can't be restarted");
    quiet(&mut rx).await;

    // the lifetime ends it, with a message of the host's making
    let custom = Termination::Custom(Arc::new(|reason: &str| json!({ "why": reason })));
    let r = webhook_engine(&url, deliveries_with(&mut rx, Some(custom), Some(Duration::from_millis(300)))).await;
    let res = send(&r, post("/api/webhook", r#"{"subscription":"users","url":"http://h/l"}"#)).await;
    assert_eq!(res.status, 200);
    assert!(delivery(&mut rx).await.1["data"]["users"].is_array());
    let (to, last) = delivery(&mut rx).await;
    assert_eq!(
        (to.as_str(), last),
        (
            "http://h/l",
            json!({ "extensions": { "webhook": { "termination": { "why": "Max subscription lifetime reached" } } } })
        )
    );
    r.changed("users");
    quiet(&mut rx).await;

    // without a termination message nothing is sent on stopping
    let r = webhook_engine(&url, deliveries_with(&mut rx, None, None)).await;
    let res = send(&r, post("/api/webhook", r#"{"subscription":"users","url":"http://h/n"}"#)).await;
    let id = body(&res)["id"].as_str().unwrap().to_string();
    delivery(&mut rx).await;
    assert_eq!(send(&r, request("DELETE", &format!("/api/webhook/{id}"), &[], "")).await.status, 200);
    r.changed("users");
    quiet(&mut rx).await;
}

/// Webhooks delivering into `rx`'s channel (replacing it).
fn deliveries_with(
    rx: &mut Deliveries,
    termination: Option<rumble::Termination>,
    lifetime: Option<Duration>,
) -> rumble::WebhookConfig {
    let (mut config, new_rx) = deliveries();
    *rx = new_rx;
    config.termination = termination;
    config.max_lifetime = lifetime;
    config
}

/// The OpenAPI document describes the webhook routes when they are served.
#[tokio::test(flavor = "multi_thread")]
async fn openapi_describes_webhooks() {
    let url = fresh("openapi_hooks");
    let (hooks, _rx) = deliveries();
    let r = webhook_engine(&url, hooks).await;
    let doc = r.openapi();
    let create = &doc["components"]["schemas"]["WebhookCreateBody"];
    let subscriptions = create["properties"]["subscription"]["enum"].as_array().unwrap();
    assert!(subscriptions.contains(&json!("ticks")) && subscriptions.contains(&json!("post")), "{subscriptions:?}");
    assert_eq!(create["required"], json!(["subscription", "url"]));
    assert!(doc["components"]["schemas"]["WebhookUpdateBody"].is_object());
    assert_eq!(doc["paths"]["/api/webhook/{id}"]["post"]["operationId"], "webhook_update");
    assert_eq!(doc["paths"]["/api/webhook/{id}"]["delete"]["operationId"], "webhook_delete");
    assert_eq!(doc["tags"].as_array().unwrap().last().unwrap()["name"], "Webhooks");
    assert!(doc["paths"].get("/api/ticks").is_none(), "subscriptions are not routes");
}

// ---------------------------------------------------------------------------
// MCP

const MODERN: &str = "2026-07-28";

fn rpc_request(url: &str, headers: &[(&str, &str)], body: &Json) -> HttpRequest {
    let mut h = vec![("content-type", "application/json")];
    h.extend_from_slice(headers);
    request("POST", url, &h, body.to_string())
}

async fn rpc(r: &Engine, headers: &[(&str, &str)], body: Json) -> (u16, Json) {
    let res = send(r, rpc_request("/mcp", headers, &body)).await;
    (res.status, body_of(&res))
}

fn body_of(res: &HttpResponse) -> Json {
    body(res)
}

/// A request of the stateless protocol: the version in `_meta`.
fn modern(id: Json, method: &str, mut params: Json) -> Json {
    params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": MODERN });
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn tool_call(id: i64, name: &str, arguments: Json) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_handshake_and_json_rpc() {
    let url = fresh("mcp_rpc");
    let mut b = builder(&url).await;
    read_all(&mut b);
    b.http.mcp = Some(McpConfig::default().name("shop", "2.0").instructions("Read posts."));
    let r = b.finish().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));

    let (status, init) = rpc(
        &r,
        &[],
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        init,
        json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": { "tools": { "listChanged": false }, "resources": { "subscribe": false, "listChanged": false } },
            "serverInfo": { "name": "shop", "version": "2.0" },
            "instructions": "Read posts.",
            "resultType": "complete",
        } })
    );
    for version in ["2025-03-26", "2025-06-18", "2025-11-25"] {
        let (_, init) = rpc(
            &r,
            &[],
            json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": version } }),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], version);
    }
    let (_, pong) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": "a", "method": "ping" })).await;
    assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": "a", "result": { "resultType": "complete" } }));
    let (status, unknown) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 3, "method": "prompts/list" })).await;
    assert_eq!(status, 200, "older protocols answer errors with 200");
    assert_eq!(unknown["error"], json!({ "code": -32601, "message": "unknown method `prompts/list`" }));
    assert_eq!(unknown["id"], 3);
    // params that are not an object count as none
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": [1] })).await;
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 5, "{list}");
    assert_eq!(
        (list["result"]["ttlMs"].as_i64(), list["result"]["cacheScope"].as_str()),
        (Some(60_000), Some("public"))
    );

    // notifications get no answer, and run nothing
    let notify =
        rpc_request("/mcp", &[], &json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "posts" } }));
    let res = r.handle(notify, counted(&calls)).await;
    assert_eq!((res.status, text(&res), calls.load(Ordering::SeqCst)), (202, String::new(), 0));
    // one message per request: no batches
    for broken in ["[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]", "{nope", "\"ping\"", ""] {
        let res = send(&r, request("POST", "/mcp", &[("content-type", "application/json")], broken)).await;
        assert_eq!(res.status, 400, "{broken}");
        assert_eq!(
            body(&res),
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "send one JSON-RPC message as a JSON object" } })
        );
    }
    for method in ["GET", "DELETE", "PUT"] {
        let res = send(&r, request(method, "/mcp", &[], "")).await;
        assert_eq!((res.status, header(&res, "allow"), text(&res)), (405, Some("POST"), "use POST".into()), "{method}");
    }

    // resources: none listed, a template per single-row query
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" })).await;
    assert_eq!(list["result"]["resources"], json!([]));
    let (_, templates) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 6, "method": "resources/templates/list" })).await;
    let mut uris: Vec<&str> = templates["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["uriTemplate"].as_str().unwrap())
        .collect();
    uris.sort();
    assert_eq!(uris, vec!["rumble://post/{id}", "rumble://user/{id}"]);
    let post =
        templates["result"]["resourceTemplates"].as_array().unwrap().iter().find(|t| t["name"] == "post").unwrap();
    assert_eq!(
        (post["mimeType"].as_str(), post["description"].as_str()),
        (Some("application/json"), Some("Get a single post by its id"))
    );

    // without instructions the key is left out
    let mut b = builder(&url).await;
    read_all(&mut b);
    b.http.mcp = Some(McpConfig::default());
    let r = b.finish().unwrap();
    let (_, init) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })).await;
    assert!(init["result"].get("instructions").is_none(), "{init}");
    assert_eq!(init["result"]["serverInfo"], json!({ "name": "rumble", "version": "1.0.0" }));
}

/// The stateless protocol: headers must repeat what the body says.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_stateless_protocol_headers() {
    let mut b = open("mcp_headers").await;
    b.http.mcp = Some(McpConfig::default());
    let r = b.finish().unwrap();
    let ok = |method: &'static str| vec![("mcp-protocol-version", MODERN), ("mcp-method", method)];

    let (status, discover) = rpc(&r, &ok("server/discover"), modern(json!(1), "server/discover", json!({}))).await;
    assert_eq!(status, 200, "{discover}");
    let result = &discover["result"];
    assert_eq!(result["supportedVersions"], json!(["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"]));
    assert_eq!(result["capabilities"]["resources"]["subscribe"], true);
    assert_eq!(result["_meta"]["io.modelcontextprotocol/serverInfo"], json!({ "name": "rumble", "version": "1.0.0" }));
    assert_eq!(result["resultType"], "complete");

    let mismatch = |status: u16, body: &Json, what: &str| {
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"]["code"], -32020, "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains(what), "{body}");
    };
    let (status, body) =
        rpc(&r, &[("mcp-method", "server/discover")], modern(json!(2), "server/discover", json!({}))).await;
    mismatch(status, &body, "MCP-Protocol-Version");
    let (status, body) = rpc(
        &r,
        &[("mcp-protocol-version", "2025-06-18"), ("mcp-method", "server/discover")],
        modern(json!(3), "server/discover", json!({})),
    )
    .await;
    mismatch(status, &body, "MCP-Protocol-Version");
    let (status, body) = rpc(&r, &ok("tools/list"), modern(json!(4), "server/discover", json!({}))).await;
    mismatch(status, &body, "Mcp-Method");

    // a version the server does not speak statelessly
    let mut old = modern(json!(5), "tools/list", json!({}));
    old["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2025-06-18");
    let (status, body) = rpc(&r, &[("mcp-protocol-version", "2025-06-18"), ("mcp-method", "tools/list")], old).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        json!({ "code": -32022, "message": "Unsupported protocol version", "data": {
            "supported": ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"], "requested": "2025-06-18" } })
    );

    // Mcp-Name: plain or base64, and it must match
    let call = |id: i64| modern(json!(id), "tools/call", json!({ "name": "post", "arguments": { "id": "p1" } }));
    for (name, fine) in [
        (Some("post"), true),
        (Some("=?base64?cG9zdA==?="), true),
        (Some("=?base64?cG9zdA?="), true),
        (Some("posts"), false),
        (Some("=?base64?cG9zdHM=?="), false),
        (Some("=?base64?*!*?="), false),
        (None, false),
    ] {
        let mut h = ok("tools/call");
        if let Some(n) = name {
            h.push(("mcp-name", n));
        }
        let (status, body) = rpc(&r, &h, call(6)).await;
        if fine {
            assert_eq!(
                (status, &body["result"]["structuredContent"]["result"]["title"]),
                (200, &json!("A1")),
                "{name:?}"
            );
        } else {
            mismatch(status, &body, "Mcp-Name");
        }
    }
    let read = modern(json!(7), "resources/read", json!({ "uri": "rumble://post/p1" }));
    let (status, body) = rpc(&r, &ok("resources/read"), read.clone()).await;
    mismatch(status, &body, "Mcp-Name");
    let mut h = ok("resources/read");
    h.push(("mcp-name", "rumble://post/p1"));
    let (status, body) = rpc(&r, &h, read).await;
    assert_eq!(status, 200, "{body}");

    // both base64 alphabets: `???` is `Pz8/` or `Pz8_`, `>>>` is `Pj4+` or `Pj4-`
    for (name, header) in [("???", "=?base64?Pz8/?="), ("???", "=?base64?Pz8_?="), (">>>", "=?base64?Pj4-?=")] {
        let mut h = ok("tools/call");
        h.push(("mcp-name", header));
        let (status, body) = rpc(&r, &h, modern(json!(10), "tools/call", json!({ "name": name }))).await;
        assert_eq!((status, body["error"]["code"].as_i64()), (200, Some(-32602)), "{header}: past the header check");
    }
    let (status, body) = rpc(&r, &ok("prompts/list"), modern(json!(8), "prompts/list", json!({}))).await;
    assert_eq!((status, body["error"]["code"].as_i64()), (404, Some(-32601)));
    let mut h = ok("tools/call");
    h.push(("mcp-name", "nope"));
    let (status, body) = rpc(&r, &h, modern(json!(9), "tools/call", json!({ "name": "nope" }))).await;
    assert_eq!((status, body["error"]["code"].as_i64()), (200, Some(-32602)));
    assert_eq!(body["error"]["message"], "unknown tool `nope`");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_list_and_call() {
    let url = fresh("mcp_tools");
    type Log = Arc<Mutex<Vec<(String, Json, &'static str, Option<String>)>>>;
    let log: Log = Default::default();
    let engine = |config: McpConfig| {
        let (url, log) = (url.clone(), log.clone());
        async move {
            let mut b = builder(&url).await;
            let users = b.model("users").unwrap();
            let posts = b.model("posts").unwrap();
            // every user shows id and email; only u1 its first name
            let rule = b.abilities.allow(users, vec!["read".into()]);
            b.abilities.set(
                rule,
                Rule::Static(Grant { columns: Some(vec!["id".into(), "email".into()]), ..Default::default() }),
            );
            let rule = b.abilities.allow(users, vec!["read".into()]);
            let (p, _) = filter::path(b.meta(), users, &["id"]).unwrap();
            b.abilities.set(
                rule,
                Rule::Static(Grant {
                    filter: Some(filter::compare(p, filter::Op::Eq, rumble::Value::String("u1".into()))),
                    ..Default::default()
                }),
            );
            b.abilities.allow(posts, vec!["read".into()]);
            // a field that fails for u2 only
            b.schema.objects[0].fields.push(rumble::CustomField {
                name: "badge".into(),
                output: rumble::Output::Type("String".into()),
                args: vec![],
                arg_descriptions: vec![],
                description: None,
                resolve: Arc::new(|p: rumble::ResolveParams| {
                    Box::pin(async move {
                        match p.parent.as_ref().and_then(|row| row["id"].as_str()) {
                            Some("u2") => Err(Error::new("no badge service")),
                            _ => Ok(json!("gold")),
                        }
                    })
                }),
                mcp: None,
            });
            b.http.mcp = Some(config);
            b.on_mcp_call = Some(Arc::new(move |call: rumble::McpCall, _: &Ctx| {
                log.lock().unwrap().push((call.tool, call.arguments, call.outcome, call.error));
            }));
            field(&mut b, Place::Mutation, "deletePost").arg("id", "ID!").returns("Boolean!").resolve(
                |r: Call| async move {
                    match r.args.0["id"].as_str() {
                        Some("p3") => Err(Error::forbidden("not yours")),
                        _ => Ok(true),
                    }
                },
            );
            field(&mut b, Place::Mutation, "publish")
                .arg("id", "ID!")
                .description("Publishes a post.")
                .returns("Boolean!")
                .resolve(|_: Call| async move { Ok(true) });
            b.finish().unwrap()
        }
    };
    let r = engine(McpConfig::default().mutations()).await;
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let tool =
        |name: &str| tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("{name}: {list}")).clone();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        vec!["deletePost", "post", "posts", "postsCount", "publish", "user", "users"],
        "no subscriptions"
    );
    assert_eq!(
        tool("deletePost")["annotations"],
        json!({ "readOnlyHint": false, "idempotentHint": false, "destructiveHint": true, "openWorldHint": false })
    );
    assert_eq!(tool("publish")["annotations"]["destructiveHint"], false);
    assert_eq!(tool("publish")["description"], "Publishes a post.");
    assert_eq!(tool("deletePost")["description"], "Runs the mutation `deletePost`, returning Boolean!.");
    assert_eq!(tool("postsCount")["description"], "Reads `postsCount`, returning Int!.");
    assert_eq!(tool("post")["inputSchema"]["required"], json!(["id"]));
    assert_eq!(tool("post")["inputSchema"]["properties"]["id"], json!({ "type": "string" }));
    assert!(tool("post")["inputSchema"].get("$defs").is_none());
    let posts = tool("posts")["inputSchema"].to_string();
    assert!(!posts.contains("#/components/") && posts.contains("#/$defs/"), "{posts}");
    assert_eq!(tool("posts")["annotations"]["readOnlyHint"], true);

    let call = |args: Json, name: &str| {
        let (r, req) = (r.clone(), tool_call(1, name, args));
        async move { rpc(&r, &[], req).await.1["result"].clone() }
    };
    let count = call(Json::Null, "postsCount").await;
    assert_eq!(
        count,
        json!({ "content": [{ "type": "text", "text": "3" }], "structuredContent": { "result": 3 }, "isError": false, "resultType": "complete" })
    );
    let wrong = call(json!([1]), "posts").await;
    assert_eq!(
        (wrong["isError"].as_bool(), &wrong["content"][0]["text"]),
        (Some(true), &json!("send the arguments as an object"))
    );
    let unknown = call(json!({ "nope": 1 }), "posts").await;
    assert_eq!(unknown["content"][0]["text"], "unknown argument `nope`");
    let missing = call(json!({}), "post").await;
    assert_eq!(missing["isError"], true, "a required argument is reported: {missing}");
    // what could not be read is said, next to what could
    let partial = call(json!({ "orderBy": { "id": "asc" } }), "users").await;
    assert_eq!(partial["isError"], false, "{partial}");
    let users = &partial["structuredContent"]["result"];
    assert_eq!((&users[0]["badge"], &users[1]["badge"]), (&json!("gold"), &Json::Null), "{partial}");
    // a masked column is just left empty
    assert_eq!((&users[0]["firstName"], &users[1]["firstName"]), (&json!("Ada"), &Json::Null));
    assert!(
        partial["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("\n\nSome fields could not be read: no badge service"),
        "{partial}"
    );
    let refused = call(json!({ "id": "p3" }), "deletePost").await;
    assert_eq!((refused["isError"].as_bool(), &refused["content"][0]["text"]), (Some(true), &json!("not yours")));
    assert_eq!(call(json!({ "id": "p1" }), "deletePost").await["structuredContent"]["result"], true);
    // relations in full for one level, then keys
    let post = call(json!({ "id": "p1" }), "post").await;
    let author = &post["structuredContent"]["result"]["author"];
    assert_eq!(author["email"], "ada@x", "{post}");
    assert!(author["posts"].as_array().unwrap().iter().all(|p| p.as_object().unwrap().keys().eq(["id"])), "{post}");
    let (status, body) = rpc(&r, &[], tool_call(9, "nope", json!({}))).await;
    assert_eq!((status, body["error"]["code"].as_i64()), (200, Some(-32602)));

    let log = std::mem::take(&mut *log.lock().unwrap());
    let outcomes: Vec<(&str, &str, Option<&str>)> =
        log.iter().map(|(t, _, o, e)| (t.as_str(), *o, e.as_deref())).collect();
    assert_eq!(
        outcomes,
        vec![
            ("postsCount", "done", None),
            ("posts", "failed", Some("send the arguments as an object")),
            ("posts", "failed", Some("unknown argument `nope`")),
            ("post", "failed", outcomes[3].2),
            ("users", "done", None),
            ("deletePost", "failed", Some("not yours")),
            ("deletePost", "done", None),
            ("post", "done", None),
        ],
        "unknown tools are not calls"
    );
    assert!(outcomes[3].2.is_some());
    assert_eq!(log[2].1, json!({ "nope": 1 }), "the arguments as sent");

    // queries only by default; keys only at depth 0
    let r = engine(McpConfig::default().relation_depth(0)).await;
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    assert!(!list.to_string().contains("deletePost"));
    let (_, res) = rpc(&r, &[], tool_call(1, "deletePost", json!({ "id": "p1" }))).await;
    assert_eq!(res["error"]["message"], "unknown tool `deletePost`");
    let (_, res) = rpc(&r, &[], tool_call(1, "post", json!({ "id": "p1" }))).await;
    assert_eq!(res["result"]["structuredContent"]["result"]["author"], json!({ "id": "u1" }));
}

/// Context failures over MCP: their status and a JSON-RPC error; the call
/// never runs.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_context_failures() {
    let mut b = open("mcp_ctx").await;
    b.http.mcp = Some(McpConfig::default());
    b.schema.errors.mask = true;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    b.on_mcp_call = Some(Arc::new(move |_, _| {
        calls2.fetch_add(1, Ordering::SeqCst);
    }));
    let r = b.finish().unwrap();
    let modern_headers =
        [("mcp-protocol-version", MODERN), ("mcp-method", "resources/read"), ("mcp-name", "rumble://post/p1")];
    for (error, status, message) in [
        (Error::unauthenticated("token expired"), 401, "token expired"),
        (Error::forbidden("not for agents"), 403, "not for agents"),
        (Error::internal("db down"), 500, "Unexpected error."),
    ] {
        for (headers, req) in [
            (&[][..], tool_call(1, "posts", json!({}))),
            (
                &[][..],
                json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": { "uri": "rumble://post/p1" } }),
            ),
            (&modern_headers[..], modern(json!(1), "resources/read", json!({ "uri": "rumble://post/p1" }))),
        ] {
            let res = r.handle(rpc_request("/mcp", headers, &req), refusing(error.clone())).await;
            assert_eq!(res.status, status, "{message}");
            assert_eq!(body(&res)["error"], json!({ "code": -32000, "message": message }));
            assert!(header(&res, "www-authenticate").is_none(), "no OAuth configured");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // methods that read nothing need no context
    let res = r
        .handle(
            rpc_request("/mcp", &[], &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
            refusing(Error::unauthenticated("no")),
        )
        .await;
    assert_eq!(res.status, 200);
}

/// Browser origins: only listed ones, never `*` (cookies go along).
#[tokio::test(flavor = "multi_thread")]
async fn mcp_origins_and_paths() {
    let mut b = open("mcp_origin").await;
    b.http.mcp = Some(McpConfig::default().path("/agents/").allowed_origins(["https://agent.example"]));
    b.http.cors = Some(Cors { origins: vec!["https://app.example".into(), "*".into()], ..Default::default() });
    let r = b.finish().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "postsCount" } });
    let at = |origin: Option<&str>, url: &str| {
        let h: Vec<(&str, &str)> = origin.map(|o| ("origin", o)).into_iter().collect();
        rpc_request(url, &h, &ping)
    };
    for origin in [None, Some("https://agent.example"), Some("https://app.example")] {
        let res = r.handle(at(origin, "/agents"), counted(&calls)).await;
        assert_eq!((res.status, &body(&res)["result"]["structuredContent"]["result"]), (200, &json!(3)), "{origin:?}");
    }
    let res = r.handle(at(Some("https://app.example"), "/agents"), anyone).await;
    assert_eq!(header(&res, "access-control-allow-origin"), Some("https://app.example"), "CORS headers as elsewhere");
    let res = r.handle(at(Some("https://agent.example"), "/agents"), anyone).await;
    assert_eq!(header(&res, "access-control-allow-origin"), Some("*"), "listed for MCP, `*` for CORS");
    assert_eq!(calls.swap(0, Ordering::SeqCst), 3);
    for origin in ["https://evil.example", "null", "https://agent.example.evil"] {
        let res = r.handle(at(Some(origin), "/agents"), counted(&calls)).await;
        assert_eq!(res.status, 403, "{origin}");
        assert_eq!(
            body(&res),
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32600, "message": "origin not allowed" } })
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // the path with or without a trailing slash, a query, or as a full URL
    for url in ["/agents/", "/agents?session=1", "https://api.example/agents"] {
        assert_eq!(send(&r, at(None, url)).await.status, 200, "{url}");
    }
    let res = send(&r, at(None, "/mcp")).await;
    assert!(body(&res).get("jsonrpc").is_none(), "not the MCP endpoint: {}", text(&res));
    let res = send(&r, at(None, "/agents/x")).await;
    assert!(body(&res).get("jsonrpc").is_none());
    // preflights are answered as CORS says
    let res = send(&r, request("OPTIONS", "/agents", &[("origin", "https://app.example")], "")).await;
    assert_eq!((res.status, header(&res, "access-control-allow-origin")), (204, Some("https://app.example")));
    assert!(header(&res, "access-control-allow-methods").is_some());
}

/// OAuth: the protected resource metadata, and challenges that point at it.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_oauth_metadata_and_challenges() {
    let url = fresh("mcp_oauth");
    let engine = |oauth: McpOAuth| {
        let url = url.clone();
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.http.mcp = Some(McpConfig { oauth: Some(oauth), path: "/tools/mcp".into(), ..Default::default() });
            b.finish().unwrap()
        }
    };
    let oauth = McpOAuth {
        resource: "https://app.example.org/tools/mcp/".into(),
        authorization_servers: vec!["https://auth.example.org".into()],
        scopes_supported: vec!["posts:read".into()],
        resource_name: Some("Shop".into()),
    };
    assert_eq!(oauth.metadata_path(), "/.well-known/oauth-protected-resource/tools/mcp");
    let r = engine(oauth).await;
    let challenge =
        r#"Bearer resource_metadata="https://app.example.org/.well-known/oauth-protected-resource/tools/mcp""#;
    for url in
        ["/.well-known/oauth-protected-resource/tools/mcp", "/.well-known/oauth-protected-resource/tools/mcp/?x=1"]
    {
        let res = send(&r, request("GET", url, &[("origin", "https://anywhere.example")], "")).await;
        assert_eq!(res.status, 200, "{url}");
        assert_eq!(
            body(&res),
            json!({
                "resource": "https://app.example.org/tools/mcp/",
                "authorization_servers": ["https://auth.example.org"],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["posts:read"],
                "resource_name": "Shop",
            })
        );
        assert_eq!(header(&res, "cache-control"), Some("max-age=3600"));
        assert_eq!(header(&res, "access-control-allow-origin"), Some("*"));
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "postsCount" } });
    for auth in [None, Some("Basic dTpw"), Some("Bearer "), Some("Bearer")] {
        let h: Vec<(&str, &str)> = auth.map(|a| ("authorization", a)).into_iter().collect();
        let res = r.handle(rpc_request("/tools/mcp", &h, &list), counted(&calls)).await;
        assert_eq!(res.status, 401, "{auth:?}");
        assert_eq!(header(&res, "www-authenticate"), Some(challenge));
        assert_eq!(body(&res), json!({ "error": "sign in first" }));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no context without a token");
    for auth in ["Bearer t", "bearer t", "BEARER t"] {
        let res = r.handle(rpc_request("/tools/mcp", &[("authorization", auth)], &list), counted(&calls)).await;
        assert_eq!((res.status, header(&res, "www-authenticate")), (200, None), "{auth}");
    }
    // a token the context refuses: sign in again
    let bearer = [("authorization", "Bearer old")];
    let res = r.handle(rpc_request("/tools/mcp", &bearer, &list), refusing(Error::unauthenticated("expired"))).await;
    assert_eq!((res.status, header(&res, "www-authenticate")), (401, Some(challenge)));
    assert_eq!(body(&res)["error"], json!({ "code": -32000, "message": "expired" }));
    let res = r.handle(rpc_request("/tools/mcp", &bearer, &list), refusing(Error::forbidden("no"))).await;
    assert_eq!((res.status, header(&res, "www-authenticate")), (403, None));
    // the metadata is for GET only; other paths are not protected
    let res = send(&r, post("/.well-known/oauth-protected-resource/tools/mcp", "{}")).await;
    assert!(body(&res).get("authorization_servers").is_none(), "{}", text(&res));
    let res = send(&r, post("/graphql", r#"{"query":"{ postsCount }"}"#)).await;
    assert_eq!(res.status, 200);

    // a resource at the root of its host; no optional fields
    let r = engine(McpOAuth {
        resource: "https://app.example.org".into(),
        authorization_servers: vec!["https://auth.example.org".into()],
        ..Default::default()
    })
    .await;
    let res = send(&r, request("GET", "/.well-known/oauth-protected-resource", &[], "")).await;
    let meta = body(&res);
    assert_eq!(res.status, 200);
    assert!(meta.get("scopes_supported").is_none() && meta.get("resource_name").is_none(), "{meta}");
    let res = send(&r, rpc_request("/tools/mcp", &[], &list)).await;
    assert_eq!(
        header(&res, "www-authenticate"),
        Some(r#"Bearer resource_metadata="https://app.example.org/.well-known/oauth-protected-resource""#)
    );
    // a bare path
    let r = engine(McpOAuth { resource: "/tools/mcp".into(), ..Default::default() }).await;
    let res = send(&r, rpc_request("/tools/mcp", &[], &list)).await;
    assert_eq!(
        header(&res, "www-authenticate"),
        Some(r#"Bearer resource_metadata="/.well-known/oauth-protected-resource/tools/mcp""#)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_resources_read() {
    let url = fresh("mcp_resources");
    let engine = |hide_posts: bool| {
        let url = url.clone();
        async move {
            let mut b = builder(&url).await;
            let users = b.model("users").unwrap();
            let posts = b.model("posts").unwrap();
            b.abilities.allow(users, vec!["read".into()]);
            // only published posts
            let rule = b.abilities.allow(posts, vec!["read".into()]);
            let (p, _) = filter::path(b.meta(), posts, &["published"]).unwrap();
            b.abilities.set(
                rule,
                Rule::Static(Grant {
                    filter: Some(filter::compare(p, filter::Op::Eq, rumble::Value::Bool(true))),
                    ..Default::default()
                }),
            );
            if hide_posts {
                b.abilities.hide_from_ai(posts, None);
            }
            b.http.mcp = Some(McpConfig::default());
            b.finish().unwrap()
        }
    };
    let read = |id: i64, uri: &str| json!({ "jsonrpc": "2.0", "id": id, "method": "resources/read", "params": { "uri": uri } });
    let r = engine(false).await;
    let (status, res) = rpc(&r, &[], read(1, "rumble://post/p1")).await;
    assert_eq!(status, 200);
    let result = &res["result"];
    assert_eq!((result["ttlMs"].as_i64(), result["cacheScope"].as_str()), (Some(0), Some("private")));
    let content = &result["contents"][0];
    assert_eq!(
        (content["uri"].as_str(), content["mimeType"].as_str()),
        (Some("rumble://post/p1"), Some("application/json"))
    );
    let row: Json = serde_json::from_str(content["text"].as_str().unwrap()).unwrap();
    assert_eq!((row["title"].as_str(), row["author"]["email"].as_str()), (Some("A1"), Some("ada@x")), "{row}");
    let (_, res) = rpc(&r, &[], read(2, "rumble://post/p%33")).await;
    assert_eq!(
        serde_json::from_str::<Json>(res["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()["title"],
        "B1"
    );
    for uri in [
        "rumble://post/p2", // not published: the caller may not see it
        "rumble://post/nope",
        "rumble://post/p1/extra",
        "rumble://post",
        "rumble://posts/p1",
        "http://post/p1",
        "",
    ] {
        let (status, res) = rpc(&r, &[], read(3, uri)).await;
        assert_eq!(status, 200, "{uri}");
        assert_eq!(res["error"], json!({ "code": -32602, "message": format!("Resource not found: {uri}") }), "{uri}");
    }

    // a model hidden from AI is no resource and no tool
    let r = engine(true).await;
    let (_, res) = rpc(&r, &[], read(4, "rumble://post/p1")).await;
    assert_eq!(res["error"]["code"], -32602);
    let (_, templates) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/templates/list" })).await;
    assert_eq!(templates["result"]["resourceTemplates"].as_array().unwrap().len(), 1, "{templates}");
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" })).await;
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"posts") && !names.contains(&"post"), "{names:?}");
    let (_, user) = rpc(&r, &[], read(7, "rumble://user/u1")).await;
    let row: Json = serde_json::from_str(user["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert!(row.get("posts").is_none(), "hidden relations are left out: {row}");
}

// BUG: src/mcp.rs:385-391 (`tool_routes`) leaves out only tools whose return type is
// hidden from AI, so the `postsCount` tool of a model hidden with `hide_from_ai` is still
// offered to agents (it answers 0), though the module docs say tools of hidden models are left out.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "count tools of hidden models")]
async fn bug_count_tool_of_a_model_hidden_from_ai_is_offered() {
    let mut b = open("mcp_hidden_count").await;
    let posts = b.model("posts").unwrap();
    b.abilities.hide_from_ai(posts, None);
    b.http.mcp = Some(McpConfig::default());
    let r = b.finish().unwrap();
    let (_, list) = rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    // no data leaks: agents count nothing
    let (_, count) = rpc(&r, &[], tool_call(2, "postsCount", json!({}))).await;
    assert_eq!(count["result"]["structuredContent"]["result"], 0);
    assert!(!names.contains(&"postsCount"), "count tools of hidden models are offered: {names:?}");
}

/// `subscriptions/listen` streams updates of the resources it follows.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_listens_to_resources() {
    let mut b = open("mcp_listen").await;
    b.http.mcp = Some(McpConfig::default());
    b.subscription_debounce = Some(Duration::from_millis(10));
    let r = b.finish().unwrap();
    let headers = [("mcp-protocol-version", MODERN), ("mcp-method", "subscriptions/listen")];
    let listen = |uris: Json| {
        modern(json!("sub-1"), "subscriptions/listen", json!({ "notifications": { "resourceSubscriptions": uris } }))
    };

    let res = send(
        &r,
        rpc_request("/mcp", &headers, &listen(json!(["rumble://post/p1", "rumble://nope/1", 5, "rumble://user/u2"]))),
    )
    .await;
    assert_eq!((res.status, header(&res, "content-type")), (200, Some("text/event-stream; charset=utf-8")));
    assert_eq!(header(&res, "cache-control"), Some("no-cache"));
    let mut events = stream(res);
    let event = |c: String| -> Json {
        serde_json::from_str(c.strip_prefix("data: ").unwrap().strip_suffix("\n\n").unwrap()).unwrap()
    };
    let tag = json!({ "io.modelcontextprotocol/subscriptionId": "sub-1" });
    assert_eq!(
        event(chunk(&mut events).await.unwrap()),
        json!({ "jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
            "params": { "notifications": { "resourceSubscriptions": ["rumble://post/p1", "rumble://user/u2"] }, "_meta": tag } })
    );
    // the subscriptions start with the stream: nothing to say yet
    assert!(tokio::time::timeout(Duration::from_millis(300), events.next()).await.is_err());
    r.raw("update posts set title = 'A1 new' where id = 'p1'").await.unwrap();
    r.changed("posts");
    assert_eq!(
        event(chunk(&mut events).await.unwrap()),
        json!({ "jsonrpc": "2.0", "method": "notifications/resources/updated", "params": { "uri": "rumble://post/p1", "_meta": tag } })
    );
    r.raw("update users set first_name = 'Bobby' where id = 'u2'").await.unwrap();
    r.changed("users");
    assert_eq!(event(chunk(&mut events).await.unwrap())["params"]["uri"], "rumble://user/u2");
    let quiet = tokio::time::timeout(Duration::from_millis(300), events.next()).await;
    assert!(quiet.is_err(), "nothing changed: {quiet:?}");
    drop(events);

    // nothing to follow: acknowledged, then closed
    let res = send(&r, rpc_request("/mcp", &headers, &listen(json!([])))).await;
    let mut events = stream(res);
    assert_eq!(event(chunk(&mut events).await.unwrap())["params"]["notifications"]["resourceSubscriptions"], json!([]));
    assert_eq!(
        event(chunk(&mut events).await.unwrap()),
        json!({ "jsonrpc": "2.0", "id": "sub-1", "result": { "resultType": "complete", "_meta": tag } })
    );
    assert!(chunk(&mut events).await.is_none());

    let many: Vec<String> = (0..101).map(|i| format!("rumble://post/p{i}")).collect();
    let res = send(&r, rpc_request("/mcp", &headers, &listen(json!(many)))).await;
    assert_eq!(res.status, 400);
    assert_eq!(body(&res)["error"]["code"], -32602);
    let res = r
        .handle(
            rpc_request("/mcp", &headers, &listen(json!(["rumble://post/p1"]))),
            refusing(Error::unauthenticated("who")),
        )
        .await;
    assert_eq!((res.status, body(&res)["error"]["code"].as_i64()), (401, Some(-32000)));
    // older protocols have no listen
    let (status, res) =
        rpc(&r, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen", "params": {} })).await;
    assert_eq!((status, res["error"]["code"].as_i64()), (200, Some(-32601)));
}

/// A confirmation token expires 10 minutes after its preview, by the
/// engine's clock.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_confirmations_expire() {
    static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000_000);
    let mut b = open("mcp_expiry").await;
    b.http.mcp = Some(McpConfig::default());
    b.clock = Some(Arc::new(|| NOW.load(Ordering::SeqCst) as f64));
    field(&mut b, Place::Mutation, "notify")
        .arg("id", "ID!")
        .returns("Boolean!")
        .mcp(true)
        .resolve(|_: Call| async { Ok(true) });
    let r = b.finish().unwrap();
    let (_, preview) = rpc(&r, &[], tool_call(1, "notify", json!({ "id": "u4" }))).await;
    let token = preview["result"]["structuredContent"]["confirm"].as_str().unwrap().to_string();
    NOW.fetch_add(11 * 60 * 1000, Ordering::SeqCst);
    let (_, late) = rpc(&r, &[], tool_call(2, "notify", json!({ "id": "u4", "confirm": token }))).await;
    assert_eq!(late["result"]["isError"], true, "{late}");
    assert!(late["result"]["content"][0]["text"].as_str().unwrap().contains("10 minutes"), "{late}");
}

/// Confirmation tokens: signed with a shared secret they confirm on every
/// instance; with an instance's own secret, only there.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_confirmations_across_instances() {
    let url = fresh("mcp_confirm");
    let sent: Arc<Mutex<Vec<String>>> = Default::default();
    let engine = |secret: Option<&'static str>, clock: bool| {
        let (url, sent) = (url.clone(), sent.clone());
        async move {
            let mut b = builder(&url).await;
            read_all(&mut b);
            b.http.mcp = Some(McpConfig { confirm_secret: secret.map(Into::into), ..Default::default() });
            if !clock {
                b.clock = None;
            }
            let sent2 = sent.clone();
            field(&mut b, Place::Mutation, "invite")
                .arg("email", "String!")
                .arg("tags", "[String!]")
                .arg("meta", "JSON")
                .returns("Boolean!")
                .mcp(true)
                .resolve(move |r: Call| {
                    let sent = sent2.clone();
                    async move {
                        sent.lock().unwrap().push(r.args.0["email"].as_str().unwrap().to_string());
                        Ok(true)
                    }
                });
            field(&mut b, Place::Mutation, "mark").returns("Boolean!").mcp(false).resolve(|_: Call| async { Ok(true) });
            b.finish().unwrap()
        }
    };
    let call = |r: &Engine, args: Json| {
        let (r, req) = (r.clone(), tool_call(1, "invite", args));
        async move { rpc(&r, &[], req).await.1["result"].clone() }
    };
    let a = engine(Some("shared"), true).await;
    let b = engine(Some("shared"), true).await;
    let c = engine(None, true).await;

    let (_, list) = rpc(&a, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let invite = tools.iter().find(|t| t["name"] == "invite").unwrap();
    assert_eq!(invite["inputSchema"]["properties"]["confirm"]["type"], "string");
    assert_eq!(invite["inputSchema"]["required"], json!(["email"]), "confirm is optional");
    assert_eq!(invite["annotations"]["destructiveHint"], true);
    let mark = tools.iter().find(|t| t["name"] == "mark").unwrap();
    assert!(mark["inputSchema"]["properties"].get("confirm").is_none());
    assert_eq!(mark["annotations"]["destructiveHint"], false);
    // a plain tool runs at once
    let (_, marked) = rpc(&a, &[], tool_call(1, "mark", json!({}))).await;
    assert_eq!(marked["result"]["structuredContent"]["result"], true);

    let preview = call(&a, json!({ "email": "x@y" })).await;
    let structured = &preview["structuredContent"];
    assert_eq!((structured["preview"].as_bool(), structured["tool"].as_str()), (Some(true), Some("invite")));
    assert_eq!(structured["arguments"], json!({ "email": "x@y" }));
    let token = structured["confirm"].as_str().unwrap().to_string();
    assert!(preview["content"][0]["text"].as_str().unwrap().contains(&token));
    assert_eq!(token.split('.').count(), 3, "{token}");
    // another instance with its own secret can't confirm it
    let other = call(&c, json!({ "email": "x@y", "confirm": token })).await;
    assert_eq!(other["isError"], true, "{other}");
    for forged in ["", "x", "1.2", "soon.n.mac", &format!("{token}0")] {
        let res = call(&a, json!({ "email": "x@y", "confirm": forged })).await;
        assert_eq!(res["isError"], true, "{forged}");
    }
    let res = call(&a, json!({ "email": "x@y", "confirm": token, "extra": 1 })).await;
    assert_eq!(res["isError"], true, "different arguments: {res}");
    assert!(sent.lock().unwrap().is_empty());
    // the same secret: confirmed on another instance
    let done = call(&b, json!({ "confirm": token, "email": "x@y" })).await;
    assert_eq!(done["structuredContent"]["result"], true, "{done}");
    assert_eq!(*sent.lock().unwrap(), vec!["x@y".to_string()]);
    let again = call(&b, json!({ "email": "x@y", "confirm": token })).await;
    assert!(again["content"][0]["text"].as_str().unwrap().contains("used already"), "{again}");

    // a token with an unknown argument is used and given back
    let preview = call(&a, json!({ "email": "z@y", "nope": 1 })).await;
    let token = preview["structuredContent"]["confirm"].as_str().unwrap().to_string();
    for _ in 0..2 {
        let res = call(&a, json!({ "email": "z@y", "nope": 1, "confirm": token })).await;
        assert_eq!(res["content"][0]["text"], "unknown argument `nope`", "{res}");
    }

    // without a clock tokens don't expire, and still work once
    let d = engine(None, false).await;
    let preview = call(&d, json!({ "email": "n@c" })).await;
    let token = preview["structuredContent"]["confirm"].as_str().unwrap().to_string();
    assert!(token.starts_with("600000."), "expires 10 minutes after 0: {token}");
    assert_eq!(call(&d, json!({ "email": "n@c", "confirm": token })).await["structuredContent"]["result"], true);
    assert_eq!(call(&d, json!({ "email": "n@c", "confirm": token })).await["isError"], true);

    // tokens sign the arguments whatever their key order, but lists in order
    let preview = call(&a, json!({ "email": "l@c", "tags": ["a", "b"], "meta": { "x": 1, "y": [true, null] } })).await;
    let token = preview["structuredContent"]["confirm"].as_str().unwrap().to_string();
    let reordered = call(
        &a,
        json!({ "tags": ["b", "a"], "meta": { "y": [true, null], "x": 1 }, "email": "l@c", "confirm": token }),
    )
    .await;
    assert!(reordered["content"][0]["text"].as_str().unwrap().contains("needs the confirmation token"), "{reordered}");
    let same = call(
        &a,
        json!({ "meta": { "y": [true, null], "x": 1 }, "tags": ["a", "b"], "confirm": token, "email": "l@c" }),
    )
    .await;
    assert_eq!(same["structuredContent"]["result"], true, "{same}");
}

// ---------------------------------------------------------------------------
// WebSocket (graphql-transport-ws)

type Socket = (futures_channel::mpsc::UnboundedSender<String>, BoxStream<'static, WsOutput>);

fn socket(r: &Engine) -> Socket {
    let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
    let out = r.websocket(rx, |payload: Json| async move {
        if payload["token"] == "no" { Err(Error::new("no")) } else { Ok(Arc::new(()) as Ctx) }
    });
    (tx, out)
}

async fn next_ws(out: &mut BoxStream<'static, WsOutput>) -> Option<WsOutput> {
    tokio::time::timeout(Duration::from_secs(2), out.next()).await.expect("a message within 2s")
}

async fn next_json(out: &mut BoxStream<'static, WsOutput>) -> Json {
    match next_ws(out).await {
        Some(WsOutput::Text(t)) => serde_json::from_str(&t).unwrap(),
        other => panic!("{other:?}"),
    }
}

/// Sends `message` on a fresh, acknowledged socket and expects it closed.
async fn closes_with(r: &Engine, before: &[&str], message: &str, code: u16, reason: &str) {
    let (tx, mut out) = socket(r);
    for m in before {
        tx.unbounded_send(m.to_string()).unwrap();
    }
    tx.unbounded_send(message.to_string()).unwrap();
    loop {
        match next_ws(&mut out).await {
            Some(WsOutput::Text(_)) => continue,
            Some(WsOutput::Close(c, why)) => {
                assert_eq!((c, why.as_str()), (code, reason), "{message}");
                break;
            }
            None => panic!("ended without closing: {message}"),
        }
    }
    assert_eq!(next_ws(&mut out).await, None, "nothing after the close");
}

const INIT: &str = r#"{"type":"connection_init"}"#;

#[tokio::test(flavor = "multi_thread")]
async fn websocket_protocol_errors_close_the_socket() {
    let mut b = open("ws").await;
    b.schema.limits.max_body_bytes = Some(200);
    b.schema.limits.connection_init_timeout_ms = Some(100);
    let r = b.finish().unwrap();
    let sub = |id: &str| {
        format!(r#"{{"type":"subscribe","id":"{id}","payload":{{"query":"subscription {{ posts {{ id }} }}"}}}}"#)
    };

    closes_with(&r, &[], "{nope", 4400, "Invalid message received").await;
    closes_with(&r, &[INIT], r#"{"type":"hello"}"#, 4400, "Invalid message received").await;
    closes_with(&r, &[INIT], r#"{"id":"1"}"#, 4400, "Invalid message received").await;
    closes_with(&r, &[], &sub("1"), 4401, "Unauthorized").await;
    closes_with(&r, &[INIT], INIT, 4429, "Too many initialisation requests").await;
    closes_with(&r, &[r#"{"type":"connection_init","payload":{"token":"no"}}"#], INIT, 4403, "Forbidden").await;
    closes_with(
        &r,
        &[INIT],
        r#"{"type":"subscribe","payload":{"query":"{ postsCount }"}}"#,
        4400,
        "Invalid message received",
    )
    .await;
    closes_with(
        &r,
        &[INIT],
        r#"{"type":"subscribe","id":1,"payload":{"query":"{ postsCount }"}}"#,
        4400,
        "Invalid message received",
    )
    .await;
    closes_with(&r, &[INIT, &sub("1")], &sub("1"), 4409, "Subscriber for 1 already exists").await;
    let big = format!(r#"{{"type":"ping","payload":"{}"}}"#, "x".repeat(200));
    closes_with(&r, &[INIT], &big, 1009, "Message too big").await;
    // a close ends running subscriptions
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(r.active_subscriptions(), 0);

    // connection_init must come in time
    let (_tx, mut out) = socket(&r);
    assert_eq!(next_ws(&mut out).await, Some(WsOutput::Close(4408, "Connection initialisation timeout".into())));
    assert_eq!(next_ws(&mut out).await, None);
    let (tx, mut out) = socket(&r);
    tx.unbounded_send(r#"{"type":"ping"}"#.into()).unwrap();
    assert_eq!(next_json(&mut out).await, json!({ "type": "pong" }), "pings before init are fine");
    tx.unbounded_send(INIT.into()).unwrap();
    assert_eq!(next_json(&mut out).await, json!({ "type": "connection_ack" }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    // pongs and unknown completes are ignored; the socket lives on
    tx.unbounded_send(r#"{"type":"pong"}"#.into()).unwrap();
    tx.unbounded_send(r#"{"type":"complete","id":"nope"}"#.into()).unwrap();
    tx.unbounded_send(r#"{"type":"ping"}"#.into()).unwrap();
    assert_eq!(next_json(&mut out).await, json!({ "type": "pong" }));

    // a payload without a query is an operation that fails, not a broken message
    tx.unbounded_send(r#"{"type":"subscribe","id":"e","payload":{"nope":1}}"#.into()).unwrap();
    let error = next_json(&mut out).await;
    assert_eq!((error["type"].as_str(), error["id"].as_str()), (Some("error"), Some("e")), "{error}");
    assert!(error["payload"][0]["message"].is_string(), "{error}");
    tx.unbounded_send(r#"{"type":"ping"}"#.into()).unwrap();
    assert_eq!(next_json(&mut out).await, json!({ "type": "pong" }), "no `complete` after an error");

    // ids are free again once their operation completed
    for _ in 0..2 {
        tx.unbounded_send(r#"{"type":"subscribe","id":"q","payload":{"query":"{ postsCount }"}}"#.into()).unwrap();
        assert_eq!(
            next_json(&mut out).await,
            json!({ "type": "next", "id": "q", "payload": { "data": { "postsCount": 3 } } })
        );
        assert_eq!(next_json(&mut out).await, json!({ "type": "complete", "id": "q" }));
    }
    // a completed subscription sends nothing more; the id is free again
    tx.unbounded_send(sub("s")).unwrap();
    assert_eq!(next_json(&mut out).await["type"], "next");
    assert_eq!(r.active_subscriptions(), 1);
    tx.unbounded_send(r#"{"type":"complete","id":"s"}"#.into()).unwrap();
    r.changed("posts");
    assert!(tokio::time::timeout(Duration::from_millis(300), out.next()).await.is_err());
    tx.unbounded_send(sub("s")).unwrap();
    assert_eq!(next_json(&mut out).await["id"], "s");
    // the client going away ends everything
    drop(tx);
    assert_eq!(next_ws(&mut out).await, None);
    drop(out);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(r.active_subscriptions(), 0);

    // without an init timeout the socket waits
    let mut b = open("ws_no_timeout").await;
    b.schema.limits.connection_init_timeout_ms = None;
    let r = b.finish().unwrap();
    let (_tx, mut out) = socket(&r);
    assert!(tokio::time::timeout(Duration::from_millis(300), out.next()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_origins_and_protocol_header() {
    use rumble::ws::{PROTOCOL, accepts};
    assert_eq!(PROTOCOL, "graphql-transport-ws");
    assert!(accepts(Some("graphql-transport-ws")));
    assert!(accepts(Some("graphql-ws, graphql-transport-ws")));
    assert!(accepts(Some(" graphql-transport-ws ,x")));
    assert!(!accepts(Some("graphql-ws")));
    assert!(!accepts(Some("graphql-transport-wss")));
    assert!(!accepts(None));

    let mut b = open("ws_origin").await;
    b.http.cors = Some(Cors::origins(["https://app.example"]));
    let r = b.finish().unwrap();
    assert!(r.websocket_origin_allowed(None, None), "programs send no origin");
    assert!(r.websocket_origin_allowed(Some("https://api.example"), Some("api.example")));
    assert!(r.websocket_origin_allowed(Some("https://API.example"), Some("api.example")));
    assert!(r.websocket_origin_allowed(Some("http://localhost:3000"), Some("localhost:3000")));
    assert!(r.websocket_origin_allowed(Some("https://app.example"), None), "a CORS origin");
    assert!(!r.websocket_origin_allowed(Some("https://evil.example"), Some("api.example")));
    assert!(!r.websocket_origin_allowed(Some("https://evil.example"), None));
    assert!(!r.websocket_origin_allowed(Some("http://localhost:3001"), Some("localhost:3000")));
    assert!(!r.websocket_origin_allowed(Some("api.example"), Some("api.example")), "an origin has a scheme");
}

// ---------------------------------------------------------------------------
// tower and axum

/// The same database through the public API, with Toasty models.
mod typed {
    use super::*;

    #[derive(Debug, toasty::Model)]
    #[table = "users"]
    pub struct User {
        #[key]
        pub id: String,
        pub first_name: Option<String>,
        pub email: String,
        #[has_many(pair = author)]
        pub posts: toasty::Deferred<Vec<Post>>,
    }

    #[derive(Debug, toasty::Model)]
    #[table = "posts"]
    pub struct Post {
        #[key]
        pub id: String,
        pub title: Option<String>,
        pub published: bool,
        #[index]
        pub owner_id: Option<String>,
        #[belongs_to(key = owner_id, references = id)]
        pub author: toasty::Deferred<Option<User>>,
    }

    /// An instance on a fresh database where everyone reads everything.
    pub async fn instance<C, F, Fut>(
        name: &str,
        max_body_bytes: usize,
        mcp: Option<McpConfig>,
        context: F,
    ) -> rumble::Rumble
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
            .build()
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
    let r = typed::instance("tower", 256, Some(McpConfig::default()), move |head: rumble::RequestHead| {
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
    let frame = tokio::time::timeout(Duration::from_secs(2), body.frame()).await.unwrap().unwrap().unwrap();
    let data = frame.into_data().unwrap();
    assert!(data.starts_with(b"event: next\ndata: {\"data\":{\"posts\":"), "{data:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn axum_router_serves_http_and_websockets() {
    use futures_util::SinkExt;
    use http_body_util::BodyExt;
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
    use tower::ServiceExt;

    let r = typed::instance("axum", 512, None, |head: rumble::axum::RequestHead| async move {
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
