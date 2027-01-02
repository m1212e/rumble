//! What keeps an app with tables made at runtime from harm: its rights are not in
//! the API and make sense before they are stored, and no caller can keep it busy.
//! Against Postgres: DATABASE_URL or the local dev database.

#[path = "support/runtime.rs"]
mod runtime;
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rumble::{Condition, Error, Rumble, RuntimeSchema, RuntimeTables, Stored, TableGrant, field};
use runtime::{LEAD, Me, SALES_REPORT, TABLES, call, error, me, permit, start};
use serde_json::json;
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

/// Who may read a table, as an app would keep it.
#[derive(Debug, toasty::Model)]
#[table = "rights"]
struct Right {
    #[key]
    id: i32,
    table_name: String,

    #[column(type = jsonb)]
    columns: Option<toasty::Json<Vec<String>>>,

    #[column(type = jsonb)]
    rows: Option<toasty::Json<Condition>>,
}

/// The same, in the schema of the tables made at runtime.
#[derive(Debug, toasty::Model)]
#[table = "reports\".\"rights"]
struct Inside {
    #[key]
    id: i32,
}

const RIGHTS: &str = "create table rights (id int primary key, table_name text, columns jsonb, rows jsonb);";

async fn connect(database: &Database, schema: RuntimeSchema) -> Result<Rumble, Error> {
    rumble::rumble()
        .models(toasty::models!(Right))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .context(|_| async { Ok(LEAD) })
        .runtime_schema(schema.every(None))
        .connect()
        .await
}

/// Rights in the table of the model.
fn stored_in<M: toasty::schema::Model + 'static>() -> RuntimeSchema {
    RuntimeSchema::new("reports", |_: Arc<Me>, _: RuntimeTables, _: Stored<M>| async { Ok(vec![]) })
}

