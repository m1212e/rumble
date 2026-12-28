//! Writes whose connection breaks, or whose caller goes away, at any one of
//! their statements. What is stored and what is announced have to agree, no
//! transaction may stay open, and the next write has to work. Against
//! Postgres: DATABASE_URL or the local dev database.

#[path = "common/host.rs"]
mod host;

use std::sync::{Arc, Mutex};

use host::{DEADLINE, Database, Fault, MISSING, Post, Script, Scripted, When, blog, draft, object, session};
use rumble_core::{Engine, Error, Grant, Rule, Session};
use serde_json::json;
use toasty::schema::Model as _;
use toasty_driver_postgresql::PostgreSQL;

/// The posts before every write.
const BEFORE: [&str; 3] = ["p1 A1", "p2 A2", "p3 B1"];

/// A blog whose driver follows a script. Everyone may write u1's posts.
struct Blog {
    r: Engine,
    script: Arc<Script>,
    announced: Arc<Mutex<Vec<String>>>,

    /// Connections the script doesn't touch.
    direct: toasty::Db,

    db: Database,
}

async fn open(name: &str) -> Blog {
    let db = Database::new(name, host::BLOG);
    let (driver, script) = Scripted::new(&db.url);
    let mut b = blog(driver, tokio_runtime()).await;
    let posts = b.model("post").unwrap();
    let rule = b.abilities.allow(posts, vec!["create".into(), "update".into(), "delete".into()]);
    let own = Grant { filter: Some(Post::fields().owner_id().eq("u1").into()), ..Default::default() };
    b.abilities.set(rule, Rule::Static(own));

    let announced = Arc::new(Mutex::new(vec![]));
    let log = announced.clone();
    b.on_change = Some(Arc::new(move |change: &str| log.lock().unwrap().push(sorted(change))));

    let mut direct = toasty::Db::builder();
    direct.models(toasty::models!(host::User, Post));
    let direct = direct.build(PostgreSQL::new(&db.url).unwrap()).await.unwrap();
    let blog = Blog { r: b.finish().unwrap(), script, announced, direct, db };

    // the first delete asks for the foreign keys: not a statement the tests count
    host::session(&blog.r).delete(Post::id(), rumble_core::filter::never(), "delete").await.unwrap();
    blog
}

fn tokio_runtime() -> rumble_core::Runtime {
    rumble_core::Runtime::new(|task| drop(tokio::spawn(task)), |time| Box::pin(tokio::time::sleep(time)))
}

/// An announcement with its keys in order, `post insert n1 n2`.
fn sorted(change: &str) -> String {
    let parts: Vec<&str> = change.splitn(3, ';').collect();
    let mut keys: Vec<String> = serde_json::from_str(parts[2]).unwrap();
    keys.sort();
    format!("{} {} {}", parts[0], parts[1], keys.join(" "))
}

impl Blog {
    async fn run(&self, sql: &str) {
        let mut direct = self.direct.clone();
        let done = tokio::time::timeout(DEADLINE, toasty::sql::statement(sql).exec(&mut direct));
        done.await.unwrap_or_else(|_| panic!("a transaction on the posts stays open: {sql}")).unwrap();
    }

    /// The posts, once every transaction that touched them is over.
    async fn stored(&self) -> Vec<String> {
        self.run("do $$ begin lock table posts in access exclusive mode; end $$").await;
        let posts = Post::all().exec(&mut self.direct.clone()).await.unwrap();
        let mut rows: Vec<String> = posts.iter().map(|post| format!("{} {}", post.id, post.title)).collect();
        rows.sort();
        rows
    }

    fn announced(&self) -> Vec<String> {
        self.announced.lock().unwrap().clone()
    }

    async fn reset(&self) {
        self.script.start(None);
        self.run("delete from posts").await;
        self.run("insert into posts values ('p1','A1',true,'u1'), ('p2','A2',false,'u1'), ('p3','B1',false,'u2')")
            .await;
        self.announced.lock().unwrap().clear();
    }

    /// The statements of `write` when all goes well.
    async fn statements(&self, write: Write, s: &Session) -> Vec<String> {
        self.script.start(None);
        write.run(s).await.unwrap();
        self.script.statements()
    }

    /// Runs `write` until it pauses at a statement, and drops it there.
    async fn abandon(&self, write: Write, s: &Arc<Session>, at: usize, when: When) {
        self.script.start(Some((at, Fault::Pause(when))));
        let s = s.clone();
        let running = tokio::spawn(async move { write.run(&s).await.map(drop) });
        self.script.paused().await;
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        self.script.go_on();
    }

