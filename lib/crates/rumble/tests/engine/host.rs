//! A host the test controls: a clock moved by hand, a driver whose
//! connections break or wait at a chosen statement, a database per test, and
//! an engine over users and their posts.

#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{BoxStream, StreamExt};
use rumble::engine::{BoxFuture, Builder, Engine, ObjectConfig, QueryConfig, Runtime, Session};
use serde_json::{Value as Json, json};
use toasty_core::driver::operation::{Operation, Transaction};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_driver_postgresql::PostgreSQL;
use tokio::sync::{Semaphore, mpsc, oneshot};

/// How long a test waits for something that has to happen.
pub const DEADLINE: Duration = Duration::from_secs(10);

/// How long a test waits for something that is known to go missing.
pub const MISSING: Duration = Duration::from_secs(2);

/// Waits until `ok`, checking every few milliseconds.
pub async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(DEADLINE, async {
        while !ok() {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    });

    assert!(waited.await.is_ok(), "timed out waiting until {what}");
}

/// The results of a stream, read in the background, so the engine goes on
/// while the test does something else.
pub fn follow<T: Send + 'static>(mut stream: BoxStream<'static, T>) -> mpsc::UnboundedReceiver<T> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let reader = tx.clone();
        let read = async move {
            while let Some(item) = stream.next().await {
                let _ = tx.send(item);
            }
        };

        // a dropped receiver ends the stream, too
        tokio::select! {
            () = read => {}
            () = reader.closed() => {}
        }
    });

    rx
}

/// The next item of a followed stream; `None` once it ended.
pub async fn next<T>(items: &mut mpsc::UnboundedReceiver<T>) -> Option<T> {
    tokio::time::timeout(DEADLINE, items.recv()).await.expect("timed out waiting for the next item")
}

// ---------------------------------------------------------------------------
// the clock

/// Reads wait this long for others to share a statement with. The clock lets
/// such short sleeps pass by themselves.
const SHORT: Duration = Duration::from_millis(5);

/// A clock that stands still until the test moves it.
#[derive(Clone, Default)]
pub struct Clock(Arc<Mutex<Sleeps>>);

#[derive(Default)]
struct Sleeps {
    now: Duration,
    started: u64,
    running: BTreeMap<u64, Sleeper>,
}

struct Sleeper {
    length: Duration,
    until: Duration,
    wake: oneshot::Sender<()>,
}

/// Forgets a sleep nobody waits for any more.
struct Forget(Clock, u64);

impl Drop for Forget {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().running.remove(&self.1);
    }
}

impl Clock {
    /// Tasks on tokio, timers on this clock.
    pub fn runtime(&self) -> Runtime {
        let clock = self.clone();
        Runtime::new(|task| drop(tokio::spawn(task)), move |length| clock.sleep(length))
    }

    fn sleep(&self, length: Duration) -> BoxFuture<()> {
        if length <= SHORT {
            return Box::pin(tokio::time::sleep(length));
        }

        let (wake, woken) = oneshot::channel();
        let mut sleeps = self.0.lock().unwrap();
        sleeps.started += 1;
        let (id, until) = (sleeps.started, sleeps.now + length);
        sleeps.running.insert(id, Sleeper { length, until, wake });

        let forget = Forget(self.clone(), id);
        Box::pin(async move {
            let _forget = forget;
            let _ = woken.await;
        })
    }

    /// Moves the clock and ends the sleeps that are due.
    pub fn advance(&self, by: Duration) {
        let due: Vec<Sleeper> = {
            let mut sleeps = self.0.lock().unwrap();
            sleeps.now += by;

            let now = sleeps.now;
            let ids: Vec<u64> = sleeps.running.iter().filter(|(_, s)| s.until <= now).map(|(id, _)| *id).collect();
            ids.iter().filter_map(|id| sleeps.running.remove(id)).collect()
        };

        for sleeper in due {
            let _ = sleeper.wake.send(());
        }
    }

    /// The sleeps of `length` running now.
    pub fn sleeps(&self, length: Duration) -> usize {
        self.0.lock().unwrap().running.values().filter(|s| s.length == length).count()
    }

    /// Waits until the engine sleeps for `length`.
    pub async fn sleeping(&self, length: Duration) {
        eventually(&format!("the engine sleeps for {length:?}"), || self.sleeps(length) > 0).await;
    }
}

// ---------------------------------------------------------------------------
// the driver

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// Before the server gets the statement.
    Before,

    /// After the server ran the statement, before its answer arrives.
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The connection is lost.
    Break(When),

    /// The connection waits until [`Script::go_on`].
    Pause(When),
}

