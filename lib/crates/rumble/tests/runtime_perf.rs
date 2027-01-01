//! Measures the API with many tables made at runtime. Not a test: run it with
//! `cargo test --release --all-features --test runtime_perf -- --ignored --nocapture`.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rumble::{Access, Ctx, Error, Grant, Resolve, Rumble, RuntimeSchema};
use serde_json::json;
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "users"]
struct User {
    #[key]
    id: i32,
    name: String,
}

#[derive(Debug, toasty::Model)]
#[table = "permissions"]
struct Permission {
    #[key]
    id: i32,
    #[index]
    report: String,
    action: String,
}

/// Whether the rule asks the database.
struct Me {
    looks_up: bool,
}

fn me(looks_up: bool) -> Ctx {
    Arc::new(Me { looks_up })
}

fn table(i: usize) -> String {
    format!(
        "create table reports.report_{i} (id int primary key, title text not null, amount numeric, day date, at timestamptz,
            open boolean, note text, tags text[], doc jsonb, author_id int references users);"
    )
}

async fn rules(db: toasty::Db, me: Arc<Me>, access: Access) -> Result<Vec<Grant>, Error> {
    if !me.looks_up {
        return Ok(vec![access.all()]);
    }

    let of_table = Permission::fields().report().eq(access.table());
    let wanted = of_table.and(Permission::fields().action().eq(access.action()));
    let found = Permission::filter(wanted).exec(&mut db.clone()).await?;
    Ok(found.iter().map(|_| access.all()).collect())
}

async fn start(database: &Database, schema: RuntimeSchema) -> Rumble {
    let db = toasty::Db::builder()
        .models(toasty::models!(Permission))
        .max_pool_size(4)
        .build(PostgreSQL::new(&database.url).unwrap())
        .await
        .unwrap();

    rumble::rumble()
        .models(toasty::models!(User))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .context(|_| async { Ok(Me { looks_up: false }) })
        .expose_errors(true)
        .missing_index_warnings(false)
        .runtime_schema(schema.rules(move |me: Arc<Me>, access| rules(db.clone(), me, access)))
        .configure(|r| {
            r.abilities::<User>().allow(["read", "update"]);
            r.implement_object::<User>();
            r.implement_query::<User>();
            r.mutation_field("rename").returns("String").resolve(|r: Resolve<Me>| async move {
                let one = User::filter(User::fields().id().eq(1));
                Ok(r.guarded.update_one(one, |user| user.name("Ada")).await?.name)
            });
        })
        .connect()
        .await
        .unwrap()
}

/// The median of `runs`.
async fn median<F: Future<Output = ()>>(runs: usize, run: impl Fn() -> F) -> Duration {
    let mut times = Vec::new();
    for _ in 0..runs {
        let start = Instant::now();
        run().await;
        times.push(start.elapsed());
    }

    times.sort();
    times[runs / 2]
}

fn memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmRSS")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn many_tables() {
    for count in [0, 10, 100, 300] {
        let sql = "create table users (id int primary key, name text not null); insert into users values (1, 'Ada');
            create table permissions (id serial primary key, report text not null, action text not null);
            create index on permissions (report); create schema reports;";
        let database = Database::new("runtime_perf", sql);
        database.sql(&(0..count).map(table).collect::<String>());
        database.sql(
            "insert into permissions (report, action) select 'report_' || i, 'read' from generate_series(0, 400) i",
        );

        let before = memory();
        let begin = Instant::now();
        let r = start(&database, RuntimeSchema::new("reports").every(None).listen(&database.url)).await;
        println!("\n== {count} tables: start {:?}, memory {before} -> {} MB", begin.elapsed(), memory());

        let same = median(20, || async { assert!(!r.refresh_schema().await.unwrap().changed) }).await;
        println!("look for changes: {same:?}");

        let rename = median(100, || async { drop(data(&r, me(false), "mutation { rename }").await) }).await;
        println!("guarded update: {rename:?}");

        // connects only once the listener is there
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut waits = Vec::new();
        for i in 1000..1005 {
            database.sql(&format!("insert into permissions (report, action) values ('report_{i}', 'read')"));
            let begin = Instant::now();
            r.raw(&format!("do $$ begin {} notify rumble_schema; end $$", table(i))).await.unwrap();
            let made = begin.elapsed();
            let ask = format!("{{ report{i} {{ id }} }}");
            while !r.execute(r.session(me(true)), ask.as_str()).await.errors.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }

            waits.push((begin.elapsed(), made));
        }

        println!("from CREATE TABLE to its first rows (of it, the CREATE itself): {waits:?}");

        database.sql("insert into reports.report_1000 (id, title) select i, 'x' from generate_series(1, 20) i");
        let ask = "{ report1000 { id title amount author { name } } }";
        let free = median(300, || async { drop(data(&r, me(false), ask).await) }).await;
        let looked_up = median(300, || async { drop(data(&r, me(true), ask).await) }).await;
        println!("a read: {free:?}, with permissions looked up: {looked_up:?}");

        let connections = || database.sql("select count(*) from pg_stat_activity where datname = current_database()");
        let (held, connected) = (memory(), connections());
        let rounds = if count == 300 { 20 } else { 50 };
        for i in 0..rounds {
            r.raw(&format!("alter table reports.report_1000 add column more_{i} int")).await.unwrap();
            r.refresh_schema().await.unwrap();
            data(&r, me(true), ask).await;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
        println!(
            "after {rounds} more changes: {held} -> {} MB, connections {connected} -> {}",
            memory(),
            connections()
        );
        assert_eq!(data(&r, me(true), "{ users { name } }").await, json!({ "users": [{ "name": "Ada" }] }));
    }
}