    /// No connection of this database is left inside a transaction.
    async fn all_transactions_ended(&self) {
        let open = "select count(*) from pg_stat_activity
            where datname = current_database() and state like 'idle in transaction%'";
        host::eventually("no transaction is open", || self.db.sql(open) == "0").await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Insert,
    Update,
    Delete,
}

impl Write {
    const ALL: [Self; 3] = [Self::Insert, Self::Update, Self::Delete];

    async fn run(self, s: &Session) -> Result<usize, Error> {
        let own = Post::fields().owner_id().eq("u1").into();
        let rows = match self {
            Self::Insert => s.insert(Post::id(), &[draft("n1", "u1"), draft("n2", "u1")], "create").await?,
            Self::Update => s.update(Post::id(), own, &object(json!({ "title": "new" })), "update").await?,
            Self::Delete => s.delete(Post::id(), own, "delete").await?,
        };

        Ok(rows.len())
    }

    /// The posts after it ran on [`BEFORE`].
    fn stored(self) -> Vec<String> {
        let posts: &[&str] = match self {
            Self::Insert => &["n1 title of n1", "n2 title of n2", "p1 A1", "p2 A2", "p3 B1"],
            Self::Update => &["p1 new", "p2 new", "p3 B1"],
            Self::Delete => &["p3 B1"],
        };

        posts.iter().map(|post| post.to_string()).collect()
    }

    fn announced(self) -> &'static str {
        match self {
            Self::Insert => "post insert n1 n2",
            Self::Update => "post update p1 p2",
            Self::Delete => "post delete p1 p2",
        }
    }
}

/// `posts` with one more, in order.
fn and(mut posts: Vec<String>, more: &[&str]) -> Vec<String> {
    posts.extend(more.iter().map(|post| post.to_string()));
    posts.sort();
    posts
}

async fn insert(s: &Session, id: &str) -> Result<(), Error> {
    s.insert(Post::id(), &[draft(id, "u1")], "create").await.map(drop)
}

const BOTH: [When; 2] = [When::Before, When::After];

// ---------------------------------------------------------------------------
// the connection breaks

