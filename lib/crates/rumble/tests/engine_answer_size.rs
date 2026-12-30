//! The bound on the size of an answer, `Limits::max_response_bytes`: on what
//! is read for it and on what it holds, however it is asked for. Against
//! Postgres: DATABASE_URL or the local dev database.

#[path = "engine/host.rs"]
mod host;

use std::sync::Arc;

use host::{Clock, Database, blog, data, execute, next, subscribe};
use rumble::engine::loader::ListArgs;
use rumble::engine::{
    Body, Builder, Ctx, CustomField, Engine, HttpRequest, McpConfig, Output, RESPONSE_TOO_LARGE, ResolveParams,
    RestConfig,
};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

/// The bound of these tests, in bytes.
const MOST: u64 = 10_000;

/// Three posts with titles of `bytes` each.
async fn open(name: &str, bytes: usize) -> (Database, Clock, Builder) {
    let db = Database::new(name, host::BLOG);
    db.sql(&format!("update posts set title = repeat('x', {bytes})"));
    let clock = Clock::default();
    let mut b = blog(PostgreSQL::new(&db.url).unwrap(), clock.runtime()).await;
    b.schema.limits.max_response_bytes = Some(MOST);
    b.http.rest = Some(RestConfig::default());
    b.http.mcp = Some(McpConfig::default());
    (db, clock, b)
}

/// A field of `Int!` that runs `resolve` and answers 1.
fn field<F>(name: &str, resolve: impl Fn(ResolveParams) -> F + Send + Sync + 'static) -> CustomField
where
    F: Future<Output = ()> + Send + 'static,
{
    CustomField {
        name: name.into(),
        output: Output::Type("Int!".into()),
        args: vec![],
        description: None,
        resolve: Arc::new(move |params: ResolveParams| {
            let done = resolve(params);
            Box::pin(async move {
                done.await;
                Ok(json!(1).into())
            })
        }),
        mcp: false,
    }
}

/// The message of an answer that is too large.
fn refused(answer: &Json) -> &str {
    let error = &answer["errors"][0];
    assert_eq!((&answer["data"], &error["extensions"]["code"]), (&Json::Null, &json!(RESPONSE_TOO_LARGE)), "{answer}");
    assert_eq!(answer["errors"].as_array().unwrap().len(), 1, "{answer}");
    error["message"].as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_and_relations_count_together() {
    let (db, _, b) = open("size_rows", 3000).await;
    let r = b.finish().unwrap();
    assert_eq!(data(&r, "{ posts { title } }").await["posts"].as_array().unwrap().len(), 3);
    assert_eq!(data(&r, "{ users { posts { title } } }").await["users"][0]["posts"].as_array().unwrap().len(), 2);

    // each is small enough, but not all of them
    let several = execute(&r, "{ a: posts { title } b: posts { title } }").await;
    assert!(refused(&several).contains("limits.maxResponseBytes"), "{several}");

    // read once, written twice
    refused(&execute(&r, "{ posts { a: title b: title } }").await);

    db.sql("update posts set title = repeat('x', 5000)");
    for query in ["{ posts { title } }", "{ users { posts { title } } }"] {
        refused(&execute(&r, query).await);
    }

    assert_eq!(data(&r, "{ posts(limit: 1) { title } }").await["posts"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_bound_any_size_goes() {
    let (_db, _, mut b) = open("size_any", 50_000).await;
    b.schema.limits.max_response_bytes = None;
    let r = b.finish().unwrap();
    assert_eq!(data(&r, "{ posts { title } }").await["posts"].as_array().unwrap().len(), 3);
}

/// An application filter between two tables needs a statement for each.
#[tokio::test(flavor = "multi_thread")]
async fn rows_read_level_by_level_count_as_well() {
    let (_db, _, mut b) = open("size_levels", 5000).await;
    let users = b.model("user").unwrap();
    b.abilities.app_filter(
        users,
        vec!["read".into()],
        Arc::new(|_, rows: rumble::engine::FilterRows| {
            let all = (0..rows.json().unwrap().len()).collect();
            Box::pin(async move { Ok(all) })
        }),
    );
    let r = b.finish().unwrap();
    refused(&execute(&r, "{ posts { owner { posts { title } } } }").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_host_reads_for_itself_does_not_count() {
    let (_db, _, mut b) = open("size_host", 50_000).await;
    let posts = b.model("post").unwrap();
    b.schema.query_fields.push(field("look", move |params| async move {
        let rows = params.session.read(posts, ListArgs::default(), None).await.unwrap();
        assert_eq!(rows.len(), 3);
    }));

    let r = b.finish().unwrap();
    assert_eq!(data(&r, "{ look }").await, json!({ "look": 1 }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutation_says_that_its_write_stays() {
    let (_db, _, mut b) = open("size_mutation", 1).await;
    let mut long = field("long", |_| async {});
    long.output = Output::Type("String!".into());
    long.resolve = Arc::new(|_: ResolveParams| Box::pin(async { Ok(json!("x".repeat(20_000)).into()) }));
    b.schema.query_fields.push(long.clone());
    b.schema.mutation_fields.push(long);
    let r = b.finish().unwrap();
    assert!(refused(&execute(&r, "mutation { long }").await).ends_with("What the mutation wrote is saved."));
    assert!(!refused(&execute(&r, "{ long }").await).contains("saved"));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_result_of_a_subscription_counts_for_itself() {
    let (db, clock, b) = open("size_subscription", 3000).await;
    let r = b.finish().unwrap();
    let mut results = subscribe(&r, "subscription { posts(orderBy: { id: asc }) { id title } }");
    let changed = async |sql: &str| {
        db.sql(sql);
        r.changed("posts");
        clock.sleeping(std::time::Duration::from_millis(100)).await;
        clock.advance(std::time::Duration::from_millis(100));
    };

    assert!(next(&mut results).await.unwrap()["data"]["posts"].is_array());
    for title in ["a", "b", "c"] {
        changed(&format!("update posts set title = '{title}' || repeat('x', 2999)")).await;
        let result = next(&mut results).await.unwrap();
        assert!(result["data"]["posts"][0]["title"].as_str().unwrap().starts_with(title), "{result}");
    }

    changed("update posts set title = repeat('x', 5000)").await;
    refused(&next(&mut results).await.unwrap());
}

async fn call(r: &Engine, method: &str, url: &str, body: Json) -> (u16, String) {
    let request = HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: ["content-type", "accept"].map(|name| (name.into(), "application/json".into())).into(),
        body: body.to_string().into(),
    };

    let response = r.handle(request, |_: &HttpRequest| std::future::ready(Ok(Arc::new(()) as Ctx))).await;
    match response.body {
        Body::Bytes(bytes) => (response.status, String::from_utf8(bytes).unwrap()),
        Body::Stream(_) => panic!("expected an answer in one piece"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_holds_on_every_transport() {
    let (_db, _, b) = open("size_transports", 5000).await;
    let r = b.finish().unwrap();
    let tool = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "posts", "arguments": {} },
    });

    let requests = [
        ("POST", "/graphql", json!({ "query": "{ posts { title } }" }), 200),
        ("QUERY", "/api/posts", json!({}), 400),
        ("POST", "/mcp", tool, 200),
    ];
    for (method, url, body, status) in requests {
        let (answered, answer) = call(&r, method, url, body).await;
        assert_eq!(answered, status, "{url}: {answer}");
        assert!(answer.contains("limits.maxResponseBytes") && answer.len() < 1000, "{url}: {answer}");
    }
}
