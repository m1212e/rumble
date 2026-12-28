//! What happens as time passes, on a clock the test moves by hand: the query
//! timeout, the debounce and lifetime of subscriptions, the wait for
//! `connection_init`, the retries of a lost broker and the lifetime of
//! webhooks. Against Postgres: DATABASE_URL or the local dev database.

#[path = "common/host.rs"]
mod host;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::{StreamExt, stream};
use host::{Clock, Database, Fault, MISSING, Scripted, When, blog, execute, next, subscribe};
use rumble_core::change_feed::ChangeFeed;
use rumble_core::pubsub::{ChangeKind, Deliver, Listening, PubSubBackend};
use rumble_core::{
    Body, Builder, Ctx, CustomField, Engine, Error, HttpRequest, HttpResponse, Output, ResolveParams, RestConfig,
    SubscriptionDef, Termination, WebhookConfig, WsOutput,
};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;
use tokio::sync::{Semaphore, mpsc};

const fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

const fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

const TICK: Duration = millis(1);

/// The blog of a fresh database, on a clock of its own.
async fn open(name: &str) -> (Database, Clock, Builder) {
    let db = Database::new(name, host::BLOG);
    let clock = Clock::default();
    let b = blog(PostgreSQL::new(&db.url).unwrap(), clock.runtime()).await;
    (db, clock, b)
}

/// A field that answers "done" once the test gives it a permit.
fn waiting_field(name: &str, permits: &Arc<Semaphore>) -> CustomField {
    let permits = permits.clone();
    CustomField {
        name: name.into(),
        output: Output::Type("String!".into()),
        args: vec![],
        description: None,
        resolve: Arc::new(move |_: ResolveParams| {
            let permits = permits.clone();
            Box::pin(async move {
                permits.acquire().await.unwrap().forget();
                Ok(json!("done"))
            })
        }),
        mcp: false,
    }
}

/// A subscription field `ticks` that sends what the test sends.
fn ticks(b: &mut Builder) -> mpsc::UnboundedSender<i32> {
    let (tx, rx) = mpsc::unbounded_channel::<i32>();
    let rx = Mutex::new(Some(rx));
    b.schema.subscription_fields.push(SubscriptionDef {
        name: "ticks".into(),
        output: Output::Type("Int!".into()),
        args: vec![],
        description: None,
        subscribe: Arc::new(move |_: ResolveParams| {
            let rx = rx.lock().unwrap().take().expect("one subscriber");
            stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|n| (Ok(json!(n)), rx)) }).boxed()
        }),
    });

    tx
}

/// Runs `query` in the background.
fn start(r: &Engine, query: &'static str) -> tokio::task::JoinHandle<Json> {
    let r = r.clone();
    tokio::spawn(async move { execute(&r, query).await })
}

async fn answer(running: tokio::task::JoinHandle<Json>) -> Json {
    tokio::time::timeout(host::DEADLINE, running).await.expect("timed out waiting for the answer").unwrap()
}

// ---------------------------------------------------------------------------
// queries and mutations

#[tokio::test(flavor = "multi_thread")]
async fn a_query_has_thirty_seconds_and_a_mutation_all_the_time_it_needs() {
    let (_db, clock, mut b) = open("query_timeout").await;
    let permits = Arc::new(Semaphore::new(0));
    b.schema.query_fields.push(waiting_field("slow", &permits));
    b.schema.mutation_fields.push(waiting_field("slowly", &permits));
    let r = b.finish().unwrap();

    let running = start(&r, "{ slow }");
    clock.sleeping(seconds(30)).await;
    clock.advance(seconds(30) - TICK);
    permits.add_permits(1);
    assert_eq!(answer(running).await, json!({ "data": { "slow": "done" } }));

    let running = start(&r, "{ slow }");
    clock.sleeping(seconds(30)).await;
    clock.advance(seconds(30) - TICK);
    clock.advance(TICK);
    let cut = answer(running).await;
    assert_eq!(cut["errors"][0]["message"], "the query took too long", "{cut}");
    assert_eq!(cut["errors"][0]["extensions"]["code"], "TIMEOUT", "{cut}");

    let running = start(&r, "mutation { slowly }");
    clock.advance(seconds(24 * 60 * 60));
    permits.add_permits(1);
    assert_eq!(answer(running).await, json!({ "data": { "slowly": "done" } }));
}

