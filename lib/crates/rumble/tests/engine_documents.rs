//! How documents are taken apart before they run: what clients may send, what
//! rumble's own transports may, and which errors a result carries. Against
//! Postgres: DATABASE_URL or the local dev database.

#[path = "engine/host.rs"]
mod host;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use host::{Clock, Database, blog, execute, next, session, subscribe};
use rumble::engine::pubsub::ChangeKind;
use rumble::engine::{
    Body, Builder, CustomField, Error, HttpRequest, Output, ResolveParams, RestConfig, SubscriptionDef,
};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

/// How long query subscriptions wait for more changes.
const DEBOUNCE: Duration = Duration::from_millis(100);

async fn open(name: &str) -> (Database, Builder) {
    let db = Database::new(name, host::BLOG);
    let b = blog(PostgreSQL::new(&db.url).unwrap(), Clock::default().runtime()).await;
    (db, b)
}

/// A field that answers with what `answer` does.
fn field(name: &str, output: &str, answer: impl Fn() -> Result<Json, Error> + Send + Sync + 'static) -> CustomField {
    CustomField {
        name: name.into(),
        output: Output::Type(output.into()),
        args: vec![],
        description: None,
        resolve: Arc::new(move |_: ResolveParams| {
            let answer = answer();
            Box::pin(async move { answer.map(Into::into) })
        }),
        mcp: false,
    }
}

/// A subscription field that sends these rows of posts.
fn posts(name: &str, events: &[&str]) -> SubscriptionDef {
    let events: Vec<_> = events.iter().map(|id| json!(id)).collect();
    SubscriptionDef {
        name: name.into(),
        output: Output::Type("String!".into()),
        args: vec![],
        description: None,
        subscribe: Arc::new(move |_: ResolveParams| stream::iter(events.clone()).map(|event| Ok(event.into())).boxed()),
    }
}

