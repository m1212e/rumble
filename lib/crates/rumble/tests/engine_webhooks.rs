//! Subscriptions delivered to webhooks: what starts and stops them, where they
//! may go, and what a target gets, over time and at the end. On a clock the test
//! moves by hand, against Postgres: DATABASE_URL or the local dev database.

#[path = "engine/host.rs"]
mod host;

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures_util::{StreamExt, stream};
use host::{Clock, Database, blog, eventually, next};
use rumble::engine::pubsub::{Deliver, Listening, PubSubBackend};
use rumble::engine::{
    Body, Builder, Ctx, Engine, Error, HttpRequest, HttpResponse, Output, ResolveParams, RestConfig, SubscriptionDef,
    WebhookConfig,
};
use serde_json::{Value as Json, json};
use standardwebhooks::{HEADER_WEBHOOK_CHALLENGE, HEADER_WEBHOOK_CHALLENGE_RESPONSE, Webhook};
use toasty_driver_postgresql::PostgreSQL;
use tokio::sync::mpsc;

const fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// What a target got.
struct Hit {
    url: String,
    body: String,
    headers: http::HeaderMap,
}

impl Hit {
    fn message(&self) -> Json {
        serde_json::from_str(&self.body).unwrap()
    }

    fn header(&self, name: &str) -> &str {
        self.headers[name].to_str().unwrap()
    }

    /// The code of a last message; `null` when nothing went wrong.
    fn end(&self) -> Json {
        let message = self.message();
        assert_eq!(message["action"], "complete", "{message}");
        match message.get("errors") {
            Some(errors) => errors[0]["extensions"]["code"].clone(),
            None => Json::Null,
        }
    }
}

/// Every target, answering with a status the test sets.
struct Targets {
    hits: mpsc::UnboundedReceiver<Hit>,
    status: Arc<AtomicU16>,
}

impl Targets {
    fn new() -> (WebhookConfig, Self) {
        let (tx, hits) = mpsc::unbounded_channel();
        let status = Arc::new(AtomicU16::new(200));
        let answer = status.clone();
        let config = WebhookConfig::new(move |url, body, headers| {
            tx.send(Hit { url, body, headers }).unwrap();
            let status = answer.load(Ordering::SeqCst);
            async move { Ok(http::Response::builder().status(status).body(()).unwrap()) }
        });

        (config.any_target(), Self { hits, status })
    }

    fn answer(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    async fn next(&mut self) -> Hit {
        next(&mut self.hits).await.unwrap()
    }

    /// The next message, which has to be a result: its data.
    async fn data(&mut self) -> Json {
        let mut message = self.next().await.message();
        assert_eq!(message["action"], "next", "{message}");
        message["payload"]["data"].take()
    }

    async fn quiet(&mut self) {
        let late = tokio::time::timeout(Duration::from_millis(250), self.hits.recv()).await;
        assert!(late.is_err(), "{}", late.ok().flatten().unwrap().body);
    }
}

/// Users and posts, `config`'s webhooks and a subscription `count` that sends
/// `events` numbers and ends.
async fn open(name: &str, config: WebhookConfig, events: i32) -> (Database, Clock, Builder) {
    let db = Database::new(name, host::BLOG);
    let clock = Clock::default();
    let mut b = blog(PostgreSQL::new(&db.url).unwrap(), clock.runtime()).await;
    b.http.rest = Some(RestConfig::default().webhooks(config));
    b.schema.subscription_fields.push(SubscriptionDef {
        name: "count".into(),
        output: Output::Type("Int!".into()),
        args: vec![],
        description: None,
        subscribe: Arc::new(move |_: ResolveParams| stream::iter(1..=events).map(|n| Ok(json!(n).into())).boxed()),
    });

    (db, clock, b)
}

fn request(method: &str, url: &str, body: &str) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.into(),
    }
}

fn read(response: HttpResponse) -> (u16, Json) {
    match response.body {
        Body::Bytes(bytes) => (response.status, serde_json::from_slice(&bytes).unwrap()),
        Body::Stream(_) => panic!("expected an answer in one piece"),
    }
}

async fn call(r: &Engine, method: &str, url: &str, body: &str) -> (u16, Json) {
    let context = |_: &HttpRequest| std::future::ready(Ok(Arc::new(()) as Ctx));
    read(r.handle(request(method, url, body), context).await)
}