#[tokio::test(flavor = "multi_thread")]
async fn a_write_whose_connection_breaks_leaves_nothing_behind() {
    let blog = open("break").await;
    for write in Write::ALL {
        blog.reset().await;
        let statements = blog.statements(write, &session(&blog.r)).await;
        assert_eq!((&*statements[0], &*statements[statements.len() - 1]), ("begin", "commit"), "{statements:?}");

        for (at, statement) in statements.iter().enumerate() {
            for when in BOTH {
                // without the answer to `commit` nobody knows whether it happened
                if (statement.as_str(), when) == ("commit", When::After) {
                    continue;
                }

                let case = format!("{write:?}, broken {when:?} {statement} ({at})");
                blog.reset().await;
                blog.script.start(Some((at, Fault::Break(when))));
                let broken = write.run(&session(&blog.r)).await;
                assert!(broken.is_err(), "{case}: {broken:?}");
                assert_eq!(blog.stored().await, BEFORE, "{case}");

                write.run(&session(&blog.r)).await.unwrap_or_else(|e| panic!("{case}, the next write: {e}"));
                assert_eq!(blog.stored().await, write.stored(), "{case}, the next write");
                assert_eq!(blog.announced(), [write.announced()], "{case}, only the next write");
            }
        }
    }

    blog.all_transactions_ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_whose_connection_breaks_leaves_nothing_behind() {
    let blog = open("break_tx").await;
    for write in Write::ALL {
        blog.reset().await;
        let tx = session(&blog.r).begin().await.unwrap();
        let statements = blog.statements(write, tx.session()).await;
        tx.rollback().await.unwrap();
        assert!(statements.len() > 3, "{statements:?}");

        for (at, statement) in statements.iter().enumerate() {
            for when in BOTH {
                let case = format!("{write:?}, broken {when:?} {statement} ({at})");
                blog.reset().await;
                let tx = session(&blog.r).begin().await.unwrap();
                insert(tx.session(), "n0").await.unwrap();

                blog.script.start(Some((at, Fault::Break(when))));
                let broken = write.run(tx.session()).await;
                assert!(broken.is_err(), "{case}: {broken:?}");
                assert!(tx.commit().await.is_err(), "{case}: the transaction committed");
                assert_eq!(blog.stored().await, BEFORE, "{case}");

                insert(&session(&blog.r), "next").await.unwrap_or_else(|e| panic!("{case}, the next write: {e}"));
                assert_eq!(blog.announced(), ["post insert next"], "{case}, only the next write");
            }
        }
    }

    blog.all_transactions_ended().await;
}

/// Postgres answers `COMMIT` with `ROLLBACK` when a statement of the
/// transaction failed before. The engine doesn't look at the answer, so the
/// commit succeeds and announces a post that was never stored.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "the commit succeeded, but Postgres rolled back")]
async fn a_commit_that_postgres_turns_into_a_rollback_fails() {
    let blog = open("swallowed").await;
    let tx = session(&blog.r).begin().await.unwrap();
    insert(tx.session(), "n1").await.unwrap();

    // the host goes on after its own statement failed
    let twice = toasty::sql::statement("insert into users values ('u1', 'again')").exec(&mut tx.db()).await;
    assert!(twice.unwrap_err().to_string().contains("duplicate key"));

    let committed = tx.commit().await;
    assert_eq!(blog.stored().await, BEFORE);
    assert!(committed.is_err(), "the commit succeeded, but Postgres rolled back; announced: {:?}", blog.announced());
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_go_on_after_the_server_closed_every_connection() {
    let blog = open("restart").await;
    insert(&session(&blog.r), "n1").await.unwrap();

    // several transactions at once leave several idle connections
    let s = session(&blog.r);
    let (a, b, c) = tokio::join!(s.begin(), s.begin(), s.begin());
    for tx in [a, b, c] {
        tx.unwrap().commit().await.unwrap();
    }

    let others = "from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid()";
    let closed: usize = blog.db.sql(&format!("select count(pg_terminate_backend(pid)) {others}")).parse().unwrap();
    assert!(closed >= 3, "{closed} connections");
    host::eventually("the connections are closed", || blog.db.sql(&format!("select count(*) {others}")) == "0").await;

    // the driver hears of it on its own time; from then on writes work
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while let Err(e) = insert(&session(&blog.r), "n2").await {
        assert!(tokio::time::Instant::now() < deadline, "{e}");
    }

    for id in ["n3", "n4", "n5", "n6"] {
        insert(&session(&blog.r), id).await.unwrap();
    }

    let ids = blog.db.lines("select id from posts order by id");
    assert_eq!(ids, ["n1", "n2", "n3", "n4", "n5", "n6", "p1", "p2", "p3"]);
}

// ---------------------------------------------------------------------------
// the caller goes away

/// Checks an abandoned `write` that was tried on [`BEFORE`] and the
/// posts `others`: it happened entirely and is announced, or not at all.
async fn entirely_or_not_at_all(blog: &Blog, write: Write, others: &[&str], case: &str) {
    let stored = blog.stored().await;
    let nothing = and(BEFORE.map(String::from).to_vec(), others);
    let happened = stored == and(write.stored(), others);
    assert!(happened || stored == nothing, "{case}: {stored:?}");

    // the next write's announcement comes last
    insert(&session(&blog.r), "next").await.unwrap_or_else(|e| panic!("{case}, the next write: {e}"));
    let mut announced = blog.announced();
    announced.retain(|change| !others.iter().any(|post| change.contains(&post[..2])));
    let expected = if happened { vec![write.announced(), "post insert next"] } else { vec!["post insert next"] };
    assert_eq!(announced, expected, "{case}: stored is {stored:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_whose_caller_goes_away_happens_entirely_or_not_at_all() {
    let blog = open("abandon").await;
    for write in Write::ALL {
        blog.reset().await;
        let statements = blog.statements(write, &session(&blog.r)).await;
        for (at, statement) in statements.iter().enumerate() {
            for when in BOTH {
                // has a test of its own below
                if (statement.as_str(), when) == ("commit", When::After) {
                    continue;
                }

                blog.reset().await;
                blog.abandon(write, &session(&blog.r), at, when).await;
                let case = format!("{write:?}, abandoned {when:?} {statement} ({at})");
                entirely_or_not_at_all(&blog, write, &[], &case).await;
            }
        }
    }

    blog.all_transactions_ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_goes_on_after_the_caller_of_one_write_went_away() {
    let blog = open("abandon_tx").await;
    for write in Write::ALL {
        blog.reset().await;
        let tx = session(&blog.r).begin().await.unwrap();
        let statements = blog.statements(write, tx.session()).await;
        tx.rollback().await.unwrap();

        for (at, statement) in statements.iter().enumerate() {
            for when in BOTH {
                let case = format!("{write:?}, abandoned {when:?} {statement} ({at})");
                blog.reset().await;
                let tx = session(&blog.r).begin().await.unwrap();
                blog.abandon(write, tx.session(), at, when).await;

                insert(tx.session(), "x1").await.unwrap_or_else(|e| panic!("{case}, the next write: {e}"));
                tx.commit().await.unwrap_or_else(|e| panic!("{case}, the commit: {e}"));
                entirely_or_not_at_all(&blog, write, &["x1 title of x1"], &case).await;
                assert!(blog.announced().contains(&"post insert x1".to_string()), "{case}: {:?}", blog.announced());
            }
        }
    }

    blog.all_transactions_ended().await;
}

/// A caller that goes away while Postgres answers the `COMMIT` takes the
/// announcement along: the post is stored, and no subscription hears of it.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "stored, but never announced")]
async fn a_write_whose_caller_goes_away_during_the_commit_is_announced() {
    let blog = open("abandon_commit").await;
    let statements = blog.statements(Write::Insert, &session(&blog.r)).await;
    let commit = statements.iter().position(|statement| statement == "commit").unwrap();
    blog.reset().await;

    blog.abandon(Write::Insert, &session(&blog.r), commit, When::After).await;
    assert_eq!(blog.stored().await, Write::Insert.stored());

    let announced = async {
        while blog.announced().is_empty() {
            tokio::task::yield_now().await;
        }
    };

    assert!(tokio::time::timeout(MISSING, announced).await.is_ok(), "stored, but never announced");
    assert_eq!(blog.announced(), [Write::Insert.announced()]);
}

// ---------------------------------------------------------------------------
// the row changes between two statements

/// The rows of an update are picked with the caller's filter and then written
/// by their keys, so a row somebody else claimed meanwhile is claimed again.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "both callers claimed the post")]
async fn only_one_of_two_callers_claims_a_row() {
    async fn claim(s: Arc<Session>, by: &'static str) -> usize {
        let open = Post::fields().id().eq("p2").and(Post::fields().published().eq(false)).into();
        let set = object(json!({ "published": true, "title": by }));
        s.update(Post::id(), open, &set, "update").await.map_or(0, |rows| rows.len())
    }

    let blog = open("claim").await;
    let statements = blog.statements(Write::Update, &session(&blog.r)).await;
    let update = statements.iter().position(|statement| statement == "update").unwrap();
    blog.reset().await;

    blog.script.start(Some((update, Fault::Pause(When::Before))));
    let slow = tokio::spawn(claim(session(&blog.r), "slow"));
    blog.script.paused().await;
    assert_eq!(claim(session(&blog.r), "quick").await, 1);
    assert_eq!(blog.db.sql("select title from posts where id = 'p2'"), "quick");

    blog.script.go_on();
    let slow = slow.await.unwrap();
    assert_eq!((slow, blog.stored().await[1].as_str()), (0, "p2 quick"), "both callers claimed the post");
}

/// A delete doesn't look at how many rows went. One whose row left the
/// caller's reach in between answers the row and announces that it is gone.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "announced as deleted, but still there")]
async fn a_delete_is_announced_only_for_rows_that_are_gone() {
    let blog = open("moved").await;
    let statements = blog.statements(Write::Delete, &session(&blog.r)).await;
    let delete = statements.iter().position(|statement| statement == "delete").unwrap();
    blog.reset().await;

    blog.script.start(Some((delete, Fault::Pause(When::Before))));
    let s = session(&blog.r);
    let deleting =
        tokio::spawn(async move { s.delete(Post::id(), Post::fields().id().eq("p1").into(), "delete").await });
    blog.script.paused().await;
    // somebody gives the post to u2, whose posts nobody may delete
    blog.run("update posts set owner_id = 'u2' where id = 'p1'").await;
    blog.script.go_on();

    let answer = deleting.await.unwrap();
    assert_eq!(blog.stored().await, BEFORE);
    insert(&session(&blog.r), "next").await.unwrap();
    assert_eq!(blog.announced(), ["post insert next"], "announced as deleted, but still there: {answer:?}");
}