/// Whether what old versions of the API held is given back, and what each costs
/// that an open subscription keeps.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn old_versions() {
    use futures_util::StreamExt;

    let sql = "create table users (id int primary key, name text not null); insert into users values (1, 'Ada');
        create table permissions (id serial primary key, report text not null, action text not null);
        create schema reports;";
    let database = Database::new("runtime_versions", sql);
    database.sql(&(0..100).map(table).collect::<String>());
    let r = start(&database, RuntimeSchema::new("reports").every(None)).await;
    let connections = || database.sql("select count(*) from pg_stat_activity where datname = current_database()");
    let count = AtomicUsize::new(0);
    let change = || {
        let r = r.clone();
        let count = &count;
        async move {
            let sql = format!("alter table reports.report_0 add column c{} int", count.fetch_add(1, Ordering::Relaxed));
            r.raw(&sql).await.unwrap();
            r.refresh_schema().await.unwrap();
            data(&r, me(false), "{ report1 { id } }").await;
        }
    };

    for _ in 0..50 {
        change().await;
    }

    println!("50 changes: {} MB, {} connections", memory(), connections());
    for _ in 0..4 {
        let mut open = Vec::new();
        for _ in 0..20 {
            let mut events = r.execute_stream(r.session(me(false)), "subscription { report1 { id } }");
            events.next().await.unwrap();
            open.push(events);
            change().await;
        }

        println!("20 versions held by subscriptions: {} MB, {} connections", memory(), connections());
        drop(open);
        tokio::time::sleep(Duration::from_millis(500)).await;
        println!("after they ended: {} MB, {} connections", memory(), connections());
    }
}

/// How the API grows with thousands of tables, up to `TABLES` (1000 without).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn thousands_of_tables() {
    let count: usize = std::env::var("TABLES").map_or(1000, |count| count.parse().unwrap());
    let sql = "create table users (id int primary key, name text not null); insert into users values (1, 'Ada');
        create table permissions (id serial primary key, report text not null, action text not null);
        create schema reports;";
    let database = Database::new(&format!("runtime_many_{count}"), sql);
    // one transaction can't hold the locks of all
    for first in (0..count).step_by(500) {
        database.sql(&(first..count.min(first + 500)).map(table).collect::<String>());
    }

    let before = memory();
    let begin = Instant::now();
    let r = start(&database, RuntimeSchema::new("reports").every(None)).await;
    println!("== {count} tables: start {:?}, memory {before} -> {} MB", begin.elapsed(), memory());

    let begin = Instant::now();
    r.refresh_schema().await.unwrap();
    println!("look for changes: {:?}", begin.elapsed());

    let ask = "{ report1 { id title author { name } } }";
    let read = || async { drop(data(&r, me(false), ask).await) };
    println!("a read: {:?}", median(200, read).await);
    println!(
        "guarded update: {:?}",
        median(5, || async { drop(data(&r, me(false), "mutation { rename }").await) }).await
    );

    database.sql("alter table reports.report_0 add column more int");
    let begin = Instant::now();
    let refresh = tokio::spawn({
        let r = r.clone();
        async move { r.refresh_schema().await.unwrap() }
    });

    let mut times = Vec::new();
    while !refresh.is_finished() {
        let start = Instant::now();
        read().await;
        times.push(start.elapsed());
    }

    let took = begin.elapsed();
    times.sort();
    let (half, most) = (times[times.len() / 2], times[times.len() - 1]);
    println!("built again in {took:?}; reads meanwhile: median {half:?}, slowest {most:?}; memory {} MB", memory());
    println!("SDL: {} MB", r.sdl().len() / 1_000_000);
}