/// Starts a subscription; its id and secret.
async fn start(r: &Engine, body: Json) -> (String, String) {
    let (status, started) = call(r, "POST", "/api/webhook", &body.to_string()).await;
    assert_eq!(status, 200, "{started}");
    let text = |key: &str| started[key].as_str().unwrap().to_owned();
    (text("id"), text("secret"))
}

/// What is wrong with a body that starts none.
async fn refused(r: &Engine, body: Json) -> String {
    let (status, answer) = call(r, "POST", "/api/webhook", &body.to_string()).await;
    assert_eq!(status, 400, "{answer}");
    answer["errors"][0]["message"].as_str().unwrap().to_owned()
}

async fn stop(r: &Engine, id: &str) {
    assert_eq!(call(r, "DELETE", &format!("/api/webhook/{id}"), "").await, (200, json!({ "id": id })));
}

/// A caller's own secret.
fn secret_of(byte: u8) -> String {
    format!("whsec_{}", base64::engine::general_purpose::STANDARD.encode([byte; 32]))
}

const URL: &str = "https://hook.example/a";

fn count() -> Json {
    json!({ "subscription": "count", "url": URL })
}

fn user(id: &str) -> Json {
    json!({ "subscription": "user", "variables": { "id": id }, "url": URL })
}

// ---------------------------------------------------------------------------
// messages