/// A field of posts that fails.
fn broken(b: &mut Builder, output: &str) {
    let post = b.model("post").unwrap();
    let object = b.schema.objects.iter_mut().find(|o| o.model == post).unwrap();
    object.fields.push(field("broken", output, || Err(Error::forbidden("not this one"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutation_field_written_twice_runs_once() {
    let (_db, mut b) = open("doc_twice").await;
    let runs = Arc::new(AtomicUsize::new(0));
    let count = runs.clone();
    b.schema.mutation_fields.push(field("add", "Int!", move || Ok(json!(count.fetch_add(1, Ordering::SeqCst)))));
    let r = b.finish().unwrap();

    assert_eq!(execute(&r, "mutation { add add ...{ add } }").await, json!({ "data": { "add": 0 } }));
    assert_eq!(execute(&r, "mutation { add again: add }").await, json!({ "data": { "add": 1, "again": 2 } }));
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fragment_may_hold_the_root_of_a_subscription() {
    let (_db, b) = open("doc_root_fragment").await;
    let r = b.finish().unwrap();
    let query =
        "subscription { ...Root } fragment Root on Subscription { posts(where: { id: { eq: \"p1\" } }) { title } }";

    let mut results = subscribe(&r, query);
    assert_eq!(next(&mut results).await, Some(json!({ "data": { "posts": [{ "title": "A1" }] } })));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_limits_of_clients_leave_the_documents_of_rest_alone() {
    let (_db, mut b) = open("doc_rest").await;
    b.http.rest = Some(RestConfig::default());
    b.schema.limits.max_document_bytes = Some(40);
    b.schema.limits.max_complexity = Some(1);
    b.schema.limits.max_depth = Some(1);
    let r = b.finish().unwrap();

    let refused = execute(&r, "{ posts { id } }").await;
    assert!(refused["errors"][0]["message"].is_string(), "{refused}");

    let request =
        HttpRequest { method: "GET".into(), url: "http://localhost/api/posts".into(), ..HttpRequest::default() };
    let response = r.handle(request, |_| async { Ok(Arc::new(()) as rumble::engine::Ctx) }).await;
    assert_eq!(response.status, 200);
    let Body::Bytes(body) = response.body else { panic!("a stream") };
    assert_eq!(serde_json::from_slice::<Json>(&body).unwrap().as_array().map(Vec::len), Some(3));
}

/// Refused before anything runs, each with a message that says why.
#[tokio::test(flavor = "multi_thread")]
async fn documents_that_ask_for_too_much_or_two_things_at_once_are_refused() {
    let (_db, mut b) = open("doc_refused").await;
    b.schema.limits.max_directives = Some(1);
    let r = b.finish().unwrap();

    let skip = "@skip(if: false)";
    assert_eq!(execute(&r, &format!("{{ posts(limit: 1) {{ id {skip} }} }}")).await["errors"], Json::Null);

    let hint = "Use different aliases on the fields to fetch both if this was intentional.";
    let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
    for (query, message) in [
        (
            format!("{{ posts {{ id {skip} @include(if: true) }} }}"),
            "The number of directives on the field `id` cannot be greater than `1`".to_owned(),
        ),
        (
            "{ posts { ...a } } fragment a on Post { ...b } fragment b on Post { id ...a }".into(),
            "Cannot spread fragment \"a\"".into(),
        ),
        (
            "{ posts { id: title id } }".into(),
            format!("Fields \"id\" conflict because \"title\" and \"id\" are different fields. {hint}"),
        ),
        (
            "{ posts(limit: 1) { id } posts(limit: 2) { id } }".into(),
            format!("Fields \"limit\" conflict because they have differing arguments. {hint}"),
        ),
        (
            format!("query ($x: [Int] = {deep}) {{ posts {{ id }} }}"),
            "the document is nested deeper than 64 levels".into(),
        ),
    ] {
        let answer = execute(&r, &query).await;
        assert_eq!(answer["data"], Json::Null, "{query}");
        assert_eq!(answer["errors"][0]["message"], message, "{query}");
    }

    // a text that never ends
    let answer = execute(&r, "{ posts(where: { title: { eq: \"\"\"A1 } }) { id } }").await;
    assert!(answer["errors"][0]["message"].is_string() && answer["data"].is_null(), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schema_without_subscriptions_answers_queries_on_every_way() {
    let (_db, mut b) = open("doc_no_subscriptions").await;
    b.schema.queries.clear();
    b.schema.query_fields.push(field("one", "Int!", || Ok(json!(1))));
    let r = b.finish().unwrap();

    let mut results = subscribe(&r, "{ one }");
    assert_eq!(next(&mut results).await, Some(json!({ "data": { "one": 1 } })));
    assert_eq!(next(&mut results).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_result_of_a_subscription_has_its_own_errors() {
    let db = Database::new("doc_event_errors", host::BLOG);
    let clock = Clock::default();
    let mut b = blog(PostgreSQL::new(&db.url).unwrap(), clock.runtime()).await;
    // a group makes a first run of its own, whose time the test can't see
    b.multiplex_subscriptions = false;
    broken(&mut b, "String");
    let r = b.finish().unwrap();

    let mut results = subscribe(&r, "subscription { posts(where: { id: { eq: \"p1\" } }) { title broken } }");
    let first = next(&mut results).await.unwrap();
    assert_eq!(first["data"], json!({ "posts": [{ "title": "A1", "broken": null }] }));
    assert_eq!(first["errors"][0]["path"], json!(["posts", 0, "broken"]));

    for title in ["first", "second"] {
        db.sql(&format!("update posts set title = '{title}' where id = 'p1'"));
        r.changed_rows("posts", ChangeKind::Update, ["p1"]);
        clock.sleeping(DEBOUNCE).await;
        clock.advance(DEBOUNCE);
        let result = next(&mut results).await.unwrap();
        assert_eq!(result["data"]["posts"][0]["title"], title);
        assert_eq!(result["errors"].as_array().map(Vec::len), Some(1), "{result}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_events_of_an_own_subscription_all_arrive() {
    let (_db, mut b) = open("doc_equal_events").await;
    b.schema.subscription_fields.push(posts("knocks", &["knock", "knock", "knock"]));
    let r = b.finish().unwrap();

    let all: Vec<_> = r.execute_stream(session(&r), "subscription { knocks }").collect().await;
    assert_eq!(all.len(), 3);
}

/// A row keeps its other fields when one that may be null fails, also in a
/// list without nulls.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_field_leaves_the_rest_of_its_row() {
    let (_db, mut b) = open("doc_failed_field").await;
    broken(&mut b, "String");
    let r = b.finish().unwrap();

    let answer = execute(&r, "{ users(orderBy: { id: asc }) { posts(limit: 1) { broken } } }").await;
    let row = json!({ "posts": [{ "broken": null }] });
    assert_eq!(answer["data"], json!({ "users": [row, row] }), "{answer}");
    assert_eq!(answer["errors"].as_array().map(Vec::len), Some(2), "{answer}");
}