type Socket = (futures_channel::mpsc::UnboundedSender<String>, BoxStream<'static, WsOutput>);

fn socket(r: &Engine) -> Socket {
    let (tx, rx) = futures_channel::mpsc::unbounded();
    (tx, r.websocket(rx, |_| async { Ok(Arc::new(()) as Ctx) }))
}

fn say(socket: &Socket, message: Json) {
    socket.0.unbounded_send(message.to_string()).unwrap();
}

/// What the server sends next, within `wait`.
async fn hear(socket: &mut Socket, wait: Duration) -> Option<WsOutput> {
    tokio::time::timeout(wait, socket.1.next()).await.ok().flatten()
}

async fn expect(socket: &mut Socket, message: Json) {
    match hear(socket, host::DEADLINE).await {
        Some(WsOutput::Text(text)) => assert_eq!(serde_json::from_str::<Json>(&text).unwrap(), message),
        other => panic!("expected {message}, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_over_a_websocket_is_cut_like_any_other() {
    let (_db, clock, mut b) = open("ws_query_timeout").await;
    let permits = Arc::new(Semaphore::new(0));
    b.schema.query_fields.push(waiting_field("slow", &permits));
    ticks(&mut b);
    let r = b.finish().unwrap();

    let mut socket = socket(&r);
    say(&socket, json!({ "type": "connection_init" }));
    expect(&mut socket, json!({ "type": "connection_ack" })).await;

    // the first one ends in time
    say(&socket, json!({ "type": "subscribe", "id": "1", "payload": { "query": "{ slow }" } }));
    permits.add_permits(1);
    expect(&mut socket, json!({ "type": "next", "id": "1", "payload": { "data": { "slow": "done" } } })).await;
    expect(&mut socket, json!({ "type": "complete", "id": "1" })).await;

    say(&socket, json!({ "type": "subscribe", "id": "2", "payload": { "query": "{ slow }" } }));
    // the socket runs its queries while it is read from
    let half_a_minute = async {
        clock.sleeping(seconds(30)).await;
        clock.advance(seconds(30));
    };

    match tokio::join!(hear(&mut socket, host::DEADLINE), half_a_minute).0 {
        Some(WsOutput::Text(text)) => assert!(text.contains("TIMEOUT"), "{text}"),
        other => panic!("a query over a WebSocket was not cut after 30 s: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// subscriptions

const POSTS: &str = "subscription { posts(orderBy: { id: asc }) { title } }";

/// A result of [`POSTS`] with these titles.
fn titles(titles: [&str; 3]) -> Json {
    json!({ "data": { "posts": titles.map(|title| json!({ "title": title })) } })
}

fn retitle(db: &Database, id: &str, title: &str) {
    db.sql(&format!("update posts set title = '{title}' where id = '{id}'"));
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_within_the_debounce_window_cause_one_run() {
    let (db, clock, mut b) = open("debounce").await;
    // a group makes a first run of its own, whose time the test can't see
    b.multiplex_subscriptions = false;
    let r = b.finish().unwrap();

    let mut results = subscribe(&r, POSTS);
    assert_eq!(next(&mut results).await, Some(titles(["A1", "A2", "B1"])));

    retitle(&db, "p1", "first");
    r.changed_rows("posts", ChangeKind::Update, ["p1"]);
    clock.sleeping(millis(100)).await;
    clock.advance(millis(100) - TICK);
    retitle(&db, "p2", "in time");
    assert!(results.try_recv().is_err(), "nothing comes before the window is over");
    r.changed_rows("posts", ChangeKind::Update, ["p2"]);
    clock.advance(TICK);
    assert_eq!(next(&mut results).await, Some(titles(["first", "in time", "B1"])));

    // the next change opens a window of its own
    retitle(&db, "p3", "later");
    r.changed_rows("posts", ChangeKind::Update, ["p3"]);
    clock.sleeping(millis(100)).await;
    clock.advance(millis(100));
    assert_eq!(next(&mut results).await, Some(titles(["first", "in time", "later"])));
}

/// The group a subscriber joins may be waiting out its debounce window. Its
/// last result is then older than the one the subscriber just read.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_subscriber_never_sees_an_older_result_after_a_newer_one() {
    let (db, clock, b) = open("joining").await;
    let r = b.finish().unwrap();

    let mut first = subscribe(&r, POSTS);
    assert_eq!(next(&mut first).await, Some(titles(["A1", "A2", "B1"])));
    settled(&r, &clock, &db, &mut first).await;

    retitle(&db, "p1", "new");
    r.changed_rows("posts", ChangeKind::Update, ["p1"]);
    clock.sleeping(millis(100)).await;

    let mut second = subscribe(&r, POSTS);
    assert_eq!(next(&mut second).await, Some(titles(["new", "A2", "settled"])));
    clock.advance(millis(100));
    assert_eq!(next(&mut first).await, Some(titles(["new", "A2", "settled"])));

    retitle(&db, "p2", "newer");
    r.changed_rows("posts", ChangeKind::Update, ["p2"]);
    clock.sleeping(millis(100)).await;
    clock.advance(millis(100));

    let after = next(&mut second).await.unwrap();
    assert_eq!(after, titles(["new", "newer", "settled"]), "an older result came after a newer one");
}

/// Waits until the group of `first` answers changes: it made its own first
/// run then. The third post is called "settled" afterwards.
async fn settled(r: &Engine, clock: &Clock, db: &Database, first: &mut mpsc::UnboundedReceiver<Json>) {
    host::eventually("the subscriptions share a group", || r.shared_subscription_groups() == 1).await;
    retitle(db, "p3", "settled");
    loop {
        r.changed_rows("posts", ChangeKind::Update, ["p3"]);
        clock.advance(millis(100));
        if let Ok(Some(result)) = tokio::time::timeout(millis(50), first.recv()).await {
            assert_eq!(result, titles(["A1", "A2", "settled"]));
            break;
        }
    }

    // changes announced twice are taken in before the test goes on
    while clock.sleeps(millis(100)) > 0 {
        clock.advance(millis(100));
        tokio::time::sleep(millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_ends_at_its_lifetime_however_busy_it_is() {
    let (_db, clock, mut b) = open("lifetime").await;
    b.max_subscription_lifetime = Some(seconds(60));
    let ticks = ticks(&mut b);
    let r = b.finish().unwrap();

    let mut results = subscribe(&r, "subscription { ticks }");
    clock.sleeping(seconds(60)).await;
    for second in [30, 29] {
        clock.advance(seconds(second));
        ticks.send(second as i32).unwrap();
        assert_eq!(next(&mut results).await, Some(json!({ "data": { "ticks": second } })));
    }

    clock.advance(seconds(1) - TICK);
    ticks.send(1).unwrap();
    assert_eq!(next(&mut results).await, Some(json!({ "data": { "ticks": 1 } })));
    assert_eq!(r.active_subscriptions(), 1);

    clock.advance(TICK);
    let last = next(&mut results).await.unwrap();
    assert_eq!(last["errors"][0]["message"], "The subscription reached its lifetime; subscribe again.", "{last}");
    assert_eq!(last["errors"][0]["extensions"]["code"], "SUBSCRIPTION_EXPIRED", "{last}");
    assert_eq!(next(&mut results).await, None);
    assert_eq!(r.active_subscriptions(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_subscription_ends_before_its_lifetime() {
    let (_db, _clock, mut b) = open("finished").await;
    b.max_subscription_lifetime = Some(seconds(60));
    let ticks = ticks(&mut b);
    let r = b.finish().unwrap();

    let mut results = subscribe(&r, "subscription { ticks }");
    ticks.send(1).unwrap();
    assert_eq!(next(&mut results).await, Some(json!({ "data": { "ticks": 1 } })));

    drop(ticks);
    let end = tokio::time::timeout(MISSING, results.recv()).await;
    assert_eq!(end.expect("the finished subscription is still open"), None);
}

// ---------------------------------------------------------------------------
// WebSockets

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_has_three_seconds_for_its_init_whatever_else_it_says() {
    let (_db, clock, b) = open("ws_init").await;
    let r = b.finish().unwrap();

    let mut late = socket(&r);
    clock.advance(seconds(3) - TICK);
    say(&late, json!({ "type": "ping" }));
    expect(&mut late, json!({ "type": "pong" })).await;
    clock.advance(TICK);
    assert_eq!(
        hear(&mut late, host::DEADLINE).await,
        Some(WsOutput::Close(4408, "Connection initialisation timeout".into()))
    );

    let mut prompt = socket(&r);
    clock.advance(seconds(3) - TICK);
    say(&prompt, json!({ "type": "connection_init" }));
    expect(&mut prompt, json!({ "type": "connection_ack" })).await;
    clock.advance(seconds(60));
    say(&prompt, json!({ "type": "ping" }));
    expect(&mut prompt, json!({ "type": "pong" })).await;
}

// ---------------------------------------------------------------------------
// a broker that comes and goes

/// A broker whose next answers the test sets: how a call to `subscribe` ends.
#[derive(Clone, Default)]
struct Broker {
    attempts: Arc<Mutex<usize>>,
    down: Arc<std::sync::atomic::AtomicBool>,
    cut: Arc<tokio::sync::Notify>,
}

impl Broker {
    fn attempts(&self) -> usize {
        *self.attempts.lock().unwrap()
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    async fn attempted(&self, times: usize) {
        host::eventually(&format!("the broker was tried {times} times"), || self.attempts() >= times).await;
        assert_eq!(self.attempts(), times);
    }
}

#[async_trait::async_trait]
impl PubSubBackend for Broker {
    async fn publish(&self, _: String) -> Result<(), Error> {
        Ok(())
    }

    async fn subscribe(&self, _: Deliver) -> Result<Listening, Error> {
        *self.attempts.lock().unwrap() += 1;
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::new("the broker is down"));
        }

        let cut = self.cut.clone();
        Ok(Box::pin(async move {
            cut.notified().await;
            Err(Error::new("the broker went away"))
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_broker_is_tried_again_after_growing_waits() {
    let (db, clock, mut b) = open("broker").await;
    b.multiplex_subscriptions = false;
    let broker = Broker::default();
    b.pubsub = Some(Arc::new(broker.clone()));
    let r = b.finish().unwrap();
    broker.attempted(1).await;

    // users and posts change while the broker is away
    let mut results =
        subscribe(&r, "subscription { users(orderBy: { id: asc }) { name posts(orderBy: { id: asc }) { title } } }");
    let result = |name: &str, title: &str| {
        json!({ "data": { "users": [
            { "name": name, "posts": [{ "title": title }, { "title": "A2" }] },
            { "name": "Bob", "posts": [{ "title": "B1" }] },
        ] } })
    };
    assert_eq!(next(&mut results).await, Some(result("Ada", "A1")));

    broker.set_down(true);
    broker.cut.notify_one();
    db.sql("update users set name = 'Grace' where id = 'u1'; update posts set title = 'G1' where id = 'p1'");

    let mut attempts = 1;
    for wait in [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000].map(millis) {
        clock.sleeping(wait).await;
        clock.advance(wait - TICK);
        assert_eq!(broker.attempts(), attempts, "too early after waiting {wait:?}");
        clock.advance(TICK);
        attempts += 1;
        broker.attempted(attempts).await;
    }

    // back again, it reads once what it may have missed of both tables
    broker.set_down(false);
    clock.sleeping(seconds(30)).await;
    clock.advance(seconds(30));
    broker.attempted(attempts + 1).await;
    clock.sleeping(millis(100)).await;
    clock.advance(millis(100));
    assert_eq!(next(&mut results).await, Some(result("Grace", "G1")));

    // and the next loss starts with the short wait
    broker.cut.notify_one();
    clock.sleeping(millis(250)).await;
    clock.advance(millis(250));
    broker.attempted(attempts + 2).await;
}

// ---------------------------------------------------------------------------
// webhooks

type Deliveries = mpsc::UnboundedReceiver<Json>;

fn webhooks(lifetime: Duration) -> (WebhookConfig, Deliveries) {
    let (tx, rx) = mpsc::unbounded_channel();
    let config = WebhookConfig::new(move |_, body| {
        let sent = tx.send(body);
        async move { sent.map_err(|_| Error::new("nobody listens")) }
    });

    (config.max_lifetime(lifetime).termination(Termination::Reason), rx)
}

async fn post(r: &Engine, url: &str, body: Json) -> (u16, Json) {
    let request = HttpRequest {
        method: "POST".into(),
        url: url.into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.to_string().into_bytes(),
    };

    let HttpResponse { status, body, .. } =
        r.handle(request, |_: &HttpRequest| std::future::ready(Ok(Arc::new(()) as Ctx))).await;
    match body {
        Body::Bytes(bytes) => (status, serde_json::from_slice(&bytes).unwrap()),
        Body::Stream(_) => panic!("expected an answer in one piece"),
    }
}

/// The titles of the next delivery, or why the webhook ended.
async fn delivered(deliveries: &mut Deliveries) -> Json {
    let body = next(deliveries).await.unwrap();
    match body.pointer("/extensions/webhook/termination/reason") {
        Some(reason) => reason.clone(),
        None => body["data"]["posts"].as_array().unwrap().iter().map(|post| post["title"].clone()).collect(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_webhook_gets_a_lifetime_of_its_own() {
    let (db, clock, mut b) = open("webhook_restart").await;
    b.multiplex_subscriptions = false;
    let (hooks, mut deliveries) = webhooks(seconds(60));
    b.http.rest = Some(RestConfig::default().webhooks(hooks));
    let r = b.finish().unwrap();

    let variables = json!({ "orderBy": { "id": "asc" } });
    let start = json!({ "subscription": "posts", "variables": variables, "url": "http://h/1" });
    let (status, started) = post(&r, "/api/webhook", start).await;
    assert_eq!(status, 200, "{started}");
    assert_eq!(delivered(&mut deliveries).await, json!(["A1", "A2", "B1"]));

    clock.advance(seconds(40));
    let hook = format!("/api/webhook/{}", started["id"].as_str().unwrap());
    let (status, _) = post(&r, &hook, json!({ "variables": variables })).await;
    assert_eq!(status, 200);
    let mut said = vec![delivered(&mut deliveries).await];

    // the end of the first lifetime leaves it alone
    clock.advance(seconds(20));
    retitle(&db, "p1", "still here");
    r.changed_rows("posts", ChangeKind::Update, ["p1"]);
    clock.sleeping(millis(100)).await;
    clock.advance(millis(100));
    said.push(delivered(&mut deliveries).await);
    assert_eq!(said, [json!(["A1", "A2", "B1"]), json!(["still here", "A2", "B1"])]);

    clock.advance(seconds(40));
    assert_eq!(delivered(&mut deliveries).await, "Max subscription lifetime reached");
}

// ---------------------------------------------------------------------------
// the change feed

/// The slot moves on when Postgres answers, whether or not the answer arrives.
#[tokio::test(flavor = "multi_thread")]
async fn changes_lost_with_an_answer_of_the_change_feed_are_made_up_for() {
    let db = Database::new("feed_lost", host::BLOG);
    let clock = Clock::default();
    let (driver, script) = Scripted::new(&db.url);
    let mut b = blog(driver, clock.runtime()).await;
    let announced = Arc::new(Mutex::new(Vec::new()));
    let log = announced.clone();
    b.on_change = Some(Arc::new(move |change: &str| log.lock().unwrap().push(change.to_owned())));
    let slot = format!("rumble_feed_lost_{}", std::process::id());
    b.change_feed = Some(ChangeFeed { slot: slot.clone(), interval: seconds(1), schema: None });
    let r = b.finish().unwrap();
    clock.sleeping(seconds(1)).await;

    retitle(&db, "p1", "seen");
    clock.advance(seconds(1));
    clock.sleeping(seconds(1)).await;
    assert_eq!(std::mem::take(&mut *announced.lock().unwrap()), [r#"post;update;["p1"]"#]);

    retitle(&db, "p1", "lost");
    script.start(Some((0, Fault::Break(When::After))));
    clock.advance(seconds(1));
    clock.sleeping(seconds(1)).await;
    assert_eq!(*announced.lock().unwrap(), [""; 0], "the answer did not arrive");

    clock.advance(seconds(1));
    clock.sleeping(seconds(1)).await;
    assert_eq!(std::mem::take(&mut *announced.lock().unwrap()), ["user", "post"], "any row may have changed");

    clock.advance(seconds(1));
    clock.sleeping(seconds(1)).await;
    assert_eq!(*announced.lock().unwrap(), [""; 0], "once");

    drop(r);
    clock.advance(seconds(1));
    let drop_slot = format!(
        "select pg_drop_replication_slot('{slot}') from pg_replication_slots where slot_name = '{slot}' and not active"
    );
    host::eventually("the slot is gone", || {
        db.sql(&drop_slot);
        db.sql(&format!("select count(*) from pg_replication_slots where slot_name = '{slot}'")) == "0"
    })
    .await;
}