#[tokio::test(flavor = "multi_thread")]
async fn a_target_gets_signed_results_and_the_end() {
    let (config, mut targets) = Targets::new();
    let (_db, _, b) = open("hook_messages", config, 2).await;
    let r = b.finish().unwrap();

    let mut body = count();
    body["verifier"] = json!("mine");
    let (id, secret) = start(&r, body).await;
    let expected = |action: &str| json!({ "kind": "subscription", "action": action, "id": id, "verifier": "mine" });

    let hits = [targets.next().await, targets.next().await, targets.next().await];
    for (hit, n) in hits.iter().zip([1, 2]) {
        let mut result = expected("next");
        result["payload"] = json!({ "data": { "count": n } });
        assert_eq!(hit.message(), result);
    }

    assert_eq!(hits[2].message(), expected("complete"));
    let receiver = Webhook::new(&secret).unwrap();
    for hit in &hits {
        assert_eq!(hit.url, URL);
        receiver.verify(hit.body.as_bytes(), &hit.headers).unwrap();
        assert_eq!(hit.header("content-type"), "application/json");
        assert_eq!(hit.header("subscription-protocol"), "callback/1.0");
    }

    assert_ne!(hits[0].header("webhook-id"), hits[1].header("webhook-id"));

    // it ended already, which is fine
    stop(&r, &id).await;
    targets.quiet().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_follows_its_rows_until_it_is_stopped() {
    let (config, mut targets) = Targets::new();
    let (db, clock, b) = open("hook_rows", config, 0).await;
    let r = b.finish().unwrap();

    let secret = secret_of(1);
    let mut body = user("u1");
    body["secret"] = json!(secret);
    let (id, answered) = start(&r, body).await;
    assert_eq!(answered, secret, "the caller's own");
    assert_eq!(targets.data().await["user"]["name"], "Ada");

    db.sql("update users set name = 'Grace' where id = 'u1'");
    r.changed("users");
    clock.sleeping(Duration::from_millis(100)).await;
    clock.advance(Duration::from_millis(100));
    assert_eq!(targets.data().await["user"]["name"], "Grace");

    stop(&r, &id).await;
    let last = targets.next().await;
    assert_eq!(last.end(), Json::Null);
    Webhook::new(&secret).unwrap().verify(last.body.as_bytes(), &last.headers).unwrap();

    db.sql("update users set name = 'Late' where id = 'u1'");
    r.changed("users");
    clock.advance(seconds(1));
    stop(&r, &id).await;
    targets.quiet().await;
}

/// A webhook outlives the request that started it, but not its caller's rights.
#[tokio::test(flavor = "multi_thread")]
async fn it_ends_when_the_caller_is_refused() {
    let (config, mut targets) = Targets::new();
    let (_db, clock, b) = open("hook_revoked", config, 0).await;
    let r = b.finish().unwrap();

    let revoked = Arc::new(AtomicBool::new(false));
    let is_revoked = revoked.clone();
    let context = move |_: &HttpRequest| {
        std::future::ready(match is_revoked.load(Ordering::SeqCst) {
            true => Err(Error::unauthenticated("token revoked")),
            false => Ok(Arc::new(()) as Ctx),
        })
    };

    let (status, _) = read(r.handle(request("POST", "/api/webhook", &user("u1").to_string()), context.clone()).await);
    assert_eq!(status, 200);
    targets.data().await;

    revoked.store(true, Ordering::SeqCst);
    r.changed("users");
    clock.sleeping(Duration::from_millis(100)).await;
    clock.advance(Duration::from_millis(100));

    let last = targets.next().await.message();
    assert_eq!(last["payload"]["errors"][0]["message"], "token revoked", "{last}");
    assert_eq!(targets.next().await.end(), "SUBSCRIPTION_FAILED");

    let (status, _) = read(r.handle(request("POST", "/api/webhook", &user("u1").to_string()), context).await);
    assert_eq!(status, 401, "and starts nothing");
    targets.quiet().await;
}

// ---------------------------------------------------------------------------
// tries

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_message_is_sent_again_after_growing_waits() {
    let (config, mut targets) = Targets::new();
    let (_db, clock, b) = open("hook_retries", config, 1).await;
    let r = b.finish().unwrap();

    targets.answer(503);
    start(&r, count()).await;
    let first = targets.next().await;
    for wait in [1, 5, 15, 30, 60].map(seconds) {
        clock.sleeping(wait).await;
        clock.advance(wait - Duration::from_millis(1));
        assert!(targets.hits.try_recv().is_err(), "too early");
        clock.advance(Duration::from_millis(1));

        let again = targets.next().await;
        assert_eq!((&again.body, again.header("webhook-id")), (&first.body, first.header("webhook-id")));
    }

    // the end is told once
    assert_eq!(targets.next().await.end(), "DELIVERY_FAILED");
    clock.advance(seconds(600));
    targets.quiet().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_back_in_time_gets_the_newest_result() {
    let (config, mut targets) = Targets::new();
    let (db, clock, b) = open("hook_newest", config, 0).await;
    let r = b.finish().unwrap();

    targets.answer(500);
    let (id, _) = start(&r, user("u1")).await;
    assert_eq!(targets.data().await["user"]["name"], "Ada");
    clock.sleeping(seconds(1)).await;

    for (runs, name) in ["Eve", "Grace"].into_iter().enumerate() {
        db.sql(&format!("update users set name = '{name}' where id = 'u1'"));
        r.changed("users");
        clock.sleeping(Duration::from_millis(100)).await;
        clock.advance(Duration::from_millis(100));
        eventually("the subscription ran", || clock.sleeps(Duration::from_millis(100)) == 0).await;
        // it has read the row once nothing holds the result back
        tokio::time::sleep(Duration::from_millis(100 + runs as u64)).await;
    }

    targets.answer(200);
    clock.advance(seconds(1));
    assert_eq!(targets.data().await["user"]["name"], "Ada", "the same message again");
    assert_eq!(targets.data().await["user"]["name"], "Grace");

    // stopping ends the tries, too
    targets.answer(500);
    r.changed("users");
    stop(&r, &id).await;
    assert_eq!(targets.next().await.end(), Json::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_can_end_it() {
    let (config, mut targets) = Targets::new();
    let (_db, clock, b) = open("hook_gone", config.max_active(1), 3).await;
    let r = b.finish().unwrap();

    for status in [404, 410] {
        targets.answer(status);
        start(&r, count()).await;
        targets.data().await;
        targets.quiet().await;
        assert_eq!(clock.sleeps(seconds(1)), 0, "not tried again");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn events_of_the_host_wait_up_to_a_bound() {
    let (config, mut targets) = Targets::new();
    let (_db, clock, b) = open("hook_flood", config.retry_waits([seconds(9)]), 100).await;
    let r = b.finish().unwrap();
    targets.answer(500);
    start(&r, count()).await;
    assert_eq!(targets.data().await["count"], 1);
    clock.sleeping(seconds(9)).await;
    targets.answer(200);
    clock.advance(seconds(9));
    for n in 1..=100 {
        assert_eq!(targets.data().await["count"], n, "each event, in order");
    }

    assert_eq!(targets.next().await.end(), Json::Null);

    let (config, mut targets) = Targets::new();
    let (_db, _, b) = open("hook_flooded", config, 1000).await;
    let r = b.finish().unwrap();
    start(&r, count()).await;
    let mut last = targets.next().await;
    while last.message()["action"] == "next" {
        last = targets.next().await;
    }

    assert_eq!(last.end(), "TOO_MANY_EVENTS");
}

// ---------------------------------------------------------------------------
// the end

#[tokio::test(flavor = "multi_thread")]
async fn it_ends_after_its_lifetime() {
    let (config, mut targets) = Targets::new();
    let (_db, clock, b) = open("hook_lifetime", config.max_lifetime(seconds(70)), 0).await;
    let r = b.finish().unwrap();
    start(&r, user("u1")).await;
    targets.data().await;
    clock.advance(seconds(69));
    targets.quiet().await;
    clock.advance(seconds(1));
    assert_eq!(targets.next().await.end(), "MAX_LIFETIME_REACHED");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_tells_every_target_but_waits_for_none_that_hangs() {
    let (config, mut targets) = Targets::new();
    let (_db, _, b) = open("hook_shutdown", config, 0).await;
    let r = b.finish().unwrap();
    start(&r, user("u1")).await;
    start(&r, user("u2")).await;
    targets.data().await;
    targets.data().await;

    r.close().await;
    assert_eq!(targets.hits.try_recv().unwrap().end(), "SERVER_SHUTDOWN", "told before `close` returns");
    assert_eq!(targets.hits.try_recv().unwrap().end(), "SERVER_SHUTDOWN");
    let (status, answer) = call(&r, "POST", "/api/webhook", &count().to_string()).await;
    assert_eq!(status, 503, "{answer}");
    r.close().await;

    let hanging = WebhookConfig::new(|_, _, _| std::future::pending()).any_target();
    let (_db, clock, b) = open("hook_hanging", hanging, 0).await;
    let r = b.finish().unwrap();
    start(&r, user("u1")).await;
    let closing = tokio::spawn(async move { r.close().await });
    clock.sleeping(seconds(5)).await;
    clock.advance(seconds(5));
    tokio::time::timeout(host::DEADLINE, closing).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn only_so_many_run_at_once() {
    let (config, mut targets) = Targets::new();
    let (_db, _, b) = open("hook_limit", config.max_active(1), 0).await;
    let r = b.finish().unwrap();
    let (id, _) = start(&r, user("u1")).await;
    targets.data().await;

    let (status, answer) = call(&r, "POST", "/api/webhook", &user("u1").to_string()).await;
    assert_eq!((status, &answer["errors"][0]["message"]), (429, &json!("too many webhook subscriptions are running")));
    targets.quiet().await;

    stop(&r, &id).await;
    targets.next().await.end();
    tokio::time::sleep(Duration::from_millis(50)).await;
    start(&r, user("u1")).await;
}

/// Carries messages between the engines of a test.
#[derive(Clone, Default)]
struct Shared {
    listeners: Arc<Mutex<Vec<Deliver>>>,
    messages: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl PubSubBackend for Shared {
    async fn publish(&self, message: String) -> Result<(), Error> {
        self.messages.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().unwrap().iter().for_each(|deliver| deliver(&message));
        Ok(())
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, Error> {
        self.listeners.lock().unwrap().push(deliver);
        Ok(Box::pin(std::future::pending()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_stops_whichever_instance_is_asked() {
    let shared = Shared::default();
    let (config, mut targets) = Targets::new();
    let (_db, _, mut b) = open("hook_here", config.clone(), 0).await;
    b.pubsub = Some(Arc::new(shared.clone()));
    let here = b.finish().unwrap();
    let (_other_db, _, mut b) = open("hook_there", config, 0).await;
    b.pubsub = Some(Arc::new(shared.clone()));
    let there = b.finish().unwrap();
    eventually("both listen", || shared.listeners.lock().unwrap().len() == 2).await;

    let ids = [start(&here, user("u1")).await.0, start(&here, user("u2")).await.0];
    targets.data().await;
    targets.data().await;
    for id in &ids {
        stop(&there, id).await;
    }

    assert_eq!(targets.next().await.end(), Json::Null);
    assert_eq!(targets.next().await.end(), Json::Null);

    // what can't be an id is not sent around
    let sent = shared.messages.load(Ordering::SeqCst);
    stop(&there, "x").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(shared.messages.load(Ordering::SeqCst), sent);
}

// ---------------------------------------------------------------------------
// targets

#[tokio::test(flavor = "multi_thread")]
async fn only_https_and_public_addresses_are_targets() {
    let (mut config, mut targets) = Targets::new();
    config.any_target = false;
    let private = Arc::new(AtomicBool::new(false));
    let moved = private.clone();
    let config = config.retry_waits([]).resolve(move |host| {
        let addresses: Vec<IpAddr> = match host.as_str() {
            "moving.example" if moved.load(Ordering::SeqCst) => vec!["10.0.0.1".parse().unwrap()],
            "hook.example" | "moving.example" => vec!["1.1.1.1".parse().unwrap()],
            "half.example" => vec!["1.1.1.1".parse().unwrap(), "127.0.0.1".parse().unwrap()],
            "localhost" => vec!["::1".parse().unwrap()],
            _ => vec![],
        };

        std::future::ready(Ok(addresses))
    });

    let (_db, _, b) = open("hook_targets", config, 1).await;
    let r = b.finish().unwrap();
    let hook = |url: &str| json!({ "subscription": "user", "variables": { "id": "u1" }, "url": url });

    for url in [
        "http://hook.example",
        "ftp://hook.example",
        "hook.example",
        "https://",
        "https:///x",
        "https://user@hook.example",
        "https://hook.example\\@localhost/",
        " https://hook.example",
        "https://hook\t.example",
    ] {
        assert_eq!(refused(&r, hook(url)).await, "`url` must be an https address", "{url}");
    }

    for url in [
        "https://localhost/x",
        "https://half.example",
        "https://127.0.0.1",
        "https://169.254.169.254/latest",
        "https://[::1]:8080/",
        "https://[::ffff:10.0.0.1]",
    ] {
        assert_eq!(refused(&r, hook(url)).await, "`url` must lead to a public address", "{url}");
    }

    assert_eq!(refused(&r, hook("https://nowhere.example")).await, "the host of `url` was not found");
    targets.quiet().await;

    start(&r, hook("https://hook.example:8443/x?y=1")).await;
    start(&r, hook("https://[2606:4700::1111]/")).await;
    targets.data().await;
    targets.data().await;

    // asked again before each message
    start(&r, hook("https://moving.example")).await;
    targets.data().await;
    private.store(true, Ordering::SeqCst);
    r.close().await;
    let urls = [targets.next().await.url, targets.next().await.url];
    assert!(!urls.iter().any(|url| url.contains("moving")), "{urls:?}");
    targets.quiet().await;
}

/// Without a way to look up names, only addresses can be judged.
#[tokio::test(flavor = "multi_thread")]
async fn names_need_a_lookup() {
    let (mut config, mut targets) = Targets::new();
    config.any_target = false;
    let (_db, _, b) = open("hook_no_lookup", config, 1).await;
    let r = b.finish().unwrap();
    assert_eq!(refused(&r, count()).await, "this server can't look up the address of `url`");
    start(&r, json!({ "subscription": "count", "url": "https://1.1.1.1" })).await;
    targets.data().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_can_be_asked_first() {
    let known = secret_of(1);
    let (tx, mut hits) = mpsc::unbounded_channel();
    let secret = known.clone();
    let config = WebhookConfig::new(move |url, body, headers: http::HeaderMap| {
        let mut answer = http::Response::builder().status(200);
        if let Some(challenge) = headers.get(HEADER_WEBHOOK_CHALLENGE) {
            let receiver = Webhook::new(&secret).unwrap();
            receiver.verify(body.as_bytes(), &headers).unwrap_or_default();
            let response = receiver.endpoint_verification_response(challenge.to_str().unwrap());
            answer = answer.header(HEADER_WEBHOOK_CHALLENGE_RESPONSE, response);
        }

        tx.send(Hit { url, body, headers }).unwrap();
        std::future::ready(Ok(answer.body(()).unwrap()))
    });

    let (_db, _, b) = open("hook_asked", config.any_target().verify_targets(), 1).await;
    let r = b.finish().unwrap();
    assert!(refused(&r, count()).await.starts_with("`secret` is missing"));

    let with = |secret: &str| json!({ "subscription": "count", "url": URL, "secret": secret });
    assert!(refused(&r, with(&secret_of(2))).await.contains("webhook-challenge"));
    assert_eq!(next(&mut hits).await.unwrap().message()["action"], "check");

    let (id, _) = start(&r, with(&known)).await;
    assert_eq!(
        next(&mut hits).await.unwrap().message(),
        json!({ "kind": "subscription", "action": "check", "id": id })
    );
    assert_eq!(next(&mut hits).await.unwrap().message()["action"], "next");
}

// ---------------------------------------------------------------------------
// requests

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_make_no_sense_are_refused() {
    let (config, mut targets) = Targets::new();
    let (_db, _, b) = open("hook_requests", config, 0).await;
    let r = b.finish().unwrap();

    let invalid = [
        ("5", "invalid type: integer `5`, expected a JSON object at line 1 column 1"),
        ("", "EOF while parsing a value at line 1 column 0"),
        (r#"{"subscription":"user"}"#, "missing field `url` at line 1 column 23"),
        (r#"{"subscription":1,"url":"http://h"}"#, "invalid type: integer `1`, expected a string at line 1 column 17"),
        (
            r#"{"subscription":"user","url":"http://h","variables":5}"#,
            "invalid type: integer `5`, expected a map at line 1 column 53",
        ),
    ];

    let invalid = invalid.map(|(body, error)| ("POST", "", body, 400, format!("invalid request body: {error}")));
    let secret = "`secret` must be `whsec_` and 24 to 64 random bytes in base64";
    let others = [
        ("POST", "", r#"{"subscription":"nope","url":"http://h"}"#, 404, "no subscription `nope`"),
        ("POST", "", r#"{"subscription":"user","url":"ftp://h"}"#, 400, "`url` must be an http or https address"),
        ("POST", "", r#"{"subscription":"user","url":"http://h","secret":"abc"}"#, 400, secret),
        ("POST", "/x", "{}", 405, "use DELETE"),
        ("GET", "/x", "", 405, "use DELETE"),
        ("PUT", "", "{}", 405, "use POST"),
        ("DELETE", "", "", 405, "use POST"),
        ("DELETE", "/a/b", "", 404, "no such route"),
    ];

    let others = others.map(|(method, path, body, status, error)| (method, path, body, status, error.to_owned()));
    for (method, path, body, status, error) in invalid.into_iter().chain(others) {
        let (answered, answer) = call(&r, method, &format!("/api/webhook{path}"), body).await;
        assert_eq!((answered, &answer["errors"][0]["message"]), (status, &json!(error)), "{method} {path} {body}");
    }

    targets.quiet().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn openapi_describes_the_routes_and_the_messages() {
    let (config, _targets) = Targets::new();
    let (_db, _, b) = open("hook_openapi", config, 0).await;
    let doc = b.finish().unwrap().openapi();
    let schemas = &doc["components"]["schemas"];

    let create = &schemas["WebhookCreateBody"];
    let subscriptions = create["properties"]["subscription"]["enum"].as_array().unwrap();
    assert!(subscriptions.contains(&json!("count")) && subscriptions.contains(&json!("post")), "{subscriptions:?}");
    assert_eq!(create["required"], json!(["subscription", "url"]));

    let route = &doc["paths"]["/api/webhook"]["post"];
    assert_eq!((&route["operationId"], &route["tags"]), (&json!("webhook_create"), &json!(["Webhooks"])));
    let message = &route["callbacks"]["message"]["{$request.body#/url}"]["post"];
    assert_eq!(
        message["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/WebhookMessage"
    );
    assert_eq!(
        schemas["WebhookMessage"]["properties"]["errors"]["items"]["properties"]["extensions"]["properties"]["code"]["enum"],
        json!(["SUBSCRIPTION_FAILED", "MAX_LIFETIME_REACHED", "DELIVERY_FAILED", "TOO_MANY_EVENTS", "SERVER_SHUTDOWN"])
    );

    let methods: Vec<_> = doc["paths"]["/api/webhook/{id}"].as_object().unwrap().keys().collect();
    assert_eq!(methods, ["delete"]);
    assert_eq!(doc["tags"].as_array().unwrap().last().unwrap()["name"], "Webhooks");
    assert!(doc["paths"].get("/api/count").is_none(), "subscriptions are not routes");
}