/// What happens at which statement, counted over all connections.
#[derive(Debug)]
pub struct Script {
    state: Mutex<ScriptState>,
    reached: Semaphore,
    go_on: Semaphore,
}

#[derive(Debug, Default)]
struct ScriptState {
    statements: Vec<String>,
    fault: Option<(usize, Fault)>,
}

impl Default for Script {
    fn default() -> Self {
        Self { state: Default::default(), reached: Semaphore::new(0), go_on: Semaphore::new(0) }
    }
}

impl Script {
    /// Counts statements from here on, with a fault at the one numbered `at`.
    pub fn start(&self, fault: Option<(usize, Fault)>) {
        // left by a pause that was given up
        self.reached.forget_permits(Semaphore::MAX_PERMITS);
        self.go_on.forget_permits(Semaphore::MAX_PERMITS);
        *self.state.lock().unwrap() = ScriptState { statements: vec![], fault };
    }

    /// The statements since [`Script::start`], by their first words.
    pub fn statements(&self) -> Vec<String> {
        self.state.lock().unwrap().statements.clone()
    }

    /// Waits until a connection pauses.
    pub async fn paused(&self) {
        let reached = tokio::time::timeout(DEADLINE, self.reached.acquire()).await;
        reached.expect("timed out waiting for the pause").unwrap().forget();
    }

    /// Lets the paused connection continue.
    pub fn go_on(&self) {
        self.go_on.add_permits(1);
    }

    async fn pause(&self) {
        self.reached.add_permits(1);
        self.go_on.acquire().await.unwrap().forget();
    }

    fn next(&self, op: &Operation) -> Option<Fault> {
        let mut state = self.state.lock().unwrap();
        state.statements.push(name(op));
        let index = state.statements.len() - 1;
        state.fault.filter(|(at, _)| *at == index).map(|(_, fault)| fault)
    }
}

fn name(op: &Operation) -> String {
    let name = match op {
        Operation::Transaction(Transaction::Start { .. }) => "begin",
        Operation::Transaction(Transaction::Commit) => "commit",
        Operation::Transaction(Transaction::Rollback) => "rollback",
        Operation::Transaction(Transaction::Savepoint(_)) => "savepoint",
        Operation::Transaction(Transaction::ReleaseSavepoint(_)) => "release",
        Operation::Transaction(Transaction::RollbackToSavepoint(_)) => "rollback to",
        Operation::QuerySql(query) => query.stmt.name(),
        Operation::RawSql(raw) => raw.sql.split_whitespace().next().unwrap_or_default(),
        other => other.name(),
    };

    name.to_lowercase()
}

/// Postgres, following a [`Script`].
#[derive(Debug)]
pub struct Scripted {
    driver: PostgreSQL,
    script: Arc<Script>,
}

impl Scripted {
    pub fn new(url: &str) -> (Self, Arc<Script>) {
        let script = Arc::new(Script::default());
        (Self { driver: PostgreSQL::new(url).unwrap(), script: script.clone() }, script)
    }
}

#[async_trait::async_trait]
impl Driver for Scripted {
    fn url(&self) -> Cow<'_, str> {
        self.driver.url()
    }

    fn capability(&self) -> &'static Capability {
        self.driver.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        let connection = Some(self.driver.connect(cx).await?);
        Ok(Box::new(ScriptedConnection { connection, script: self.script.clone() }))
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.driver.reset_db().await
    }
}

#[derive(Debug)]
struct ScriptedConnection {
    /// Gone once the connection broke.
    connection: Option<Box<dyn Connection>>,

    script: Arc<Script>,
}

fn lost() -> toasty_core::Error {
    toasty_core::Error::connection_lost(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "the test cut the line",
    ))
}

impl ScriptedConnection {
    fn connected(&mut self) -> toasty_core::Result<&mut Box<dyn Connection>> {
        self.connection.as_mut().ok_or_else(lost)
    }
}

#[async_trait::async_trait]
impl Connection for ScriptedConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let fault = self.script.next(&op);
        if fault == Some(Fault::Pause(When::Before)) {
            self.script.pause().await;
        }

        if fault == Some(Fault::Break(When::Before)) {
            self.connection = None;
        }

        let response = self.connected()?.exec(schema, op).await;
        if fault == Some(Fault::Pause(When::After)) {
            self.script.pause().await;
        }

        if fault == Some(Fault::Break(When::After)) {
            self.connection = None;
            return Err(lost());
        }

        response
    }

    fn is_valid(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| c.is_valid())
    }

    async fn ping(&mut self) -> toasty_core::Result<()> {
        self.connected()?.ping().await
    }

    async fn push_schema(&mut self, schema: &Schema) -> toasty_core::Result<()> {
        self.connected()?.push_schema(schema).await
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        self.connected()?.applied_migrations().await
    }

    async fn apply_migration(&mut self, id: u64, name: &str, migration: &Migration) -> toasty_core::Result<()> {
        self.connected()?.apply_migration(id, name, migration).await
    }
}