fn problem<T>(result: Result<T, Error>) -> String {
    result.err().expect("it starts").message().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_not_start_when_rights_are_open() {
    let database = Database::new("runtime_open_rights", &format!("{TABLES}{RIGHTS}"));
    let inside = problem(connect(&database, stored_in::<Inside>()).await);
    assert!(inside.contains("\"reports.rights\" has the rights") && inside.contains("is in it"), "{inside}");

    type Show = fn(&Rumble);
    let shows: [(&str, Show); 4] = [
        ("implement_object", |r| {
            r.implement_object::<Right>();
        }),
        ("implement_query", |r| {
            r.implement_object::<Right>();
            r.implement_query::<Right>();
        }),
        ("a count", |r| {
            r.implement_count::<Right>();
        }),
        ("the field `mine`", |r| {
            r.implement_object::<Right>();
            r.query_field("mine").resolve(|_: rumble::Resolve<Me>| async { Ok::<Vec<Right>, Error>(vec![]) });
        }),
    ];
    type Allow = fn(&Rumble);
    let open: [Allow; 2] = [
        |r| drop(r.abilities::<Right>().allow("read")),
        |r| drop(r.abilities::<Right>().allow("read").columns(|right| right.id())),
    ];
    for (by, show) in shows {
        for allow in open {
            let r = connect(&database, stored_in::<Right>()).await.unwrap();
            show(&r);
            allow(&r);
            let shown = problem(r.build());
            assert!(shown.contains("\"public.rights\" has the rights") && shown.contains(by), "{by}: {shown}");
        }

        // where people manage the rights, the API has them for who may
        let r = connect(&database, stored_in::<Right>()).await.unwrap();
        show(&r);
        r.abilities::<Right>().allow("read").when(|me: &Me| Right::fields().table_name().eq(me.department));
        r.build().unwrap();
    }

    connect(&database, stored_in::<Right>()).await.unwrap().build().unwrap();
}

/// A condition goes into the database and comes back as what it was, and nothing else
/// comes out.
#[tokio::test(flavor = "multi_thread")]
async fn rights_have_types() {
    let database = Database::new("runtime_typed_rights", RIGHTS);
    let driver = PostgreSQL::new(&database.url).unwrap();
    let mut db = toasty::Db::builder().models(toasty::models!(Right)).build(driver).await.unwrap();
    let rows = field("author_id").to("name").eq("Bob").or(json!({ "id": { "eq": 1 } }));
    let right = Right::create().id(1).table_name("sales_q1").columns(toasty::Json(vec!["id".to_owned()]));
    right.rows(toasty::Json(rows.clone())).exec(&mut db).await.unwrap();

    let right = Right::filter_by_id(1).get(&mut db).await.unwrap();
    assert_eq!((right.rows.unwrap().0, right.columns.unwrap().0), (rows, vec!["id".to_owned()]));
    database.sql(r#"update rights set rows = '{"id": {"equals": 1}}'"#);
    let wrong = Right::filter_by_id(1).get(&mut db).await.unwrap_err().to_string();
    assert!(wrong.contains("compares nothing"), "{wrong}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_is_checked_before_it_is_stored() {
    let (_database, r) = start("checked", SALES_REPORT).await;
    let sales = || TableGrant::read("sales_q1");
    let north = || field("department").eq("north");
    let over = field("author_id").to("name").eq("Bob");
    for right in [sales(), sales().columns(["id", "net_revenue"]).when(north()), sales().when(over)] {
        r.check_grant(&right).await.unwrap();
    }

    for (wrong, problem) in [
        (TableGrant::read("salesQ1"), "there is no table \"salesQ1\""),
        (sales().columns(["id", "netRevenue"]), "\"netRevenue\", which `sales_q1` does not have"),
        (sales().when(field("departmant").eq("north")), "\"departmant\", which `sales_q1` does not have"),
        (sales().when(field("author_id").to("nam").eq("Bob")), "\"nam\", which `user` does not have"),
        (sales().when(field("title").to("name").eq("Bob")), "leads to none"),
        (sales().when(field("id").eq("one")), "is wrong about \"id\""),
        (sales().when(field("id").eq(None::<i32>)), "says nothing"),
    ] {
        let told = r.check_grant(&wrong).await.unwrap_err();
        assert!(told.message().contains(problem), "{wrong:?}: {told}");
        assert!(!told.is_internal(), "the app can answer with it");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tables_with_odd_names() {
    let sql = r#"
        create type reports."Kind ""of""" as enum ('good', 'bad');
        create table reports.kinds (id int primary key, kind reports."Kind ""of""", kinds reports."Kind ""of"""[]);
        insert into reports.kinds values (1, 'good', '{bad}'), (2, 'bad', '{}');
        create table reports."Sales_2024" (id int primary key, "a""b" int);
        comment on column reports."Sales_2024"."a""b" is '@name ab';
        insert into reports."Sales_2024" values (1, 5), (2, 6);
        create table reports.twice (id int primary key, a text, "__a" text);"#;
    let (database, r) = start("odd", sql).await;
    permit(&database, "kinds", "lead", None, Some(r#"{"kind":{"eq":"good"}}"#));
    permit(&database, "Sales_2024", "lead", Some("id,a\"b"), Some(r#"{"a\"b":{"gt":5}}"#));
    permit(&database, "twice", "lead", None, None);

    let kinds = "{ kinds(where: { kind: { eq: good }, kinds: { arrayContains: [bad] } }) { id kind kinds } }";
    let expected = json!({ "kinds": [{ "id": "1", "kind": "good", "kinds": ["bad"] }] });
    assert_eq!(data(&r, me(LEAD), kinds).await, expected);
    assert_eq!(data(&r, me(LEAD), "{ sales2024 { ab } }").await, json!({ "sales2024": [{ "ab": 6 }] }));

    // two of its columns have the same name, which shows when it is first needed
    let nothing = error(&r, me(LEAD), "{ nothing { id } }").await;
    assert_eq!(error(&r, me(LEAD), "{ twice { id } }").await, nothing.replace("nothing", "twice"));
    let names = data(&r, me(LEAD), "{ runtimeTables }").await;
    assert_eq!(names["runtimeTables"]["names"], json!(["kinds", "sales2024"]));
    data(&r, me(LEAD), "{ kinds { id } twice: sales2024 { id } }").await;

    // a look at all tables finds it unchanged, so it stays unknown
    let found = r.refresh_schema().await.unwrap();
    assert!(!found.changed && found.skipped.is_empty(), "{found:?}");
    assert_eq!(data(&r, me(LEAD), "{ runtimeTables }").await, names);

    database.sql(r#"comment on column reports.twice."__a" is '@name b'"#);
    r.refresh_tables(["twice"]).await.unwrap();
    assert_eq!(data(&r, me(LEAD), "{ twice { a b } }").await, json!({ "twice": [] }));
    assert!(!r.refresh_schema().await.unwrap().changed);
}

/// An app with `tables` tables `t1`, `t2`.. and a rule that counts how often it is
/// asked, and lets everyone read those `may_read` says.
async fn many(name: &str, tables: usize, may_read: fn(&str) -> bool) -> (Database, Rumble, Arc<AtomicUsize>) {
    let block = |from: usize| {
        let sql = "execute format('create table reports.t%s (id int primary key)', i)";
        format!("do $$ begin for i in {from}..{} loop {sql}; end loop; end $$;", (from + 499).min(tables))
    };
    let sql: String = (1..=tables).step_by(500).map(block).collect();
    let database = Database::new(name, &format!("{TABLES}{RIGHTS}{sql}"));
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let schema = RuntimeSchema::new("reports", move |_: Arc<Me>, tables: RuntimeTables| {
        count.fetch_add(1, Ordering::SeqCst);
        async move { Ok(tables.names().iter().filter(|name| may_read(name)).map(TableGrant::read).collect()) }
    });
    let r = connect(&database, schema.keep(5)).await.unwrap();
    r.build().unwrap();
    (database, r, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_leaves_no_more_than_it_keeps() {
    let (_database, r, _) = many("runtime_burst", 60, |_| true).await;
    let ask = |n: usize| {
        let r = r.clone();
        tokio::spawn(async move { data(&r, me(LEAD), &format!("{{ t{n} {{ id }} }}")).await })
    };
    for answer in futures_util::future::join_all((1..=60).map(ask)).await {
        answer.unwrap();
    }

    assert_eq!(r.runtime_tables(), (60, 5));

    // whoever goes away while theirs is built leaves nothing
    for n in 1..=60 {
        let (asked, ask) = (me(LEAD), format!("{{ t{n} {{ id }} }}"));
        let _ = tokio::time::timeout(Duration::from_micros(20 * n), r.execute(r.session(asked), ask.as_str())).await;
    }

    ask(1).await.unwrap();
    ask(2).await.unwrap();
    assert!(r.runtime_tables().1 <= 5, "{:?}", r.runtime_tables());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_looks_at_some_thousand_tables() {
    let (_database, r, asked) = many("runtime_search", 5200, |name| ["t1", "t5200", "t999"].contains(&name)).await;
    let first = data(&r, me(LEAD), "{ runtimeTables }").await;
    assert_eq!(asked.swap(0, Ordering::SeqCst), 5);
    // a page says that there may be more, but not after which table it stopped
    assert_eq!(first["runtimeTables"], json!({ "names": ["t1", "t5200"], "next": ":5000" }));
    let second = data(&r, me(LEAD), r#"{ runtimeTables(after: ":5000") }"#).await;
    assert_eq!(second["runtimeTables"], json!({ "names": ["t999"], "next": null }));

    asked.store(0, Ordering::SeqCst);
    let message = error(&r, me(LEAD), "{ a: runtimeTables b: runtimeTables }").await;
    assert!(message.contains("once in a request"), "{message}");

    // over HTTP as well, where only what is wrong inside is kept from the client
    let twice = json!({ "query": "{ a: runtimeTables b: runtimeTables }" });
    let (status, answer) = call(&rumble::axum::router(r.clone()), "POST", "/graphql", twice).await;
    assert!(status == 400 && answer.to_string().contains("once in a request"), "{status}: {answer}");
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    // naming thousands answers the same whether one more exists or not
    let names = |last: &str| (2..=1100).map(|n| format!("t{n}: {{}}, ")).collect::<String>() + last + ": {}";
    let ask =
        |last: &str| format!("{{ readRuntimeTable(name: \"t1\", arguments: {{ where: {{ {} }} }}) }}", names(last));
    for last in ["t1101", "t9999"] {
        let message = error(&r, me(LEAD), &ask(last)).await;
        assert!(message.contains("unknown field"), "{last}: {message}");
    }
}
