//! Measures the API with many tables made at runtime. Not a test: run it with
//! `cargo test --release --all-features --test runtime_perf -- --ignored --nocapture`.

mod support;

use std::sync::Arc;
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

/// How many lead to `users`: Postgres looks at each of them when a user is
/// deleted, which takes seconds.
const WITH_REFERENCE: usize = 10_000;

fn table(i: usize) -> String {
    let references = if i < WITH_REFERENCE { "references users" } else { "" };
    format!(
        "create table reports.report_{i} (id int primary key, title text not null, amount numeric, day date, at timestamptz,
            open boolean, note text, tags text[], doc jsonb, author_id int {references});"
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
        let rounds = 50;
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

fn read(i: usize) -> String {
    let author = if i < WITH_REFERENCE { "author { name }" } else { "" };
    format!("{{ report{i} {{ id title {author} }} }}")
}

/// Fifty models of an app, as many as a larger one has.
mod fixed {
    macro_rules! models {
        ($($module:ident $table:literal),*) => {
            $(pub mod $module {
                #[derive(Debug, toasty::Model)]
                #[table = $table]
                pub struct $module {
                    #[key]
                    id: i32,
                    title: String,
                    amount: Option<i64>,
                    note: Option<String>,
                    is_open: bool,
                    kind: String,
                    count: i32,
                    size: f64,
                    place: Option<String>,
                    author_id: Option<i32>,
                }
            })*

            pub fn all() -> toasty::ModelSet {
                toasty::models!(super::super::User, $($module::$module),*)
            }

            pub fn implement(r: &rumble::Rumble) {
                $(
                    r.abilities::<$module::$module>().allow(["read", "update"]);
                    r.implement_object::<$module::$module>();
                    r.implement_query::<$module::$module>();
                )*
            }

            pub const TABLES: &[&str] = &[$($table),*];
        };
    }

    #[allow(non_camel_case_types, non_snake_case, dead_code, clippy::wrong_self_convention)]
    mod made {
        models!(M0 "fixed_0", M1 "fixed_1", M2 "fixed_2", M3 "fixed_3", M4 "fixed_4", M5 "fixed_5", M6 "fixed_6", M7 "fixed_7", M8 "fixed_8", M9 "fixed_9", M10 "fixed_10", M11 "fixed_11", M12 "fixed_12", M13 "fixed_13", M14 "fixed_14", M15 "fixed_15", M16 "fixed_16", M17 "fixed_17", M18 "fixed_18", M19 "fixed_19", M20 "fixed_20", M21 "fixed_21", M22 "fixed_22", M23 "fixed_23", M24 "fixed_24", M25 "fixed_25", M26 "fixed_26", M27 "fixed_27", M28 "fixed_28", M29 "fixed_29", M30 "fixed_30", M31 "fixed_31", M32 "fixed_32", M33 "fixed_33", M34 "fixed_34", M35 "fixed_35", M36 "fixed_36", M37 "fixed_37", M38 "fixed_38", M39 "fixed_39", M40 "fixed_40", M41 "fixed_41", M42 "fixed_42", M43 "fixed_43", M44 "fixed_44", M45 "fixed_45", M46 "fixed_46", M47 "fixed_47", M48 "fixed_48", M49 "fixed_49");
    }

    pub use made::*;
}

async fn start_large(database: &Database) -> Rumble {
    let schema = RuntimeSchema::new("reports").every(None).keep(500).listen(&database.url);
    rumble::rumble()
        .models(fixed::all())
        .driver(PostgreSQL::new(&database.url).unwrap())
        .context(|_| async { Ok(Me { looks_up: false }) })
        .expose_errors(true)
        .missing_index_warnings(false)
        .runtime_schema(schema.rules(|_: Arc<Me>, access| async move { Ok(vec![access.all()]) }))
        .configure(|r| {
            r.abilities::<User>().allow(["read", "update"]);
            r.implement_object::<User>();
            r.implement_query::<User>();
            r.mutation_field("rename").returns("String").resolve(|r: Resolve<Me>| async move {
                let one = User::filter(User::fields().id().eq(1));
                Ok(r.guarded.update_one(one, |user| user.name("Ada")).await?.name)
            });
            fixed::implement(r);
        })
        .connect()
        .await
        .unwrap()
}

/// Makes the tables of `thousands_of_tables`, or those still missing.
fn make_tables(database: &Database, count: usize) {
    let there: usize = database.sql("select count(*) from pg_tables where schemaname = 'reports'").parse().unwrap();
    let begin = Instant::now();
    // one transaction can't hold the locks of all
    for first in (there..count).step_by(500) {
        database.sql(&(first..count.min(first + 500)).map(table).collect::<String>());
    }

    if count > there {
        println!("CREATE TABLE: {:?} each", begin.elapsed() / (count - there) as u32);
    }
}

fn spread(mut times: Vec<Duration>) -> String {
    times.sort();
    let at = |part: usize| times[(times.len() * part / 100).min(times.len() - 1)];
    format!("median {:?}, 95 % {:?}, slowest {:?}", at(50), at(95), at(100))
}

/// How the API does with `TABLES` tables (1000 without). The database stays, as
/// making it takes longer than the rest.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn thousands_of_tables() {
    use futures_util::StreamExt;

    let count: usize = std::env::var("TABLES").map_or(1000, |count| count.parse().unwrap());
    let fixed: String = fixed::TABLES
        .iter()
        .map(|name| {
            format!(
                "create table {name} (id int primary key, title text not null, amount bigint, note text,
                is_open boolean not null, kind text not null, count int not null, size float8 not null, place text,
                author_id int);"
            )
        })
        .collect();
    let sql = format!(
        "create table users (id int primary key, name text not null); insert into users values (1, 'Ada');
        {fixed} create schema reports;"
    );
    let database = Database::kept("runtime_many", &sql);
    make_tables(&database, count);

    let before = memory();
    let begin = Instant::now();
    let r = start_large(&database).await;
    println!("== {count} tables: start {:?}, memory {before} -> {} MB", begin.elapsed(), memory());
    assert_eq!(r.runtime_tables().0, count);
    tokio::time::sleep(Duration::from_millis(3000)).await;

    let begin = Instant::now();
    r.refresh_schema().await.unwrap();
    println!("look at all tables: {:?}", begin.elapsed());
    println!("look at one: {:?}", median(20, || async { drop(r.refresh_tables(["report_1"]).await.unwrap()) }).await);

    let run = |ask: String| {
        let r = &r;
        async move {
            let begin = Instant::now();
            data(r, me(false), &ask).await;
            begin.elapsed()
        }
    };

    let some = |i: usize| i * 7919 % count;
    let mut first = Vec::new();
    for i in 0..300 {
        first.push(run(read(some(i))).await);
    }

    println!("first read of a table: {}; memory {} MB", spread(first), memory());
    let mut again = Vec::new();
    for i in 0..300 {
        again.push(run(read(some(i))).await);
    }

    println!("another read of it: {}", spread(again));
    println!(
        "a read of a model: {:?}",
        median(200, || async {
            let _ = run("{ users { name } }".into()).await;
        })
        .await
    );
    println!(
        "guarded update of a model: {:?}",
        median(50, || async {
            let _ = run("mutation { rename }".into()).await;
        })
        .await
    );

    let connections = || database.sql("select count(*) from pg_stat_activity where datname = current_database()");
    for i in 300..700 {
        run(format!("{{ report{} {{ id }} }}", some(i))).await;
    }

    println!("{:?} (tables, small APIs); memory {} MB, connections {}", r.runtime_tables(), memory(), connections());

    let mut open = Vec::new();
    for i in 0..200 {
        let ask = format!("subscription {{ report{} {{ id }} }}", some(i));
        let mut events = r.execute_stream(r.session(me(false)), ask);
        assert!(events.next().await.unwrap().errors.is_empty());
        open.push(events);
    }

    let (t, column) = (some(5), std::process::id());
    let begin = Instant::now();
    database.sql(&format!(
        "begin; alter table reports.report_{t} add column if not exists c{column} int;
        notify rumble_schema, 'report_{t}'; commit"
    ));
    let altered = begin.elapsed();
    let last = open[5].next().await.unwrap();
    assert!(!last.errors.is_empty());
    println!(
        "a changed table: its subscription ended {:?} after the change began ({altered:?} of it psql)",
        begin.elapsed()
    );
    let others = open.iter_mut().enumerate().filter(|(i, _)| *i != 5);
    for (_, events) in others.take(20) {
        assert!(tokio::time::timeout(Duration::from_millis(5), events.next()).await.is_err());
    }

    println!("200 subscriptions: memory {} MB, connections {}", memory(), connections());
    drop(open);

    for (what, ask) in [
        ("first page of tables", "{ runtimeTables }"),
        ("search", r#"{ runtimeTables(search: "99", limit: 50) }"#),
        ("describe one", r#"{ describeRuntimeTables(names: ["report1"]) }"#),
        ("read one as JSON", r#"{ readRuntimeTable(name: "report1") }"#),
    ] {
        println!(
            "{what}: {:?}",
            median(20, || async {
                let _ = run(ask.into()).await;
            })
            .await
        );
    }

    // pairs that no other request asks for, from eight clients
    let begin = Instant::now();
    let clients = (0..8).map(|client| {
        let r = r.clone();
        tokio::spawn(async move {
            let mut times = Vec::new();
            for i in 0..50 {
                let (a, b) = ((client * 977 + i * 7919) % count, (client * 31 + i * 104_729 + 1) % count);
                let ask = format!("{{ report{a} {{ id }} report{b} {{ id }} }}");
                let begin = Instant::now();
                r.execute(r.session(me(false)), ask.as_str()).await;
                times.push(begin.elapsed());
            }

            times
        })
    });

    let times = futures_util::future::join_all(clients).await.into_iter().flat_map(Result::unwrap).collect::<Vec<_>>();
    println!("400 new pairs from 8 clients in {:?}: {}", begin.elapsed(), spread(times));
    println!("at the end: memory {} MB, connections {}", memory(), connections());
}