// ---------------------------------------------------------------------------
// the database

/// A database for one test, dropped at its end.
pub struct Database {
    server: String,
    name: String,
    pub url: String,
}

/// Runs `sql` with `psql`; its output without decoration.
pub fn psql(url: &str, sql: &str) -> String {
    let out = std::process::Command::new("psql")
        .args([url, "-v", "ON_ERROR_STOP=1", "-qtAc", sql])
        .output()
        .expect("psql is installed");

    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_string()
}

impl Database {
    pub fn new(name: &str, ddl: &str) -> Self {
        let server = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

        let name = format!("rumble_rs_test_host_{name}_{}", std::process::id());
        psql(&server, &format!("drop database if exists {name} with (force)"));
        psql(&server, &format!("create database {name}"));

        let url = format!("{}/{name}", &server[..server.rfind('/').unwrap()]);
        let database = Self { server, name, url };
        database.sql(ddl);
        database
    }

    /// Runs `sql` on a connection of its own.
    pub fn sql(&self, sql: &str) -> String {
        psql(&self.url, sql)
    }

    /// The lines `sql` answers.
    pub fn lines(&self, sql: &str) -> Vec<String> {
        self.sql(sql).lines().map(String::from).collect()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        psql(&self.server, &format!("drop database if exists {} with (force)", self.name));
    }
}

// ---------------------------------------------------------------------------
// users and their posts

#[derive(Debug, toasty::Model)]
#[table = "users"]
pub struct User {
    #[key]
    pub id: String,
    pub name: String,
    #[has_many(pair = owner)]
    pub posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "posts"]
pub struct Post {
    #[key]
    pub id: String,
    pub title: String,
    pub published: bool,
    #[index]
    pub owner_id: String,
    #[belongs_to(key = owner_id, references = id)]
    pub owner: toasty::Deferred<User>,
}

pub const BLOG: &str = "
    create table users (id text primary key, name text not null);
    create table posts (id text primary key, title text not null, published bool not null,
        owner_id text not null references users (id));
    insert into users values ('u1', 'Ada'), ('u2', 'Bob');
    insert into posts values ('p1', 'A1', true, 'u1'), ('p2', 'A2', false, 'u1'), ('p3', 'B1', false, 'u2');";

/// Users and posts over `driver`, readable by everyone, with their queries.
pub async fn blog(driver: impl Driver, runtime: Runtime) -> Builder {
    let mut db = toasty::Db::builder();
    db.models(toasty::models!(User, Post));

    let db = db.build(rumble::engine::sql_bridge::Bridge(driver)).await.unwrap();
    let mut b = Builder::new(db, runtime).unwrap();

    // asks the database in the background, whenever it gets to run: a script
    // would count that statement
    b.missing_index_warnings = false;

    for (model, name) in [("user", "User"), ("post", "Post")] {
        let id = b.model(model).unwrap();
        b.abilities.allow(id, vec!["read".into()]);
        b.schema.objects.push(ObjectConfig::new(id, name));
        b.schema.queries.push(QueryConfig::new(id));
    }

    b
}

/// A session of a caller without a context.
pub fn session(r: &Engine) -> Arc<Session> {
    r.session(Arc::new(()))
}

/// Runs `query`; its whole response.
pub async fn execute(r: &Engine, query: &str) -> Json {
    serde_json::to_value(r.execute(session(r), query).await).unwrap()
}

/// Runs `query`, expecting no errors; its data.
pub async fn data(r: &Engine, query: &str) -> Json {
    let mut response = execute(r, query).await;
    assert_eq!(response.get("errors"), None, "{query}");
    response["data"].take()
}

/// The results of a subscription, as JSON.
pub fn subscribe(r: &Engine, query: &str) -> mpsc::UnboundedReceiver<Json> {
    let results = r.execute_stream(session(r), query);
    follow(results.map(|response| serde_json::to_value(response).unwrap()).boxed())
}

/// A row as the engine takes it.
pub fn object(value: Json) -> serde_json::Map<String, Json> {
    match value {
        Json::Object(object) => object,
        other => panic!("not an object: {other}"),
    }
}

/// A draft of `owner`.
pub fn draft(id: &str, owner: &str) -> serde_json::Map<String, Json> {
    object(json!({ "id": id, "title": format!("title of {id}"), "published": false, "ownerId": owner }))
}
