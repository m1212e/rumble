//! Reads against Postgres: column types and their conversions, where filters
//! for every operator, relations, column masks, limits, application filters
//! and the single statement planner with its level by level fallback.
//! DATABASE_URL or the local dev database (dev.docker-compose.yml).

mod common;
#[path = "common/json_rows.rs"]
mod json_rows;

use std::sync::Arc;

use json_rows::JsonRows;
use rumble_core::filter;
use rumble_core::{Builder, Grant, ListLimit, ObjectConfig, QueryConfig, Rule, SearchColumns};
use rumble_wasm::catalog::Catalog;
use rumble_wasm::filter_path;
use serde_json::{Value as Json, json};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;
use toasty_driver_postgresql::PostgreSQL;

// ---------------------------------------------------------------------------
// helpers

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

/// A fresh database `rumble_rs_test_rd_<name>_<pid>` holding `ddl`; its URL.
/// The process id keeps runs of this file in parallel processes apart;
/// databases of processes that ended are dropped first.
fn database(name: &str, ddl: &str) -> String {
    static CLEAN: std::sync::Once = std::sync::Once::new();
    let url = database_url();
    let psql =
        |url: &str, sql: &str| std::process::Command::new("psql").arg(url).arg("-Atc").arg(sql).output().unwrap();

    CLEAN.call_once(|| {
        let out = psql(&url, "select datname from pg_database where datname like 'rumble\\_rs\\_test\\_rd\\_%'");
        for db in String::from_utf8_lossy(&out.stdout).lines() {
            let pid = db.rsplit('_').next().unwrap_or("");
            if std::path::Path::new("/proc").exists() && !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = psql(&url, &format!("drop database if exists {db} with (force)"));
            }
        }
    });

    let db = format!("rumble_rs_test_rd_{name}_{}", std::process::id());
    let _ = psql(&url, &format!("drop database if exists {db} with (force)"));
    let out = psql(&url, &format!("create database {db}"));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let url = format!("{}/{db}", &url[..url.rfind('/').unwrap()]);
    let out = psql(&url, ddl);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    url
}

async fn builder(name: &str, ddl: &str, catalog: &str) -> Builder {
    let url = database(name, ddl);
    let catalog = Catalog::from_json(catalog).unwrap();
    catalog.connect(PostgreSQL::new(&url).unwrap(), common::runtime()).await.unwrap()
}

/// An object type and the list and single queries for each model.
fn expose(b: &mut Builder, models: &[(&str, &str)]) {
    for (model, ty) in models {
        let id = b.model(model).unwrap();
        b.schema.objects.push(ObjectConfig::new(id, *ty));
        b.schema.queries.push(QueryConfig::new(id));
    }
}

/// A `String` field on the object type of `model`, computed from the row.
fn object_field(b: &mut Builder, model: &str, name: &str, f: fn(&Json) -> Json) {
    let id = b.model(model).unwrap();
    let object = b.schema.objects.iter_mut().find(|o| o.model == id).unwrap();
    object.fields.push(rumble_core::CustomField {
        name: name.into(),
        output: rumble_core::Output::Type("String".into()),
        args: vec![],
        description: None,
        resolve: Arc::new(move |p: rumble_core::ResolveParams| Box::pin(async move { Ok(f(&p.parent()?.unwrap())) })),
        mcp: false,
    });
}

/// Runs `query`, expecting no errors; its data.
async fn run(r: &rumble_core::Engine, query: &str) -> Json {
    let res = r.execute(r.session(Arc::new(())), query).await;
    assert!(res.errors.is_empty(), "{query}: {:?}", res.errors);
    serde_json::to_value(&res.data).unwrap()
}

/// Runs `query`, expecting errors; their messages.
async fn errors(r: &rumble_core::Engine, query: &str) -> Vec<String> {
    let res = r.execute(r.session(Arc::new(())), query).await;
    assert!(!res.errors.is_empty(), "{query} should fail");
    res.errors.iter().map(|e| e.message.clone()).collect()
}

/// Every row of a has-many relation matches `condition`.
fn every(path: toasty_core::stmt::Path, target: ModelId, condition: Expr) -> Expr {
    filter::not(filter::any(path, target, filter::not(condition)))
}

/// The values of `field` of each row of the list `key`.
fn column(data: &Json, key: &str, field: &str) -> Vec<Json> {
    data[key]
        .as_array()
        .unwrap_or_else(|| panic!("no list `{key}` in {data}"))
        .iter()
        .map(|r| r[field].clone())
        .collect()
}

/// Asserts `got == want`, naming the differing fields of rows.
#[track_caller]
fn same(got: &Json, want: &Json) {
    if got == want {
        return;
    }

    let mut diffs = vec![];
    if let (Some(g), Some(w)) = (got.as_array(), want.as_array()) {
        for (i, (g, w)) in g.iter().zip(w).enumerate() {
            for (k, wv) in w.as_object().into_iter().flatten() {
                if g.get(k) != Some(wv) {
                    diffs.push(format!("[{i}].{k}: got {:?}, want {wv}", g.get(k)));
                }
            }
        }
    }

    panic!("{got} != {want}\n{}", diffs.join("\n"));
}

/// Records every span of the process, so a test picks its operation's SQL
/// statements out by operation name.
mod recorder {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    #[derive(Debug, Clone)]
    pub struct Span {
        pub seq: u64,
        pub parent: Option<u64>,
        pub name: &'static str,
        pub fields: HashMap<String, String>,
    }

    #[derive(Default, Clone)]
    pub struct Recorder(Arc<Mutex<Vec<Span>>>);

    struct Seq(u64);
    struct Fields<'a>(&'a mut HashMap<String, String>);

    impl Visit for Fields<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Recorder {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let span = ctx.span(id).unwrap();
            let parent = span.parent().and_then(|p| p.extensions().get::<Seq>().map(|s| s.0));
            let mut spans = self.0.lock().unwrap();
            let seq = spans.len() as u64;
            let mut fields = HashMap::new();
            attrs.record(&mut Fields(&mut fields));
            spans.push(Span { seq, parent, name: attrs.metadata().name(), fields });
            span.extensions_mut().insert(Seq(seq));
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            let seq = ctx.span(id).unwrap().extensions().get::<Seq>().unwrap().0;
            values.record(&mut Fields(&mut self.0.lock().unwrap()[seq as usize].fields));
        }
    }

    pub fn global() -> &'static Recorder {
        static RECORDER: OnceLock<Recorder> = OnceLock::new();

        RECORDER.get_or_init(|| {
            let recorder = Recorder::default();
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(recorder.clone())).unwrap();
            recorder
        })
    }

    impl Recorder {
        /// The spans of the operation named `operation` and below.
        pub fn tree(&self, operation: &str) -> Vec<Span> {
            let spans = self.0.lock().unwrap();
            let Some(root) = spans
                .iter()
                .rev()
                .find(|s| s.fields.get("graphql.operation.name").map(String::as_str) == Some(operation))
            else {
                return vec![];
            };

            let mut out = vec![root.clone()];
            for s in spans.iter().skip(root.seq as usize + 1) {
                if s.parent.is_some_and(|p| out.iter().any(|o| o.seq == p)) {
                    out.push(s.clone());
                }
            }

            out
        }

        /// The SQL statements the operation sent.
        pub fn statements(&self, operation: &str) -> Vec<String> {
            self.tree(operation)
                .iter()
                .filter(|s| s.name == "db.query")
                .filter_map(|s| s.fields.get("db.query.text").cloned())
                .collect()
        }

        /// Why the planner gave up on reads of the operation, if it did.
        pub fn fallbacks(&self, operation: &str) -> Vec<String> {
            self.tree(operation)
                .iter()
                .filter(|s| s.name == "rumble.plan.fallback")
                .map(|s| s.fields.get("rumble.plan.reason").cloned().unwrap_or_default())
                .collect()
        }
    }
}

/// Runs the named operation `name` (`query <name> { ... }`) and returns its
/// data, the SQL it sent and why the planner gave up, if it did.
async fn traced(r: &rumble_core::Engine, name: &str, body: &str) -> (Json, Vec<String>, Vec<String>) {
    let recorder = recorder::global();
    let data = run(r, &format!("query {name} {body}")).await;
    (data, recorder.statements(name), recorder.fallbacks(name))
}

// ---------------------------------------------------------------------------
// column types

const THINGS_DDL: &str = r#"
  create type mood_native as enum ('sad', 'ok', 'happy');
  create table things (
    id serial primary key, small smallint, big bigint, real real, double double precision,
    price numeric(10, 2), flag boolean, name varchar(256), uid uuid, doc json, docb jsonb,
    at timestamp, atz timestamptz, day date, clock time, span interval, ip inet,
    spot point, ring circle, tags text[], nums integer[], ids uuid[], stamps timestamp[], mood mood_native,
    moods mood_native[] not null default '{}'
  );
  insert into things (small, big, real, double, price, flag, name, uid, doc, docb, at, atz, day, clock,
    span, ip, spot, ring, tags, nums, ids, stamps, mood, moods)
  values (1, 9007199254740991, 1.5, 2.25, 12.34, true, 'first', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
    '{"a": 1}', '{"b": [1, 2]}', '2024-05-01 10:00:00', '2024-05-01 10:00:00+02', '2024-05-01', '12:30:00',
    '1 day', '10.0.0.1', '(1,2)', '<(1,2),3>', '{a,b}', '{1,2,3}',
    '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}', '{"2024-05-01 10:00:00"}', 'happy', '{happy,ok}'),
  (2, 1, 0.5, 0.25, 0.5, false, 'second', 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a22', '[1, "x"]', '{"b": []}',
    '2023-01-01 00:00:00', '2023-06-30 23:30:00-01', '2023-12-31', '23:59:59', '2 hours', '::1', '(-1.5,0)',
    '<(0,0),1>', '{c}', '{}', '{b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a22,a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}',
    '{"2023-01-01 00:00:00","2022-02-03 04:05:06.789"}', 'sad', '{sad,sad}'),
  (3, -5, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null,
    null, null, null, null, null, '{}');
"#;

const THINGS: &str = r#"{"models":[{"name":"things","table":"things","fields":[
  {"name":"id","type":"i32","primaryKey":true,"auto":true},
  {"name":"small","type":"i16","nullable":true},
  {"name":"big","type":"i64","nullable":true},
  {"name":"real","type":"f32","nullable":true},
  {"name":"double","type":"f64","nullable":true},
  {"name":"price","type":"numeric","nullable":true},
  {"name":"flag","type":"bool","nullable":true},
  {"name":"name","type":"string","nullable":true},
  {"name":"uid","type":"uuid","nullable":true},
  {"name":"doc","type":"json","nullable":true},
  {"name":"docb","type":"jsonb","nullable":true},
  {"name":"at","type":"timestamp","nullable":true},
  {"name":"atz","type":"timestamptz","nullable":true},
  {"name":"day","type":"date","nullable":true},
  {"name":"clock","type":"time","nullable":true},
  {"name":"span","type":"interval","nullable":true},
  {"name":"ip","type":"inet","nullable":true},
  {"name":"spot","type":"point","nullable":true},
  {"name":"ring","type":"circle","nullable":true},
  {"name":"tags","type":"string[]","nullable":true},
  {"name":"nums","type":"i32[]","nullable":true},
  {"name":"ids","type":"uuid[]","nullable":true},
  {"name":"stamps","type":"timestamp[]","nullable":true},
  {"name":"mood","type":"mood_native","nullable":true,"enum":{"name":"MoodEnum","values":["sad","ok","happy"]}},
  {"name":"moods","type":"mood_native[]","enum":{"name":"MoodEnum","values":["sad","ok","happy"]}}
]}]}"#;

const THING_FIELDS: &str = "id small big real double price flag name uid doc docb at atz day clock span ip spot ring tags nums ids stamps mood moods";

async fn things(name: &str) -> rumble_core::Engine {
    let mut b = builder(name, THINGS_DDL, THINGS).await;
    expose(&mut b, &[("things", "Thing")]);

    let things = b.model("things").unwrap();
    b.abilities.allow(things, vec!["read".into()]);
    b.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn column_types_map_to_graphql_types() {
    let r = things("types_sdl").await;
    let sdl = r.sdl();
    let block = |head: &str| {
        let i = &sdl[sdl.find(head).unwrap_or_else(|| panic!("no {head}"))..];
        i[..i.find('}').unwrap()].to_string()
    };

    let ty = block("type Thing {");
    for (field, gql) in [
        ("id", "ID!"),
        ("small", "Int"),
        ("big", "BigInt"),
        ("real", "Float"),
        ("double", "Float"),
        ("price", "Float"),
        ("flag", "Boolean"),
        ("name", "String"),
        ("uid", "String"),
        ("doc", "JSON"),
        ("docb", "JSON"),
        ("at", "DateTime"),
        ("atz", "DateTime"),
        ("day", "Date"),
        ("clock", "String"),
        ("span", "String"),
        ("ip", "String"),
        ("spot", "JSON"),
        ("ring", "JSON"),
        ("tags", "[String!]"),
        ("nums", "[Int!]"),
        ("ids", "[String!]"),
        ("stamps", "[DateTime!]"),
        ("mood", "MoodEnum"),
        ("moods", "[MoodEnum!]!"),
    ] {
        assert!(ty.contains(&format!("\t{field}: {gql}\n")), "{field}: {gql} in {ty}");
    }

    assert_eq!(
        block("enum MoodEnum {").split_whitespace().skip(3).collect::<Vec<_>>(),
        ["SAD", "OK", "HAPPY"].map(str::to_lowercase)
    );

    // operators follow the kinds: ordered kinds compare, strings match
    // patterns, arrays test elements
    let ops = |input: &str| -> Vec<String> {
        block(&format!("input {input} {{"))
            .lines()
            .skip(1)
            .filter_map(|l| l.trim().split(':').next().map(str::to_string))
            .filter(|l| !l.is_empty())
            .collect()
    };

    let base = ["eq", "ne", "in", "notIn", "isNull", "isNotNull"];
    let ordered = ["gt", "gte", "lt", "lte"];
    let patterns = ["like", "ilike", "notLike", "notIlike"];
    let logic = ["AND", "OR", "NOT"];
    let sorted = |v: Vec<&str>| {
        let mut v: Vec<String> = v.into_iter().map(str::to_string).collect();
        v.sort();
        v
    };

    let mut got = ops("StringWhereInputArgument");
    got.sort();
    assert_eq!(got, sorted([&base[..], &ordered, &patterns, &logic].concat()));

    for input in [
        "IntWhereInputArgument",
        "BigIntWhereInputArgument",
        "FloatWhereInputArgument",
        "DateTimeWhereInputArgument",
        "DateWhereInputArgument",
    ] {
        let mut got = ops(input);
        got.sort();
        assert_eq!(got, sorted([&base[..], &ordered, &logic].concat()), "{input}");
    }

    for input in
        ["BooleanWhereInputArgument", "JSONWhereInputArgument", "MoodEnumWhereInputArgument", "IDWhereInputArgument"]
    {
        let mut got = ops(input);
        got.sort();
        assert_eq!(got, sorted([&base[..], &logic].concat()), "{input}");
    }

    let mut got = ops("StringArrayWhereInputArgument");
    got.sort();
    assert_eq!(got, sorted([&base[..], &["arrayContains", "arrayContained", "arrayOverlaps"], &logic].concat()));

    let arrays = block("input StringArrayWhereInputArgument {");
    assert!(arrays.contains("eq: [String!]\n") && arrays.contains("in: [[String!]!]"), "{arrays}");

    let thing_where = block("input ThingWhereInputArgument {");
    for (field, input) in
        [("id", "ID"), ("moods", "MoodEnumArray"), ("at", "DateTime"), ("nums", "IntArray"), ("price", "Float")]
    {
        assert!(thing_where.contains(&format!("\t{field}: {input}WhereInputArgument\n")), "{field} in {thing_where}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn values_read_back_in_one_statement() {
    let r = things("types_planned").await;
    let (data, sql, fallbacks) = traced(
        &r,
        "TypesPlanned",
        &format!("{{ things(where: {{id: {{in: [1, 2]}}}}, orderBy: {{id: asc}}) {{ {THING_FIELDS} }} }}"),
    )
    .await;

    assert!(fallbacks.is_empty(), "{fallbacks:?}");
    assert_eq!(sql.len(), 1, "{sql:?}");
    // timestamps as ISO 8601 in UTC, per element in arrays
    assert!(sql[0].contains(r#"to_char(r1."at", 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')"#), "{}", sql[0]);
    assert!(sql[0].contains(r#"to_char((r1."atz" AT TIME ZONE 'UTC')"#), "{}", sql[0]);
    assert!(sql[0].contains(r#"unnest(r1."stamps") WITH ORDINALITY"#), "{}", sql[0]);

    same(
        &data["things"],
        &json!([{
            "id": "1", "small": 1, "big": 9007199254740991i64, "real": 1.5, "double": 2.25, "price": 12.34,
            "flag": true, "name": "first", "uid": "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "doc": { "a": 1 }, "docb": { "b": [1, 2] },
            "at": "2024-05-01T10:00:00.000Z", "atz": "2024-05-01T08:00:00.000Z", "day": "2024-05-01",
            "clock": "12:30:00", "span": "1 day", "ip": "10.0.0.1",
            "spot": { "x": 1, "y": 2 }, "ring": { "x": 1, "y": 2, "radius": 3 },
            "tags": ["a", "b"], "nums": [1, 2, 3], "ids": ["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"],
            "stamps": ["2024-05-01T10:00:00.000Z"], "mood": "happy", "moods": ["happy", "ok"],
        }, {
            "id": "2", "small": 2, "big": 1, "real": 0.5, "double": 0.25, "price": 0.5, "flag": false,
            "name": "second", "uid": "b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a22", "doc": [1, "x"], "docb": { "b": [] },
            "at": "2023-01-01T00:00:00.000Z", "atz": "2023-07-01T00:30:00.000Z", "day": "2023-12-31",
            "clock": "23:59:59", "span": "02:00:00", "ip": "::1", "spot": { "x": -1.5, "y": 0 },
            "ring": { "x": 0, "y": 0, "radius": 1 }, "tags": ["c"], "nums": [],
            "ids": ["b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a22", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"],
            "stamps": ["2023-01-01T00:00:00.000Z", "2022-02-03T04:05:06.789Z"], "mood": "sad", "moods": ["sad", "sad"],
        }]),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn null_plain_columns_read_as_null() {
    let r = things("types_nulls").await;
    let data = run(&r, r#"{ thing(id: "3") { id small big real double flag name } }"#).await;
    assert_eq!(
        data["thing"],
        json!({ "id": "3", "small": 3, "big": -5, "real": null, "double": null, "flag": null, "name": null })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn null_converted_columns_read_as_null() {
    let r = things("types_null_converted").await;
    let res =
        r.execute(r.session(Arc::new(())), r#"{ thing(id: "3") { uid doc docb day clock span ip price } }"#).await;

    let data = serde_json::to_value(&res.data).unwrap();
    assert_eq!(
        data["thing"],
        json!({ "uid": null, "doc": null, "docb": null, "day": null, "clock": null, "span": null, "ip": null, "price": null }),
        "null converted columns"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn null_array_columns_read_as_null() {
    let r = things("types_null_arrays").await;
    let res = r.execute(r.session(Arc::new(())), r#"{ thing(id: "3") { tags nums } }"#).await;
    assert!(res.errors.is_empty(), "null arrays: {:?}", res.errors);
    assert_eq!(serde_json::to_value(&res.data).unwrap()["thing"], json!({ "tags": null, "nums": null }));
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_converted_arrays_read_as_empty() {
    let r = things("types_empty_arrays").await;
    let res = r.execute(r.session(Arc::new(())), r#"{ thing(id: "3") { moods } }"#).await;
    assert!(res.errors.is_empty(), "empty arrays: {:?}", res.errors);
    assert_eq!(serde_json::to_value(&res.data).unwrap()["thing"], json!({ "moods": [] }));
}

/// Runs `{ <list>(where: <filter>, orderBy: {id: asc}) { id } }` for each
/// case; fails naming every case whose ids differ from the expected ones.
async fn check_filters(r: &rumble_core::Engine, list: &str, cases: &[(&str, &[&str])]) {
    let mut failed = vec![];
    for (filter, want) in cases {
        let query = format!("{{ {list}(where: {filter}, orderBy: {{id: asc}}) {{ id }} }}");
        let res = r.execute(r.session(Arc::new(())), query.as_str()).await;
        let data = serde_json::to_value(&res.data).unwrap();
        let got: Vec<String> =
            data[list].as_array().into_iter().flatten().map(|v| v["id"].as_str().unwrap().to_string()).collect();

        if !res.errors.is_empty() || got != *want {
            failed.push(format!("{filter}: got {got:?}, want {want:?} {:?}", res.errors));
        }
    }

    assert!(failed.is_empty(), "{failed:#?}");
}

/// Postgres refuses such a pattern only when it meets a value that matches up to
/// there, which would tell of values the caller can't see.
#[tokio::test(flavor = "multi_thread")]
async fn patterns_end_in_whole_escapes() {
    let r = things("patterns").await;
    for backslashes in 1..=4 {
        let pattern = json!(format!("a{}", r"\".repeat(backslashes)));
        for op in ["like", "ilike", "notLike", "notIlike"] {
            let query = format!("{{ things(where: {{ name: {{ {op}: {pattern} }} }}) {{ id }} }}");
            let res = r.execute(r.session(Arc::new(())), query.as_str()).await;
            let refused = res.errors.first().is_some_and(|e| e.message.starts_with("a pattern can't end in"));
            assert_eq!(refused, backslashes % 2 == 1, "{query}: {:?}", res.errors);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn filters_compare_in_the_column_type() {
    let r = things("types_filters").await;
    let cases: &[(&str, &[&str])] = &[
        ("{ id: { eq: 2 } }", &["2"]),
        (r#"{ id: { in: ["1", 3] } }"#, &["1", "3"]),
        ("{ small: { gte: 2 } }", &["2", "3"]),
        ("{ big: { gt: 100 } }", &["1"]),
        ("{ big: { lt: 0 } }", &["3"]),
        ("{ real: { lte: 0.5 } }", &["2"]),
        ("{ double: { gt: 1 } }", &["1"]),
        ("{ flag: { eq: false } }", &["2"]),
        ("{ flag: { ne: false } }", &["1"]),
        (r#"{ name: { gt: "first" } }"#, &["2"]),
        ("{ doc: { isNull: true } }", &["3"]),
        ("{ uid: { isNotNull: true } }", &["1", "2"]),
    ];

    check_filters(&r, "things", cases).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn array_filters() {
    let r = things("types_arrays").await;
    let cases: &[(&str, &[&str])] = &[
        (r#"{ tags: { arrayContains: ["a"] } }"#, &["1"]),
        (r#"{ tags: { arrayOverlaps: ["b", "c"] } }"#, &["1", "2"]),
        (r#"{ tags: { arrayContained: ["a", "b", "z"] } }"#, &["1"]),
        (r#"{ tags: { eq: ["c"] } }"#, &["2"]),
        (r#"{ tags: { ne: ["c"] } }"#, &["1"]),
        (r#"{ tags: { in: [["c"], ["b", "a"]] } }"#, &["1", "2"]),
        (r#"{ tags: { in: [["a"]] } }"#, &[]),
        (r#"{ tags: { notIn: [["c"]] } }"#, &["1"]),
        ("{ tags: { isNull: true } }", &["3"]),
        ("{ nums: { arrayContains: [2] } }", &["1"]),
        ("{ nums: { arrayContained: [1, 2, 3, 4] } }", &["1", "2"]),
        ("{ nums: { eq: [] } }", &["2"]),
    ];

    check_filters(&r, "things", cases).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_are_strings_and_reject_what_is_not_a_key() {
    let r = things("types_ids").await;
    assert_eq!(run(&r, r#"{ thing(id: "2") { id name } }"#).await["thing"], json!({ "id": "2", "name": "second" }));
    assert_eq!(errors(&r, r#"{ thing(id: "two") { id } }"#).await, ["`two` is not a valid id"]);
    assert_eq!(errors(&r, r#"{ things(where: { id: { eq: "x" } }) { id } }"#).await, ["`x` is not a valid id"]);
    assert_eq!(errors(&r, r#"{ thing(id: "9") { id } }"#).await, ["thing not found"]);
}

// ---------------------------------------------------------------------------
// a blog: relations, filters, order and paging, planned and level by level

const BLOG_DDL: &str = r#"
  create table users (id text primary key, name text not null, email text, age int, score float8,
    admin bool not null default false, tags text[], rank int not null);
  create table profiles (id text primary key, user_id text unique references users(id), bio text);
  create table posts (id text primary key, title text not null, body text, views bigint not null,
    published bool not null, owner_id text references users(id), rating float8,
    labels text[] not null default '{}', rank int not null);
  create table comments (id text primary key, post_id text not null references posts(id),
    author_id text references users(id), text text not null, rank int not null);
  insert into users values
    ('u1', 'Ada', 'ada@x', 36, 9.5, true, '{math,poetry}', 1),
    ('u2', 'Bob', 'bob@x', 17, 4.25, false, '{sports}', 2),
    ('u3', 'Cyd', null, null, null, false, null, 3),
    ('u4', 'Dee', 'DEE@X', 50, 7, false, '{}', 4);
  insert into profiles values ('pr1', 'u1', 'loves math'), ('pr2', 'u2', null);
  insert into posts values
    ('p1', 'Hello World', 'first', 10, true, 'u1', 4.5, '{news,tech}', 1),
    ('p2', 'hello again', null, 250, false, 'u1', null, '{tech}', 2),
    ('p3', 'Bobs post', 'b', 5000000000, true, 'u2', 3, '{}', 3),
    ('p4', 'Orphan_100%', 'x', 0, true, null, 1, '{news}', 4);
  insert into comments values
    ('c1', 'p1', 'u2', 'nice', 1), ('c2', 'p1', 'u3', 'meh', 2), ('c3', 'p3', 'u1', 'great', 3),
    ('c4', 'p2', null, 'anon', 4), ('c5', 'p1', 'u2', 'again', 5);
"#;

const BLOG: &str = r#"{"models":[
 {"name":"users","table":"users","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"name","type":"string"},
   {"name":"email","type":"string","nullable":true},
   {"name":"age","type":"i32","nullable":true},
   {"name":"score","type":"f64","nullable":true},
   {"name":"admin","type":"bool"},
   {"name":"tags","type":"string[]","nullable":true},
   {"name":"rank","type":"i32"},
   {"name":"posts","hasMany":{"target":"posts","pair":"author"}},
   {"name":"comments","hasMany":{"target":"comments","pair":"author"}},
   {"name":"profile","hasOne":{"target":"profiles","pair":"user"}}]},
 {"name":"profiles","table":"profiles","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"userId","column":"user_id","type":"string","nullable":true},
   {"name":"bio","type":"string","nullable":true},
   {"name":"user","belongsTo":{"target":"users","key":["userId"],"references":["id"]}}]},
 {"name":"posts","table":"posts","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"title","type":"string"},
   {"name":"body","type":"string","nullable":true},
   {"name":"views","type":"i64"},
   {"name":"published","type":"bool"},
   {"name":"ownerId","column":"owner_id","type":"string","nullable":true},
   {"name":"rating","type":"f64","nullable":true},
   {"name":"labels","type":"string[]"},
   {"name":"rank","type":"i32"},
   {"name":"author","belongsTo":{"target":"users","key":["ownerId"],"references":["id"]}},
   {"name":"comments","hasMany":{"target":"comments","pair":"post"}}]},
 {"name":"comments","table":"comments","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"postId","column":"post_id","type":"string"},
   {"name":"authorId","column":"author_id","type":"string","nullable":true},
   {"name":"text","type":"string"},
   {"name":"rank","type":"i32"},
   {"name":"post","belongsTo":{"target":"posts","key":["postId"],"references":["id"]}},
   {"name":"author","belongsTo":{"target":"users","key":["authorId"],"references":["id"]}}]}
]}"#;

const MODELS: [(&str, &str); 4] =
    [("users", "User"), ("profiles", "Profile"), ("posts", "Post"), ("comments", "Comment")];

/// How reads run: planned into one statement, or level by level because an
/// ability on every model is something the planner can't write as SQL.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Planned,
    Fallback,
}

async fn blog_builder(name: &str) -> Builder {
    let mut b = builder(name, BLOG_DDL, BLOG).await;
    expose(&mut b, &MODELS);
    b
}

/// The blog with every model readable, read in `mode`.
async fn blog(name: &str, mode: Mode) -> rumble_core::Engine {
    let mut b = blog_builder(&format!("{name}_{mode:?}").to_lowercase()).await;
    allow_all(&mut b, mode);
    b.finish().unwrap()
}

/// Lets everyone read every model; in fallback mode through a `BETWEEN`
/// filter matching every row, which the planner can't write as SQL.
fn allow_all(b: &mut Builder, mode: Mode) {
    for (model, _) in MODELS {
        let id = b.model(model).unwrap();
        let rule = b.abilities.allow(id, vec!["read".into()]);
        if mode == Mode::Fallback {
            let (p, _) = filter_path::resolve(b.meta(), id, &["id"]).unwrap();
            let every = toasty_core::stmt::Expr::between(
                p.into_stmt(),
                toasty_core::stmt::Value::from("a"),
                toasty_core::stmt::Value::from("zzz"),
            );
            b.abilities.set(rule, Rule::Static(Grant { filter: Some(every), ..Default::default() }));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fallback_mode_reads_level_by_level() {
    // the premise of the fallback tests below: the planner gives up on them
    for mode in [Mode::Planned, Mode::Fallback] {
        let r = blog("mode", mode).await;
        let (data, sql, fallbacks) = traced(
            &r,
            &format!("Mode{mode:?}"),
            "{ users(orderBy: {rank: asc}, limit: 1) { name posts(orderBy: {rank: asc}) { id } } }",
        )
        .await;

        assert_eq!(data["users"], json!([{ "name": "Ada", "posts": [{ "id": "p1" }, { "id": "p2" }] }]));

        match mode {
            Mode::Planned => {
                assert!(fallbacks.is_empty(), "{fallbacks:?}");
                assert_eq!(sql.len(), 1, "{sql:?}");
            }
            Mode::Fallback => {
                assert_eq!(fallbacks, ["expression ExprBetween"]);
                assert!(sql.len() >= 2, "one statement per level: {sql:?}");
                assert!(sql.iter().all(|s| !s.contains("json_agg")), "{sql:?}");
            }
        }
    }
}

const POST_FILTERS: &[(&str, &[&str])] = &[
    (r#"{ title: { eq: "Hello World" } }"#, &["p1"]),
    (r#"{ title: { ne: "Hello World" } }"#, &["p2", "p3", "p4"]),
    (r#"{ title: { in: ["Bobs post", "nope"] } }"#, &["p3"]),
    (r#"{ title: { notIn: ["Bobs post"] } }"#, &["p1", "p2", "p4"]),
    ("{ title: { in: [] } }", &[]),
    ("{ title: { notIn: [] } }", &["p1", "p2", "p3", "p4"]),
    (r#"{ body: { gt: "b" } }"#, &["p1", "p4"]),
    (r#"{ body: { lte: "first" } }"#, &["p1", "p3"]),
    (r#"{ title: { like: "Hello%" } }"#, &["p1"]),
    (r#"{ title: { ilike: "hello%" } }"#, &["p1", "p2"]),
    (r#"{ title: { notLike: "Hello%" } }"#, &["p2", "p3", "p4"]),
    (r#"{ title: { notIlike: "hello%" } }"#, &["p3", "p4"]),
    (r#"{ title: { like: "B_bs%" } }"#, &["p3"]),
    (r#"{ title: { like: "%\\_100\\%" } }"#, &["p4"]),
    (r#"{ title: { like: "%o\\_%" } }"#, &[]),
    ("{ body: { isNull: true } }", &["p2"]),
    ("{ body: { isNull: false } }", &["p1", "p3", "p4"]),
    ("{ body: { isNotNull: true } }", &["p1", "p3", "p4"]),
    ("{ body: { isNotNull: false } }", &["p2"]),
    // null operands are left out
    ("{ body: { eq: null } }", &["p1", "p2", "p3", "p4"]),
    ("{ body: null }", &["p1", "p2", "p3", "p4"]),
    // comparisons never match NULL
    (r#"{ body: { ne: "b" } }"#, &["p1", "p4"]),
    ("{ views: { gt: 1000 } }", &["p3"]),
    ("{ views: { gte: 250 } }", &["p2", "p3"]),
    ("{ views: { lt: 10 } }", &["p4"]),
    ("{ views: { lte: 10 } }", &["p1", "p4"]),
    ("{ views: { eq: 5000000000 } }", &["p3"]),
    ("{ views: { gt: 4294967296 } }", &["p3"]),
    ("{ views: { in: [0, 10] } }", &["p1", "p4"]),
    ("{ rating: { gte: 3 } }", &["p1", "p3"]),
    ("{ rating: { lt: 2 } }", &["p4"]),
    ("{ rating: { eq: 4.5 } }", &["p1"]),
    ("{ published: { eq: false } }", &["p2"]),
    ("{ published: { ne: true } }", &["p2"]),
    (r#"{ ownerId: { eq: "u1" } }"#, &["p1", "p2"]),
    ("{ ownerId: { isNull: true } }", &["p4"]),
    (r#"{ ownerId: { in: ["u2", "u9"] } }"#, &["p3"]),
    (r#"{ id: { in: ["p3", "p1"] } }"#, &["p1", "p3"]),
    (r#"{ id: { notIn: ["p3", "p1"] } }"#, &["p2", "p4"]),
    (r#"{ labels: { arrayContains: ["news"] } }"#, &["p1", "p4"]),
    (r#"{ labels: { arrayContains: ["news", "tech"] } }"#, &["p1"]),
    (r#"{ labels: { arrayContained: ["tech", "news"] } }"#, &["p1", "p2", "p3", "p4"]),
    (r#"{ labels: { arrayContained: ["tech"] } }"#, &["p2", "p3"]),
    (r#"{ labels: { arrayOverlaps: ["tech", "x"] } }"#, &["p1", "p2"]),
    (r#"{ labels: { eq: ["tech"] } }"#, &["p2"]),
    ("{ labels: { eq: [] } }", &["p3"]),
    (r#"{ labels: { ne: [] } }"#, &["p1", "p2", "p4"]),
    (r#"{ labels: { in: [["news"], ["tech"]] } }"#, &["p2", "p4"]),
    (r#"{ labels: { in: [["tech", "news"]] } }"#, &["p1"]),
    (r#"{ labels: { notIn: [["news"], ["tech"]] } }"#, &["p1", "p3"]),
    // several operators, and column level logic
    ("{ views: { gt: 5, lt: 1000 } }", &["p1", "p2"]),
    (r#"{ title: { AND: [{ ilike: "%o%" }, { notLike: "%World" }] } }"#, &["p2", "p3", "p4"]),
    ("{ views: { OR: [{ lt: 5 }, { gt: 1000 }] } }", &["p3", "p4"]),
    ("{ views: { NOT: { gt: 100 } } }", &["p1", "p4"]),
    ("{ views: { OR: [] } }", &["p1", "p2", "p3", "p4"]),
    ("{ views: { AND: [] } }", &["p1", "p2", "p3", "p4"]),
    // model level logic
    ("{ AND: [{ published: { eq: true } }, { rating: { gt: 2 } }] }", &["p1", "p3"]),
    (r#"{ OR: [{ ownerId: { eq: "u2" } }, { body: { isNull: true } }] }"#, &["p2", "p3"]),
    ("{ NOT: { published: { eq: true } } }", &["p2"]),
    (r#"{ NOT: { ownerId: { eq: "u1" } } }"#, &["p3"]),
    ("{ OR: [] }", &["p1", "p2", "p3", "p4"]),
    ("{ OR: [{}, { ownerId: { eq: \"u2\" } }] }", &["p3"]),
    ("{ NOT: {} }", &["p1", "p2", "p3", "p4"]),
    ("{ NOT: { views: { gt: null } } }", &["p1", "p2", "p3", "p4"]),
    ("{ AND: [] }", &["p1", "p2", "p3", "p4"]),
    (
        r#"{ OR: [{ NOT: { published: { eq: true } } }, { AND: [{ views: { gt: 1 } }, { views: { lt: 100 } }] }] }"#,
        &["p1", "p2"],
    ),
    // relations: a belongs-to matches its row, a has-many any of its rows
    (r#"{ author: { name: { eq: "Ada" } } }"#, &["p1", "p2"]),
    ("{ author: { admin: { eq: false } } }", &["p3"]),
    (r#"{ author: { tags: { arrayContains: ["sports"] } } }"#, &["p3"]),
    ("{ author: { profile: { bio: { isNull: true } } } }", &["p3"]),
    ("{ NOT: { author: { admin: { eq: true } } } }", &["p3", "p4"]),
    (r#"{ comments: { text: { eq: "great" } } }"#, &["p3"]),
    ("{ comments: { authorId: { isNull: true } } }", &["p2"]),
    (r#"{ comments: { author: { name: { eq: "Bob" } } } }"#, &["p1"]),
    ("{ NOT: { comments: { id: { isNotNull: true } } } }", &["p4"]),
    (r#"{ comments: { NOT: { text: { eq: "nice" } } }, published: { eq: true } }"#, &["p1", "p3"]),
];

#[tokio::test(flavor = "multi_thread")]
async fn post_filters_planned() {
    check_filters(&blog("post_filters", Mode::Planned).await, "posts", POST_FILTERS).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn post_filters_level_by_level() {
    check_filters(&blog("post_filters", Mode::Fallback).await, "posts", POST_FILTERS).await;
}

const OTHER_FILTERS: &[(&str, &str, &[&str])] = &[
    ("users", r#"{ posts: { views: { gt: 1000 } } }"#, &["u2"]),
    ("users", r#"{ comments: { text: { like: "%a%" } } }"#, &["u1", "u2"]),
    ("users", r#"{ profile: { bio: { isNull: true } } }"#, &["u2"]),
    ("users", r#"{ NOT: { posts: { id: { isNotNull: true } } } }"#, &["u3", "u4"]),
    ("users", r#"{ posts: { comments: { author: { name: { eq: "Cyd" } } } } }"#, &["u1"]),
    ("users", r#"{ email: { ilike: "dee@%" } }"#, &["u4"]),
    ("users", r#"{ email: { like: "dee@%" } }"#, &[]),
    ("users", r#"{ age: { lt: 18 } }"#, &["u2"]),
    ("users", r#"{ age: { isNull: true } }"#, &["u3"]),
    ("users", r#"{ score: { gt: 4.25 } }"#, &["u1", "u4"]),
    ("users", r#"{ tags: { eq: [] } }"#, &["u4"]),
    ("users", r#"{ tags: { isNull: false } }"#, &["u1", "u2", "u4"]),
    ("comments", r#"{ post: { author: { name: { eq: "Ada" } } } }"#, &["c1", "c2", "c4", "c5"]),
    ("comments", r#"{ authorId: { isNull: true } }"#, &["c4"]),
    ("comments", r#"{ NOT: { author: { name: { eq: "Bob" } } } }"#, &["c2", "c3", "c4"]),
    ("profiles", r#"{ user: { posts: { published: { eq: false } } } }"#, &["pr1"]),
];

async fn check_other_filters(mode: Mode) {
    let r = blog("other_filters", mode).await;
    for list in ["users", "comments", "profiles"] {
        let cases: Vec<(&str, &[&str])> =
            OTHER_FILTERS.iter().filter(|(l, _, _)| *l == list).map(|(_, f, ids)| (*f, *ids)).collect();

        check_filters(&r, list, &cases).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn relation_filters_planned() {
    check_other_filters(Mode::Planned).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relation_filters_level_by_level() {
    check_other_filters(Mode::Fallback).await;
}

/// A filter on users with an `OR` over their posts and comments, and the same in
/// each, that only comments called `text` meet.
fn alternating(on: &str, depth: usize, text: &str) -> String {
    if depth == 0 {
        let column = if on == "posts" { "title" } else { "name" };
        let column = if on == "comments" { "text" } else { column };
        return format!(r#"{{ {column}: {{ eq: "{text}" }} }}"#);
    }

    let relations = match on {
        "users" => [("posts", "posts"), ("comments", "comments")],
        "posts" => [("author", "users"), ("comments", "comments")],
        _ => [("post", "posts"), ("author", "users")],
    };

    let branches = relations.map(|(name, target)| format!("{{ {name}: {} }}", alternating(target, depth - 1, text)));
    format!("{{ OR: [{}] }}", branches.join(", "))
}

#[tokio::test(flavor = "multi_thread")]
async fn heavy_filters_run_without_jit_in_a_transaction() {
    let r = blog("heavy", Mode::Planned).await;
    let users = |depth, text| {
        format!("{{ users(where: {}, orderBy: {{ id: asc }}) {{ id }} }}", alternating("users", depth, text))
    };

    let (data, sql, _) = traced(&r, "Light", &users(1, "great")).await;
    assert_eq!(column(&data, "users", "id"), ["u1"]);
    assert_eq!(sql.len(), 1, "{sql:?}");

    // `again` is a comment by u2 on a post that u3 commented on, too
    let (data, sql, _) = traced(&r, "Heavy", &users(3, "again")).await;
    assert_eq!(column(&data, "users", "id"), ["u2", "u3"]);
    assert!(sql.iter().any(|s| s.contains("set_config('jit', 'off', true)")), "{sql:?}");

    // the connections of the pool keep their settings
    let (_, sql, _) = traced(&r, "After", "{ users { id } }").await;
    assert_eq!(sql.len(), 1, "{sql:?}");
}

/// Queries and the data they answer with, the same planned and level by level.
const READS: &[(&str, &str)] = &[
    // order: nulls first when descending, several keys in the order given
    ("{ posts(orderBy: {rating: desc}) { id } }", r#"{"posts":[{"id":"p2"},{"id":"p1"},{"id":"p3"},{"id":"p4"}]}"#),
    ("{ posts(orderBy: {rating: asc}) { id } }", r#"{"posts":[{"id":"p4"},{"id":"p3"},{"id":"p1"},{"id":"p2"}]}"#),
    (
        "{ posts(orderBy: {published: asc, views: desc}) { id } }",
        r#"{"posts":[{"id":"p2"},{"id":"p3"},{"id":"p1"},{"id":"p4"}]}"#,
    ),
    (
        "{ posts(orderBy: {views: desc, published: asc}) { id } }",
        r#"{"posts":[{"id":"p3"},{"id":"p2"},{"id":"p1"},{"id":"p4"}]}"#,
    ),
    (
        "{ posts(orderBy: {rank: desc, id: null}) { id } }",
        r#"{"posts":[{"id":"p4"},{"id":"p3"},{"id":"p2"},{"id":"p1"}]}"#,
    ),
    // paging
    ("{ posts(orderBy: {rank: asc}, limit: 2, offset: 1) { id } }", r#"{"posts":[{"id":"p2"},{"id":"p3"}]}"#),
    ("{ posts(orderBy: {rank: asc}, offset: 3) { id } }", r#"{"posts":[{"id":"p4"}]}"#),
    ("{ posts(orderBy: {rank: asc}, offset: 9) { id } }", r#"{"posts":[]}"#),
    ("{ posts(orderBy: {rank: asc}, limit: 0) { id } }", r#"{"posts":[]}"#),
    ("{ posts(orderBy: {rank: asc}, limit: 1, where: {published: {eq: true}}) { id } }", r#"{"posts":[{"id":"p1"}]}"#),
    // relations with their own arguments, per parent row
    (
        "{ users(orderBy: {rank: asc}) { id posts(orderBy: {rank: desc}, limit: 1) { id } } }",
        r#"{"users":[{"id":"u1","posts":[{"id":"p2"}]},{"id":"u2","posts":[{"id":"p3"}]},{"id":"u3","posts":[]},{"id":"u4","posts":[]}]}"#,
    ),
    (
        "{ users(where: {rank: {lte: 2}}, orderBy: {rank: asc}) { posts(orderBy: {rank: asc}, offset: 1) { id } } }",
        r#"{"users":[{"posts":[{"id":"p2"}]},{"posts":[]}]}"#,
    ),
    (
        "{ users(where: {rank: {lte: 2}}, orderBy: {rank: asc}) { posts(where: {published: {eq: true}}) { title } } }",
        r#"{"users":[{"posts":[{"title":"Hello World"}]},{"posts":[{"title":"Bobs post"}]}]}"#,
    ),
    (
        "{ posts(orderBy: {rank: asc}) { id author { name profile { bio } } } }",
        r#"{"posts":[{"id":"p1","author":{"name":"Ada","profile":{"bio":"loves math"}}},{"id":"p2","author":{"name":"Ada","profile":{"bio":"loves math"}}},{"id":"p3","author":{"name":"Bob","profile":{"bio":null}}},{"id":"p4","author":null}]}"#,
    ),
    (
        "{ users(orderBy: {rank: asc}) { profile { id } } }",
        r#"{"users":[{"profile":{"id":"pr1"}},{"profile":{"id":"pr2"}},{"profile":null},{"profile":null}]}"#,
    ),
    // a belongs-to's filter: no match reads as null
    (
        r#"{ posts(orderBy: {rank: asc}, limit: 2) { author(where: {name: {eq: "Bob"}}) { name } } }"#,
        r#"{"posts":[{"author":null},{"author":null}]}"#,
    ),
    // three levels, aliases keep relations with different arguments apart
    (
        r#"{ post(id: "p1") { comments(orderBy: {rank: asc}) { text author { name } post { title } } } }"#,
        r#"{"post":{"comments":[{"text":"nice","author":{"name":"Bob"},"post":{"title":"Hello World"}},{"text":"meh","author":{"name":"Cyd"},"post":{"title":"Hello World"}},{"text":"again","author":{"name":"Bob"},"post":{"title":"Hello World"}}]}}"#,
    ),
    (
        r#"{ user(id: "u1") { first: posts(orderBy: {rank: asc}, limit: 1) { id } last: posts(orderBy: {rank: desc}, limit: 1) { id } all: posts { title } } }"#,
        r#"{"user":{"first":[{"id":"p1"}],"last":[{"id":"p2"}],"all":[{"title":"Hello World"},{"title":"hello again"}]}}"#,
    ),
    (
        r#"{ user(id: "u2") { comments(orderBy: {rank: desc}) { id post { author { name posts(orderBy: {rank: asc}) { id } } } } } }"#,
        r#"{"user":{"comments":[{"id":"c5","post":{"author":{"name":"Ada","posts":[{"id":"p1"},{"id":"p2"}]}}},{"id":"c1","post":{"author":{"name":"Ada","posts":[{"id":"p1"},{"id":"p2"}]}}}]}}"#,
    ),
    // every column type of a row
    (
        r#"{ user(id: "u1") { id name email age score admin tags rank } }"#,
        r#"{"user":{"id":"u1","name":"Ada","email":"ada@x","age":36,"score":9.5,"admin":true,"tags":["math","poetry"],"rank":1}}"#,
    ),
    (
        r#"{ post(id: "p3") { id title body views published ownerId rating labels } }"#,
        r#"{"post":{"id":"p3","title":"Bobs post","body":"b","views":5000000000,"published":true,"ownerId":"u2","rating":3.0,"labels":[]}}"#,
    ),
    (r#"{ user(id: "u3") { email age score } }"#, r#"{"user":{"email":null,"age":null,"score":null}}"#),
];

async fn check_reads(mode: Mode) {
    let r = blog("reads", mode).await;
    let mut failed = vec![];
    for (query, want) in READS {
        let res = r.execute(r.session(Arc::new(())), *query).await;
        let got = serde_json::to_value(&res.data).unwrap();
        let want: Json = serde_json::from_str(want).unwrap();
        if !res.errors.is_empty() || got != want {
            failed.push(format!("{query}\n  got  {got}\n  want {want}\n  {:?}", res.errors));
        }
    }

    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_planned() {
    check_reads(Mode::Planned).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_level_by_level() {
    check_reads(Mode::Fallback).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_read_selects_what_it_needs() {
    let r = blog("plan_columns", Mode::Planned).await;
    let (_, sql, _) =
        traced(&r, "PlanColumns", "{ posts(limit: 2, orderBy: {rank: asc}) { title author { name } } }").await;

    assert_eq!(sql.len(), 1, "{sql:?}");

    let sql = &sql[0];
    // the post's key, the asked title and the column the author joins on
    for col in [r#"r1."id""#, r#"r1."title""#, r#"r1."owner_id""#] {
        assert!(sql.contains(col), "{col} in {sql}");
    }

    for col in ["\"body\"", "\"views\"", "\"labels\"", "\"email\"", "\"age\""] {
        assert!(!sql.contains(col), "{col} not in {sql}");
    }

    assert!(sql.contains(r#"(SELECT t.r FROM (SELECT json_build_array(r2."id", r2."name") AS r"#), "{sql}");
    assert!(sql.contains(r#"r2."id" = r1."owner_id""#), "{sql}");
    assert!(sql.contains("row_number() OVER (ORDER BY r1.\"rank\" ASC)"), "{sql}");
    assert!(sql.ends_with("ORDER BY r1.\"rank\" ASC LIMIT 2) t"), "{sql}");

    // a many relation joins on the parent's key; no order, no window
    let (_, sql, _) = traced(&r, "PlanMany", r#"{ user(id: "u1") { posts(offset: 1) { id } } }"#).await;
    assert!(sql[0].contains(r#"r2."owner_id" = r1."id""#), "{}", sql[0]);
    assert!(sql[0].contains("0 AS o"), "{}", sql[0]);
    assert!(sql[0].contains("OFFSET 1"), "{}", sql[0]);
    assert!(sql[0].contains("json_agg(t.r ORDER BY t.o)"), "{}", sql[0]);

    // a custom field sees the whole row: every column is read
    let mut b = blog_builder("plan_custom").await;
    allow_all(&mut b, Mode::Planned);
    object_field(&mut b, "posts", "shout", |parent| json!(parent["title"].as_str().unwrap().to_uppercase()));

    let r = b.finish().unwrap();
    let (data, sql, _) = traced(&r, "PlanCustom", r#"{ post(id: "p1") { shout } }"#).await;
    assert_eq!(data, json!({ "post": { "shout": "HELLO WORLD" } }));

    for col in ["\"body\"", "\"views\"", "\"labels\"", "\"rating\""] {
        assert!(sql[0].contains(col), "{col} in {}", sql[0]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_default_limit_caps_every_list() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("default_limit_{mode:?}").to_lowercase()).await;
        allow_all(&mut b, mode);
        b.default_limit = Some(2);
        let comments = b.model("comments").unwrap();
        b.schema.counts.push(rumble_core::CountConfig::new(comments));

        let r = b.finish().unwrap();
        let first_two = [json!("p1"), json!("p2")];
        for limit in ["", ", limit: 3", ", limit: 1000000"] {
            let data = run(&r, &format!("{{ posts(orderBy: {{rank: asc}}{limit}) {{ id }} }}")).await;
            assert_eq!(column(&data, "posts", "id"), first_two, "{mode:?}{limit}");

            // per parent row in relations
            let nested = format!(r#"{{ post(id: "p1") {{ comments(orderBy: {{rank: asc}}{limit}) {{ id }} }} }}"#);
            let data = run(&r, &nested).await;
            assert_eq!(data["post"]["comments"], json!([{ "id": "c1" }, { "id": "c2" }]), "{mode:?}{limit}");
        }

        assert_eq!(ids(&r, "{ posts(limit: 1) { id } }", "posts").await.len(), 1, "{mode:?}");
        assert_eq!(run(&r, "{ commentsCount }").await["commentsCount"], 5, "counts see every row, {mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_change_the_default_limit() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("rule_limits_{mode:?}").to_lowercase()).await;
        b.default_limit = Some(2);

        let every = match mode {
            Mode::Planned => None,
            Mode::Fallback => Some(rank_between(&b, "posts", 0, 100)),
        };

        // the default counts for a rule without a limit, and the larger one wins
        grant(&mut b, "posts", Grant { filter: every.clone(), limit: ListLimit::Rows(1), ..Default::default() });
        grant(&mut b, "posts", Grant { filter: every, ..Default::default() });
        grant(&mut b, "comments", Grant::all().unlimited());
        grant(&mut b, "users", Grant::all().limit(1));

        let r = b.finish().unwrap();
        assert_eq!(ids(&r, "{ posts(limit: 9) { id } }", "posts").await.len(), 2, "{mode:?}");
        assert_eq!(ids(&r, "{ comments { id } }", "comments").await.len(), 5, "{mode:?}");
        assert_eq!(ids(&r, "{ users(limit: 9) { id } }", "users").await.len(), 1, "{mode:?}");
    }
}

// ---------------------------------------------------------------------------
// abilities on reads

/// The path `segments` from `model`.
fn path(b: &Builder, model: &str, segments: &[&str]) -> toasty_core::stmt::Path {
    filter_path::resolve(b.meta(), b.model(model).unwrap(), segments).unwrap().0
}

fn eq(
    b: &Builder,
    model: &str,
    segments: &[&str],
    value: impl Into<toasty_core::stmt::Value>,
) -> toasty_core::stmt::Expr {
    rumble_core::filter::compare(path(b, model, segments), rumble_core::filter::Op::Eq, value.into())
}

/// `rank BETWEEN low AND high`: the planner can't write it, so a rule using
/// it reads level by level.
fn rank_between(b: &Builder, model: &str, low: i32, high: i32) -> toasty_core::stmt::Expr {
    toasty_core::stmt::Expr::between(
        path(b, model, &["rank"]).into_stmt(),
        toasty_core::stmt::Value::I32(low),
        toasty_core::stmt::Value::I32(high),
    )
}

fn grant(b: &mut Builder, model: &str, grant: Grant) {
    let id = b.model(model).unwrap();
    let rule = b.abilities.allow(id, vec!["read".into()]);
    b.abilities.set(rule, Rule::Static(grant));
}

fn columns(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|n| n.to_string()).collect())
}

/// Users: everyone sees id, name and rank; admins (u1) everything; the
/// first two (u1, u2) their email. Posts: id, title and rank on every post,
/// everything on published ones (p1, p3, p4). Comments and profiles: all.
async fn masked_blog(mode: Mode) -> rumble_core::Engine {
    let mut b = blog_builder(&format!("masked_{mode:?}").to_lowercase()).await;
    grant(&mut b, "users", Grant { columns: columns(&["id", "name", "rank"]), ..Default::default() });

    let admins = match mode {
        Mode::Planned => eq(&b, "users", &["admin"], true),
        Mode::Fallback => rank_between(&b, "users", 1, 1),
    };

    grant(&mut b, "users", Grant { filter: Some(admins), ..Default::default() });

    let first = rumble_core::filter::compare(
        path(&b, "users", &["rank"]),
        rumble_core::filter::Op::Le,
        toasty_core::stmt::Value::I32(2),
    );
    grant(&mut b, "users", Grant { filter: Some(first), columns: columns(&["email"]), ..Default::default() });
    grant(&mut b, "posts", Grant { columns: columns(&["id", "title", "rank"]), ..Default::default() });

    let published = match mode {
        Mode::Planned => eq(&b, "posts", &["published"], true),
        Mode::Fallback => {
            rumble_core::filter::or(vec![rank_between(&b, "posts", 1, 1), rank_between(&b, "posts", 3, 4)])
        }
    };

    grant(&mut b, "posts", Grant { filter: Some(published), ..Default::default() });

    for model in ["comments", "profiles"] {
        let id = b.model(model).unwrap();
        b.abilities.allow(id, vec!["read".into()]);
    }

    b.finish().unwrap()
}

async fn check_masks(mode: Mode) {
    let r = masked_blog(mode).await;
    let (data, _, fallbacks) =
        traced(&r, &format!("Masks{mode:?}"), "{ users(orderBy: {rank: asc}) { id name email age tags } }").await;

    assert_eq!(fallbacks.is_empty(), mode == Mode::Planned, "{fallbacks:?}");

    assert_eq!(
        data["users"],
        json!([
            { "id": "u1", "name": "Ada", "email": "ada@x", "age": 36, "tags": ["math", "poetry"] },
            { "id": "u2", "name": "Bob", "email": "bob@x", "age": null, "tags": null },
            { "id": "u3", "name": "Cyd", "email": null, "age": null, "tags": null },
            { "id": "u4", "name": "Dee", "email": null, "age": null, "tags": null },
        ]),
        "{mode:?}"
    );

    // a hidden non-null column is an error, not a made up value
    let res = r.execute(r.session(Arc::new(())), r#"{ user(id: "u2") { name admin } }"#).await;
    assert_eq!(res.errors.len(), 1, "{mode:?}: {:?}", res.errors);
    assert_eq!(res.errors[0].message, "Not allowed to read `admin` of this User");
    assert_eq!(run(&r, r#"{ user(id: "u1") { admin } }"#).await, json!({ "user": { "admin": true } }), "{mode:?}");

    // filters only see the values a row shows
    let cases: &[(&str, &[&str])] = &[
        ("{ age: { gt: 0 } }", &["u1"]),
        ("{ email: { isNull: true } }", &[]),
        (r#"{ email: { like: "%@x" } }"#, &["u1", "u2"]),
        ("{ NOT: { age: { gt: 40 } } }", &["u1", "u2", "u3", "u4"]),
        (r#"{ name: { in: ["Bob", "Dee"] } }"#, &["u2", "u4"]),
        // relations join on columns the related rows show
        ("{ posts: { published: { eq: false } } }", &[]),
        ("{ posts: { title: { ilike: \"hello%\" } } }", &["u1"]),
    ];

    check_filters(&r, "users", cases).await;

    check_filters(&r, "posts", &[(r#"{ body: { isNull: true } }"#, &[]), ("{ author: { age: { gt: 18 } } }", &["p1"])])
        .await;

    // sorting by a column some rows hide would tell its values apart
    assert_eq!(
        errors(&r, "{ users(orderBy: {age: asc}) { id } }").await,
        ["cannot sort by `age`: it is readable on some rows only"],
        "{mode:?}"
    );

    // unpublished posts hide their author, and are not among their author's posts
    let data = run(&r, "{ posts(orderBy: {rank: asc}) { id ownerId author { name } } }").await;
    assert_eq!(
        data["posts"],
        json!([
            { "id": "p1", "ownerId": "u1", "author": { "name": "Ada" } },
            { "id": "p2", "ownerId": null, "author": null },
            { "id": "p3", "ownerId": "u2", "author": { "name": "Bob" } },
            { "id": "p4", "ownerId": null, "author": null },
        ]),
        "{mode:?}"
    );

    let data = run(&r, r#"{ user(id: "u1") { posts { id } } }"#).await;
    assert_eq!(data["user"]["posts"], json!([{ "id": "p1" }]), "{mode:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn column_masks_planned() {
    check_masks(Mode::Planned).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn column_masks_level_by_level() {
    check_masks(Mode::Fallback).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ability_limits_cap_reads() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("limits_{mode:?}").to_lowercase()).await;
        // two grants: the larger limit wins
        let every = match mode {
            Mode::Planned => None,
            Mode::Fallback => Some(rank_between(&b, "posts", 0, 100)),
        };

        grant(&mut b, "posts", Grant { filter: every.clone(), limit: ListLimit::Rows(1), ..Default::default() });
        grant(&mut b, "posts", Grant { filter: every, limit: ListLimit::Rows(3), ..Default::default() });
        // one grant without a limit lifts it
        grant(&mut b, "comments", Grant { limit: ListLimit::Rows(1), ..Default::default() });
        grant(&mut b, "comments", Grant::default());
        grant(&mut b, "users", Grant { limit: ListLimit::Rows(2), ..Default::default() });

        let r = b.finish().unwrap();
        let ids = |data: &Json, key: &str| column(data, key, "id").len();
        let data = run(&r, "{ posts(orderBy: {rank: asc}) { id } }").await;
        assert_eq!(ids(&data, "posts"), 3, "{mode:?}");

        assert_eq!(
            ids(&run(&r, "{ posts(limit: 10) { id } }").await, "posts"),
            3,
            "an ability limit beats a larger one asked for"
        );

        assert_eq!(ids(&run(&r, "{ posts(limit: 2) { id } }").await, "posts"), 2, "a smaller one asked for wins");
        assert_eq!(ids(&run(&r, "{ comments { id } }").await, "comments"), 5, "{mode:?}");

        // per parent row in relations
        let data = run(&r, "{ users(orderBy: {rank: asc}) { id comments(orderBy: {rank: asc}) { id } } }").await;
        assert_eq!(
            data["users"],
            json!([{ "id": "u1", "comments": [{ "id": "c3" }] }, { "id": "u2", "comments": [{ "id": "c1" }, { "id": "c5" }] }]),
            "{mode:?}"
        );

        let data = run(&r, r#"{ user(id: "u1") { posts(orderBy: {rank: desc}) { id } } }"#).await;
        assert_eq!(data["user"]["posts"], json!([{ "id": "p2" }, { "id": "p1" }]), "{mode:?}");
    }
}

#[test]
fn a_client_gets_at_most_what_the_rules_or_the_default_allow() {
    use ListLimit::{Default, Rows, Unlimited};

    for (limit, asked, default, rows) in [
        (Default, None, None, None),
        (Default, Some(10), None, Some(10)),
        (Default, None, Some(20), Some(20)),
        (Default, Some(10), Some(20), Some(10)),
        (Default, Some(30), Some(20), Some(20)),
        (Rows(50), None, Some(20), Some(50)),
        (Rows(50), Some(50), Some(20), Some(50)),
        (Rows(50), Some(60), Some(20), Some(50)),
        (Rows(5), Some(10), Some(20), Some(5)),
        (Rows(5), Some(3), None, Some(3)),
        (Unlimited, None, Some(20), None),
        (Unlimited, Some(30), Some(20), Some(30)),
    ] {
        assert_eq!(limit.for_client(asked, default), rows, "{limit:?}, asked for {asked:?}, default {default:?}");
    }
}

#[test]
fn the_default_binds_the_host_only_when_it_names_no_number() {
    assert_eq!(ListLimit::Default.for_host(None, Some(20)), Some(20));
    assert_eq!(ListLimit::Default.for_host(Some(30), Some(20)), Some(30));
    assert_eq!(ListLimit::Rows(5).for_host(Some(30), Some(20)), Some(5), "a rule's limit holds");
    assert_eq!(ListLimit::Unlimited.for_host(None, Some(20)), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_for_exactly_the_ability_limit_reads_it() {
    let mut b = blog_builder("limit_equal").await;
    b.default_limit = Some(1);
    grant(&mut b, "posts", Grant { limit: ListLimit::Rows(2), ..Default::default() });

    let r = b.finish().unwrap();
    assert_eq!(ids(&r, "{ posts(limit: 2) { id } }", "posts").await.len(), 2, "asked for the ability's limit");
}

/// The ids `query` lists under `key`.
async fn ids(r: &rumble_core::Engine, query: &str, key: &str) -> Vec<String> {
    column(&run(r, query).await, key, "id").iter().map(|v| v.as_str().unwrap().to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_count_for_their_model_and_action() {
    let mut b = blog_builder("rule_scope").await;
    // the same unrestricted rule twice is fine
    let users = b.model("users").unwrap();
    b.abilities.allow(users, vec!["read".into(), "delete".into()]);
    b.abilities.allow(users, vec!["read".into()]);

    // restricted for reads, not for deletes
    let drafts = eq(&b, "posts", &["published"], false);
    grant(&mut b, "posts", Grant { filter: Some(drafts), ..Default::default() });

    let posts = b.model("posts").unwrap();
    b.abilities.allow(posts, vec!["delete".into()]);

    // another action's rules don't count for reads
    let comments = b.model("comments").unwrap();
    b.abilities.allow(comments, vec!["delete".into()]);

    let r = b.finish().unwrap();
    assert_eq!(ids(&r, "{ users { id } }", "users").await.len(), 4);
    assert_eq!(ids(&r, "{ posts { id } }", "posts").await, ["p2"]);
    assert!(ids(&r, "{ comments { id } }", "comments").await.is_empty());
    assert_eq!(errors(&r, r#"{ comment(id: "c1") { id } }"#).await, ["comment not found"]);
    assert_eq!(errors(&r, r#"{ post(id: "p1") { id } }"#).await, ["post not found"]);

    // relations to rows the caller can't read are empty
    let data = run(&r, r#"{ user(id: "u1") { posts { id } comments { id } } }"#).await;
    assert_eq!(data["user"], json!({ "posts": [{ "id": "p2" }], "comments": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn restricted_rules_next_to_an_unrestricted_one_are_refused() {
    for unrestricted_first in [true, false] {
        let mut b = blog_builder(&format!("rule_conflict_{unrestricted_first}")).await;
        let users = b.model("users").unwrap();
        let admins = Grant { filter: Some(eq(&b, "users", &["admin"], true)), ..Default::default() };
        if unrestricted_first {
            b.abilities.allow(users, vec!["update".into(), "read".into()]);
            grant(&mut b, "users", admins);
        } else {
            grant(&mut b, "users", admins);
            b.abilities.allow(users, vec!["update".into(), "read".into()]);
        }

        assert_eq!(
            b.finish().err().expect("refused").message(),
            "`users` allows `read` both without and with conditions: the rule without conditions grants everything, \
             so the others have no effect. Remove one of them."
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_rules_answer_per_request() {
    #[derive(Clone)]
    struct Me(Option<&'static str>);

    let mut b = blog_builder("dynamic").await;
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    let comments = b.model("comments").unwrap();
    let owner = filter_path::resolve(b.meta(), posts, &["ownerId"]).unwrap().0;
    // posts: your own, everything for u1, nothing without a user
    let rule = b.abilities.allow(posts, vec!["read".into()]);
    b.abilities.set(
        rule,
        Rule::Dynamic(Arc::new(move |rumble_core::Caller { ctx, .. }| {
            let owner = owner.clone();

            Box::pin(async move {
                let me = ctx.downcast_ref::<Me>().unwrap().0;

                Ok(match me {
                    Some("u1") => rumble_core::Outcome::Allow,
                    Some(id) => Grant::filter(rumble_core::filter::compare(
                        owner,
                        rumble_core::filter::Op::Eq,
                        toasty_core::stmt::Value::from(id.to_string()),
                    ))
                    .into(),
                    None => rumble_core::Outcome::Deny,
                })
            })
        })),
    );

    // users: admins, nothing without a user
    let admins = eq(&b, "users", &["admin"], true);
    let rule = b.abilities.allow(users, vec!["read".into()]);
    b.abilities.set(
        rule,
        Rule::Dynamic(Arc::new(move |rumble_core::Caller { ctx, .. }| {
            let admins = admins.clone();

            Box::pin(async move {
                let me = ctx.downcast_ref::<Me>().unwrap().0;
                Ok(me.map_or(rumble_core::Outcome::Deny, |_| Grant::filter(admins).into()))
            })
        })),
    );

    // comments: a failing rule fails the read
    let rule = b.abilities.allow(comments, vec!["read".into()]);
    b.abilities.set(
        rule,
        Rule::Dynamic(Arc::new(|_| Box::pin(async { Err(rumble_core::Error::new("the rule service is down")) }))),
    );

    let r = b.finish().unwrap();
    let as_user = |me: Option<&'static str>| r.session(Arc::new(Me(me)));
    let list = |me, query: &'static str| {
        let s = as_user(me);
        let r = &r;

        async move {
            let res = r.execute(s, query).await;
            assert!(res.errors.is_empty(), "{:?}", res.errors);
            serde_json::to_value(&res.data).unwrap()
        }
    };

    assert_eq!(column(&list(Some("u1"), "{ posts { id } }").await, "posts", "id").len(), 4);
    assert_eq!(column(&list(Some("u2"), "{ posts { id } }").await, "posts", "id"), [json!("p3")]);
    assert!(column(&list(None, "{ posts { id } }").await, "posts", "id").is_empty());
    assert_eq!(column(&list(Some("u2"), "{ users { id } }").await, "users", "id"), [json!("u1")]);
    assert!(column(&list(None, "{ users { id } }").await, "users", "id").is_empty());

    let res = r.execute(as_user(Some("u1")), "{ comments { id } }").await;
    assert_eq!(res.errors[0].message, "the rule service is down");

    // a rule is resolved once per request, whatever reads it
    let data = list(Some("u2"), r#"{ users { posts { id } } }"#).await;
    assert_eq!(data["users"], json!([{ "posts": [] }]), "u2 reads u1 but not u1's posts");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ability_naming_an_unknown_column_fails_reads() {
    let mut b = blog_builder("unknown_column").await;
    grant(&mut b, "users", Grant { columns: columns(&["id", "nickname"]), ..Default::default() });

    let r = b.finish().unwrap();
    assert_eq!(errors(&r, "{ users { id } }").await, ["unknown column `nickname` in an ability of `users`"]);
}

/// An application filter keeping the rows `keep` approves of, recording
/// what it saw.
fn app_filter(b: &mut Builder, model: &str, seen: Arc<std::sync::Mutex<Vec<Json>>>, keep: fn(&Json) -> bool) {
    let id = b.model(model).unwrap();
    b.abilities.app_filter(
        id,
        vec!["read".into()],
        Arc::new(move |_ctx, rows: rumble_core::FilterRows| {
            let rows = rows.json().unwrap();
            seen.lock().unwrap().extend(rows.iter().cloned());

            let kept = rows.iter().enumerate().filter(|(_, r)| keep(r)).map(|(i, _)| i).collect();
            Box::pin(async move { Ok(kept) })
        }),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_have_to_pass_every_application_filter() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("app_filters_all_{mode:?}").to_lowercase()).await;
        allow_all(&mut b, mode);

        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        app_filter(&mut b, "comments", Default::default(), |c| c["text"] != "nice");
        app_filter(&mut b, "comments", seen.clone(), |c| c["postId"] == "p1");

        let comments = b.model("comments").unwrap();
        b.schema.counts.push(rumble_core::CountConfig::new(comments));

        let r = b.finish().unwrap();
        assert_eq!(ids(&r, "{ comments(orderBy: {rank: asc}) { id } }", "comments").await, ["c2", "c5"], "{mode:?}");
        assert!(seen.lock().unwrap().iter().any(|c| c["text"] == "nice"), "each filter gets every row: {mode:?}");
        assert_eq!(run(&r, "{ commentsCount }").await["commentsCount"], 2, "{mode:?}");

        let data = run(&r, r#"{ post(id: "p1") { comments(orderBy: {rank: asc}) { id } } }"#).await;
        assert_eq!(data["post"]["comments"], json!([{ "id": "c2" }, { "id": "c5" }]), "{mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn application_filters_see_whole_rows_and_page_after_filtering() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("app_filters_{mode:?}").to_lowercase()).await;
        allow_all(&mut b, mode);

        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        app_filter(&mut b, "comments", seen.clone(), |c| c["text"] != "nice");
        app_filter(&mut b, "posts", Arc::new(Default::default()), |p| p["views"].as_i64().unwrap() < 1000);

        let r = b.finish().unwrap();

        let data = run(&r, "{ comments(orderBy: {rank: asc}) { id } }").await;
        assert_eq!(column(&data, "comments", "id"), ["c2", "c3", "c4", "c5"].map(|s| json!(s)), "{mode:?}");

        // the filter saw every column, though only the id was asked for
        let first = seen.lock().unwrap()[0].clone();
        assert_eq!(
            first,
            json!({ "id": "c1", "postId": "p1", "authorId": "u2", "text": "nice", "rank": 1 }),
            "{mode:?}"
        );

        // relation pages count the rows the filters kept
        let data = run(&r, r#"{ post(id: "p1") { comments(orderBy: {rank: asc}, limit: 1) { id } } }"#).await;
        assert_eq!(data["post"]["comments"], json!([{ "id": "c2" }]), "{mode:?}");

        let data = run(&r, r#"{ post(id: "p1") { comments(orderBy: {rank: asc}, offset: 1) { id } } }"#).await;
        assert_eq!(data["post"]["comments"], json!([{ "id": "c5" }]), "{mode:?}");

        // deeper levels are filtered too
        let data =
            run(&r, r#"{ user(id: "u2") { comments(orderBy: {rank: asc}) { id post { id } } posts { id } } }"#).await;

        assert_eq!(
            data["user"],
            json!({ "comments": [{ "id": "c5", "post": { "id": "p1" } }], "posts": [] }),
            "{mode:?}"
        );

        // a filtered row of a non-null belongs-to is missing: an error, not a made up row
        let res = r.execute(r.session(Arc::new(())), r#"{ user(id: "u1") { comments { post { id } } } }"#).await;
        assert_eq!(res.errors.len(), 1, "{mode:?}");
        assert_eq!(serde_json::to_value(&res.errors[0].path).unwrap(), json!(["user", "comments", 0, "post"]));
        // the root list is filtered before it is paged
        assert_eq!(ids(&r, "{ posts(orderBy: {rank: asc}) { id } }", "posts").await, ["p1", "p2", "p4"], "{mode:?}");
    }
}

/// Limits, offsets and counts only count the rows application filters keep.
#[tokio::test(flavor = "multi_thread")]
async fn root_pages_and_counts_follow_application_filters() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("app_filter_pages_{mode:?}").to_lowercase()).await;
        allow_all(&mut b, mode);
        app_filter(&mut b, "comments", Default::default(), |c| c["text"] != "nice");
        // keeps one row in 100 of those inserted below, all with the same rank
        app_filter(&mut b, "posts", Default::default(), |p| {
            p["id"].as_str().unwrap().strip_prefix("post").is_some_and(|n| n.ends_with("00"))
        });

        let comments = b.model("comments").unwrap();
        let posts = b.model("posts").unwrap();
        b.schema.counts.push(rumble_core::CountConfig::new(comments));
        b.schema.counts.push(rumble_core::CountConfig::new(posts));

        let r = b.finish().unwrap();
        let page = |args: &str| format!("{{ comments(orderBy: {{rank: asc}}, {args}) {{ id }} }}");
        assert_eq!(ids(&r, &page("limit: 1"), "comments").await, ["c2"], "{mode:?}");
        assert_eq!(ids(&r, &page("limit: 2, offset: 1"), "comments").await, ["c3", "c4"], "{mode:?}");
        assert_eq!(ids(&r, &page("offset: 3"), "comments").await, ["c5"], "{mode:?}");
        assert_eq!(ids(&r, &page("limit: 5, offset: 9"), "comments").await, Vec::<String>::new(), "{mode:?}");
        assert_eq!(run(&r, "{ commentsCount }").await["commentsCount"], 4, "{mode:?}");

        r.raw(
            "insert into posts (id, title, views, published, rank)
             select 'post' || n, 'many', 0, true, 7 from generate_series(10000, 21999) n",
        )
        .await
        .unwrap();

        assert_eq!(run(&r, "{ postsCount }").await["postsCount"], 120, "{mode:?}");

        // pages far apart fit together, though the order leaves ties
        let mut seen = vec![];
        for offset in (0..130).step_by(50) {
            let query = format!("{{ posts(orderBy: {{rank: asc}}, limit: 50, offset: {offset}) {{ id }} }}");
            seen.extend(ids(&r, &query, "posts").await);
        }

        let expected: Vec<String> = (100..220).map(|n| format!("post{n}00")).collect();
        assert_eq!(seen, expected, "{mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_application_filter_fails_the_read() {
    let mut b = blog_builder("app_filter_fails").await;
    allow_all(&mut b, Mode::Planned);

    let users = b.model("users").unwrap();
    b.abilities.app_filter(
        users,
        vec!["read".into()],
        Arc::new(|_ctx, _rows| Box::pin(async { Err(rumble_core::Error::new("filter broke")) })),
    );

    let r = b.finish().unwrap();
    assert_eq!(errors(&r, "{ users { id } }").await, ["filter broke"]);
    assert_eq!(errors(&r, r#"{ post(id: "p1") { author { id } } }"#).await, ["filter broke"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_hidden_from_ai_callers() {
    #[derive(Clone)]
    struct Ai(bool);

    let mut b = blog_builder("ai_hidden").await;
    allow_all(&mut b, Mode::Planned);

    let users = b.model("users").unwrap();
    let profiles = b.model("profiles").unwrap();
    b.abilities.hide_from_ai(users, columns(&["email"]));
    b.abilities.hide_from_ai(users, columns(&["age"]));
    b.abilities.hide_from_ai(profiles, None);
    b.ai_detect = Some(Arc::new(|ctx: &rumble_core::Ctx| ctx.downcast_ref::<Ai>().is_some_and(|a| a.0)));

    let r = b.finish().unwrap();
    let query = r#"{ user(id: "u1") { name email age profile { bio } } }"#;
    let res = r.execute(r.session(Arc::new(Ai(false))), query).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    assert_eq!(
        serde_json::to_value(&res.data).unwrap()["user"],
        json!({ "name": "Ada", "email": "ada@x", "age": 36, "profile": { "bio": "loves math" } })
    );

    let ai = || r.session(Arc::new(Ai(true)));
    assert!(ai().is_ai());

    let res = r.execute(ai(), query).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    assert_eq!(
        serde_json::to_value(&res.data).unwrap()["user"],
        json!({ "name": "Ada", "email": null, "age": null, "profile": null })
    );

    // filtering or sorting by what is hidden is refused, not matched against nothing
    let res = r.execute(ai(), r#"{ users(where: {email: {eq: "ada@x"}}) { id } }"#).await;
    assert_eq!(res.errors[0].message, "cannot filter by `email` of `users`: it is hidden from AI callers");

    let res = r.execute(ai(), "{ users(orderBy: {age: asc}) { id } }").await;
    assert_eq!(res.errors[0].message, "cannot sort by `age` of `users`: it is hidden from AI callers");

    let res = r.execute(ai(), r#"{ posts(where: {author: {email: {isNull: false}}}) { id } }"#).await;
    assert_eq!(res.errors[0].message, "cannot filter by `email` of `users`: it is hidden from AI callers");

    let res = r.execute(ai(), "{ profiles { id } }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(serde_json::to_value(&res.data).unwrap(), json!({ "profiles": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn hiding_keys_or_unknown_columns_from_ai_is_refused() {
    for (hidden, message) in [
        ("id", "`id` is the primary key of `users`: hide the whole model from AI instead"),
        ("nickname", "unknown column `nickname` hidden from AI on `users`"),
    ] {
        let mut b = blog_builder(&format!("ai_refused_{hidden}")).await;
        let users = b.model("users").unwrap();
        b.abilities.hide_from_ai(users, columns(&[hidden]));
        assert_eq!(b.finish().err().expect("refused").message(), message);
    }
}

// ---------------------------------------------------------------------------
// rules on related rows: planned as EXISTS, the same rows level by level

/// Rules reaching through relations, as Rust users write them with
/// `Post::fields().author().admin().eq(true)`.
fn relational_rules(b: &mut Builder, mode: Mode) {
    use rumble_core::filter::{self, Op};

    // posts of admins, through a belongs-to
    let admin_author = eq(b, "posts", &["author", "admin"], true);
    grant(b, "posts", Grant { filter: Some(admin_author), ..Default::default() });

    // comments on posts by Ada, two belongs-to steps, value first
    let ada = toasty_core::stmt::Expr::eq(
        toasty_core::stmt::Value::from("Ada"),
        path(b, "comments", &["post", "author", "name"]).into_stmt(),
    );

    grant(b, "comments", Grant { filter: Some(ada), ..Default::default() });

    // users with an unpublished post, through a has-many
    let posts = b.model("posts").unwrap();
    let unpublished = filter::any(path(b, "users", &["posts"]), posts, eq(b, "posts", &["published"], false));
    grant(b, "users", Grant { filter: Some(unpublished), ..Default::default() });

    // users whose posts all have views below 1000: u1, and u3 and u4 without posts
    let low = filter::compare(path(b, "posts", &["views"]), Op::Lt, toasty_core::stmt::Value::I64(1000));
    let all_low = every(path(b, "users", &["posts"]), posts, low);
    grant(b, "users", Grant { filter: Some(all_low), columns: columns(&["id", "name", "rank"]), ..Default::default() });

    // profiles of users without a post rated above 4, and whose user is u2 by its name
    let high = filter::compare(path(b, "posts", &["rating"]), Op::Gt, toasty_core::stmt::Value::F64(4.0));
    let none_high = filter::not(filter::any(path(b, "profiles", &["user", "posts"]), posts, high));
    let bob = filter::compare(path(b, "profiles", &["user", "name"]), Op::Ge, toasty_core::stmt::Value::from("Bob"));
    grant(b, "profiles", Grant { filter: Some(filter::and(vec![none_high, bob])), ..Default::default() });

    if mode == Mode::Fallback {
        // matches no post, but makes the planner give up
        let none = rank_between(b, "posts", 100, 200);
        grant(b, "posts", Grant { filter: Some(none), ..Default::default() });
    }
}

async fn check_relational_rules(mode: Mode) {
    let mut b = blog_builder(&format!("relational_{mode:?}").to_lowercase()).await;
    relational_rules(&mut b, mode);

    let r = b.finish().unwrap();
    let (data, sql, fallbacks) = traced(
        &r,
        &format!("Relational{mode:?}"),
        "{ posts(orderBy: {rank: asc}) { id } users(orderBy: {rank: asc}) { id email } comments(orderBy: {rank: asc}) { id } profiles { id } }",
    )
    .await;

    assert_eq!(fallbacks.is_empty(), mode == Mode::Planned, "{fallbacks:?}");

    if mode == Mode::Planned {
        let posts = sql.iter().find(|s| s.contains(r#""posts" r1"#)).unwrap();
        assert!(
            posts.contains(r#"EXISTS (SELECT 1 FROM "users" r2 WHERE r2."id" = r1."owner_id" AND r2."admin" = $1)"#),
            "{posts}"
        );

        let comments = sql.iter().find(|s| s.contains(r#""comments" r1"#)).unwrap();
        assert!(
            comments.contains(r#"EXISTS (SELECT 1 FROM "posts" r2 JOIN "users" r3 ON r3."id" = r2."owner_id" WHERE r2."id" = r1."post_id" AND r3."name" = $1)"#),
            "{comments}"
        );
    }

    assert_eq!(column(&data, "posts", "id"), [json!("p1"), json!("p2")], "{mode:?}");
    assert_eq!(column(&data, "comments", "id"), ["c1", "c2", "c4", "c5"].map(|s| json!(s)), "{mode:?}");

    // u1 by its unpublished post (all columns); u3 and u4 by the all-rule (no email)
    assert_eq!(
        data["users"],
        json!([{ "id": "u1", "email": "ada@x" }, { "id": "u3", "email": null }, { "id": "u4", "email": null }]),
        "{mode:?}"
    );

    assert_eq!(data["profiles"], json!([{ "id": "pr2" }]), "{mode:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relational_rules_planned() {
    check_relational_rules(Mode::Planned).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relational_rules_level_by_level() {
    check_relational_rules(Mode::Fallback).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abilities_as_sql_for_host_queries() {
    use rumble_core::filter::{self, Op};
    use toasty_core::schema::db::Type as Db;

    let mut b = blog_builder("ability_sql").await;
    let posts = b.model("posts").unwrap();
    let users = b.model("users").unwrap();
    let comments = b.model("comments").unwrap();
    let p = |b: &Builder, segments: &[&str]| path(b, "posts", segments);
    let shapes = filter::or(vec![
        filter::and(vec![
            filter::compare(p(&b, &["views"]), Op::Gt, toasty_core::stmt::Value::I64(10)),
            filter::compare(p(&b, &["views"]), Op::Le, toasty_core::stmt::Value::I64(20)),
            filter::compare(p(&b, &["rating"]), Op::Ne, toasty_core::stmt::Value::F64(1.5)),
        ]),
        filter::in_list(
            p(&b, &["id"]),
            vec![toasty_core::stmt::Value::from("p1"), toasty_core::stmt::Value::from("p2")],
        ),
        filter::not(filter::is_null(p(&b, &["body"]))),
        filter::is_not_null(p(&b, &["ownerId"])),
        filter::like(p(&b, &["title"]), "a%".into()),
        filter::ilike(p(&b, &["title"]), "b%".into()),
        toasty_core::stmt::Expr::starts_with(p(&b, &["title"]).into_stmt(), toasty_core::stmt::Value::from("Bo")),
        toasty_core::stmt::Expr::array_is_superset(
            p(&b, &["labels"]).into_stmt(),
            toasty_core::stmt::Value::List(vec!["news".into()]),
        ),
        toasty_core::stmt::Expr::array_intersects(
            p(&b, &["labels"]).into_stmt(),
            toasty_core::stmt::Value::from("tech"),
        ),
        toasty_core::stmt::Expr::eq(
            toasty_core::stmt::Expr::array_length(p(&b, &["labels"]).into_stmt()),
            toasty_core::stmt::Value::I64(2),
        ),
        filter::compare(p(&b, &["author", "age"]), Op::Lt, toasty_core::stmt::Value::I32(30)),
        filter::any(p(&b, &["comments"]), comments, filter::is_null(path(&b, "comments", &["authorId"]))),
    ]);

    grant(&mut b, "posts", Grant { filter: Some(shapes), ..Default::default() });

    let between = rank_between(&b, "users", 1, 2);
    grant(&mut b, "users", Grant { filter: Some(between), ..Default::default() });

    let r = b.finish().unwrap();
    let s = r.session(Arc::new(()));
    let (sql, params) = s.ability_sql(posts, "read", "p").await.unwrap();
    assert_eq!(
        sql,
        concat!(
            r#"(((p."views" > $1) AND (p."views" <= $2) AND (p."rating" <> $3)) OR (p."id" = ANY($4))"#,
            r#" OR (NOT (p."body" IS NULL)) OR (p."owner_id" IS NOT NULL) OR (p."title" LIKE $5)"#,
            r#" OR (p."title" ILIKE $6) OR starts_with(p."title", $7) OR (p."labels" @> $8)"#,
            r#" OR (p."labels" && $9) OR (cardinality(p."labels") = $10)"#,
            r#" OR EXISTS (SELECT 1 FROM "users" r1 WHERE r1."id" = p."owner_id" AND r1."age" < $11)"#,
            r#" OR EXISTS (SELECT 1 FROM "comments" r2 WHERE r2."post_id" = p."id" AND (r2."author_id" IS NULL)))"#,
        )
    );

    let types: Vec<String> = params.iter().map(|p| format!("{:?}", p.ty)).collect();
    let values: Vec<String> = params.iter().map(|p| format!("{:?}", p.value)).collect();
    assert_eq!(params.len(), 11, "{values:?}");
    // values are typed like the column they meet; elements like the array's items
    assert!(matches!(params[0].ty, Db::Integer(8)), "{types:?}");
    assert!(matches!(params[2].ty, Db::Float(8)), "{types:?}");
    assert!(matches!(&params[3].ty, Db::List(inner) if matches!(**inner, Db::Text)), "{types:?}");
    assert!(matches!(&params[7].ty, Db::List(inner) if matches!(**inner, Db::Text)), "{types:?}");
    assert!(matches!(params[8].ty, Db::Text), "an element compared with an array: {types:?}");
    assert!(matches!(params[10].ty, Db::Integer(4)), "{types:?}");

    // no rule: nothing; a rule the planner can't write: an error
    let (sql, params) = s.ability_sql(comments, "read", "c").await.unwrap();
    assert_eq!((sql.as_str(), params.len()), ("FALSE", 0));

    let e = s.ability_sql(users, "read", "u").await.unwrap_err();
    assert_eq!(e.message(), "this ability can't be written as SQL: expression ExprBetween");
}

// ---------------------------------------------------------------------------
// the session API hosts read through

fn map(pairs: Json) -> serde_json::Map<String, Json> {
    pairs.as_object().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_read_find_and_count_through_abilities() {
    use rumble_core::filter::{self, Op};
    use rumble_core::loader::ListArgs;

    let mut b = blog_builder("session_reads").await;
    let published = eq(&b, "posts", &["published"], true);
    grant(&mut b, "posts", Grant { columns: columns(&["id", "title", "rank", "published"]), ..Default::default() });
    grant(&mut b, "posts", Grant { filter: Some(published), ..Default::default() });

    let rule = b.abilities.allow(b.model("users").unwrap(), vec!["read".into()]);
    let _ = rule;
    let r = b.finish().unwrap();
    let posts = r.meta().by_name("posts").unwrap().id;
    let s = r.session(Arc::new(()));
    let rank = path_in(&r, "posts", &["rank"]);

    // find: JSON rows, hidden columns left out
    let rows = s
        .find(
            posts,
            ListArgs {
                filter: Some(filter::compare(rank.clone(), Op::Ge, toasty_core::stmt::Value::I32(2))),
                order: vec![(rank.clone().into_stmt(), toasty_core::stmt::Direction::Desc)],
                limit: Some(2),
                offset: None,
            },
            "read",
        )
        .await
        .unwrap();

    assert_eq!(rows[0]["id"], "p4");
    assert_eq!(rows[0]["views"], 0, "published rows show everything");

    assert_eq!(
        rows[1],
        json!({ "id": "p3", "title": "Bobs post", "rank": 3, "published": true, "body": "b", "views": 5000000000i64, "ownerId": "u2", "rating": 3.0, "labels": [] })
    );

    let rows = s
        .find(
            posts,
            ListArgs {
                offset: Some(1),
                limit: Some(1),
                order: vec![(rank.clone().into_stmt(), toasty_core::stmt::Direction::Asc)],
                filter: None,
            },
            "read",
        )
        .await
        .unwrap();

    assert_eq!(rows, [json!({ "id": "p2", "title": "hello again", "rank": 2, "published": false })]);
    assert!(s.find(posts, ListArgs::default(), "delete").await.unwrap().is_empty(), "no delete rule");

    // read without a selection: rows with their masks, level by level
    let rows = s
        .read(
            posts,
            ListArgs {
                order: vec![(rank.clone().into_stmt(), toasty_core::stmt::Direction::Asc)],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    assert_eq!(rows.len(), 4);

    let views = r.meta().by_name("posts").unwrap().column("views").unwrap().index;
    assert!(!rows[0].is_hidden(views) && rows[1].is_hidden(views));
    assert_eq!(
        rows[1].to_json(r.meta()).unwrap(),
        json!({ "id": "p2", "title": "hello again", "rank": 2, "published": false })
    );

    let id = r.meta().by_name("posts").unwrap().column("id").unwrap().index;
    assert_eq!(rows[1].key(&[id]), [toasty_core::stmt::Value::from("p2")]);
    assert_eq!(rows[1].hkey(&[id]), rumble_core::loader::hkey(&[toasty_core::stmt::Value::from("p2")]));

    let first = s.read_first(posts, ListArgs::default(), None, "read").await.unwrap();
    assert!(first.is_some(), "a single read finds a row");

    // by keys, in the order of the keys; keys the caller can't read are left out
    let keys = ["p3", "nope", "p1"].map(|k| vec![toasty_core::stmt::Value::from(k)]).to_vec();
    let rows = s.read_by_keys(posts, keys, None).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.key(&[id])[0].clone()).collect::<Vec<_>>(),
        ["p3", "p1"].map(toasty_core::stmt::Value::from)
    );

    // a key filter over several fields
    let owner = r.meta().by_name("posts").unwrap().column("ownerId").unwrap().index;
    let pairs = vec![vec!["p1".into(), "u1".into()], vec!["p3".into(), "u9".into()]];
    let filter = rumble_core::loader::key_filter(posts, &[id, owner], pairs);
    let rows = s.find(posts, ListArgs { filter: Some(filter), ..Default::default() }, "read").await.unwrap();
    assert_eq!(rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(), [json!("p1")]);

    let none = rumble_core::loader::key_filter(posts, &[id], vec![]);
    assert!(s.find(posts, ListArgs { filter: Some(none), ..Default::default() }, "read").await.unwrap().is_empty());

    // counts follow the read rules and the filter
    assert_eq!(s.count(posts, None, None).await.unwrap(), 4);

    let unpublished =
        filter::compare(path_in(&r, "posts", &["published"]), Op::Eq, toasty_core::stmt::Value::Bool(false));
    assert_eq!(s.count(posts, Some(unpublished), None).await.unwrap(), 1);
    assert_eq!(s.count(posts, None, Some("delete")).await.unwrap(), 0);
    assert_eq!(s.count(posts, Some(filter::never()), None).await.unwrap(), 0);

    // the key of a row a host resolver returns
    assert_eq!(
        s.key_of_json(posts, &json!({ "id": "p1", "title": "x" })).unwrap(),
        [toasty_core::stmt::Value::from("p1")]
    );
    assert_eq!(s.key_of_json(posts, &json!("p2")).unwrap(), [toasty_core::stmt::Value::from("p2")]);

    assert_eq!(
        s.key_of_json(posts, &json!({ "title": "x" })).unwrap_err().message(),
        "a `posts` row returned by a resolver has no `id`"
    );

    // a GraphQL value for a column
    let meta = r.meta();
    assert_eq!(
        rumble_core::loader::column_value(meta, posts, "views", &async_graphql::Value::from(7)).unwrap(),
        toasty_core::stmt::Value::I64(7)
    );

    assert_eq!(
        rumble_core::loader::column_value(meta, posts, "nope", &async_graphql::Value::Null).unwrap_err().message(),
        "unknown column `nope` on `posts`"
    );

    assert_eq!(rumble_core::loader::key_text(&[toasty_core::stmt::Value::from("p1")]), "p1");
    assert_eq!(rumble_core::loader::key_text(&["p1".into(), toasty_core::stmt::Value::I64(2)]), r#"["p1","2"]"#);
    assert_eq!(rumble_core::loader::key_text(&[toasty_core::stmt::Value::I64(42)]), "42");
}

/// The path `segments` from `model` of a finished engine.
fn path_in(r: &rumble_core::Engine, model: &str, segments: &[&str]) -> toasty_core::stmt::Path {
    filter_path::resolve(r.meta(), r.meta().by_name(model).unwrap().id, segments).unwrap().0
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_write_what_they_may_and_return_it_as_readable() {
    use rumble_core::filter::{self, Op};

    let mut b = blog_builder("session_writes").await;
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);

    grant(
        &mut b,
        "posts",
        Grant { columns: columns(&["id", "title", "rank", "published", "views", "labels"]), ..Default::default() },
    );

    let rule = b.abilities.allow(posts, vec!["create".into(), "delete".into(), "update".into()]);
    let mine = eq(&b, "posts", &["ownerId"], "u2");
    b.abilities.set(rule, Rule::Static(Grant { filter: Some(mine), ..Default::default() }));

    let r = b.finish().unwrap();
    let s = r.session(Arc::new(()));
    let new = map(
        json!({ "id": "p9", "title": "New", "views": 1, "published": false, "ownerId": "u2", "rank": 9, "labels": ["a"] }),
    );

    let created = s.insert(posts, &[new], "create").await.unwrap();
    assert_eq!(
        created,
        [json!({ "id": "p9", "title": "New", "rank": 9, "published": false, "views": 1, "labels": ["a"] })]
    );

    // a row outside the create rule is refused and not kept
    let other = map(json!({ "id": "p8", "title": "x", "views": 1, "published": false, "ownerId": "u1", "rank": 8 }));
    assert_eq!(s.insert(posts, &[other], "create").await.unwrap_err().message(), "Not allowed to create this `posts`");
    assert_eq!(s.count(posts, None, None).await.unwrap(), 5);
    assert!(s.insert(posts, &[], "create").await.unwrap().is_empty());

    let unknown = map(json!({ "id": "p7", "nope": 1 }));
    assert_eq!(s.insert(posts, &[unknown], "create").await.unwrap_err().message(), "unknown column `nope` on `posts`");

    assert_eq!(
        s.insert(users, &[map(json!({ "id": "u9" }))], "create").await.unwrap_err().message(),
        "Not allowed to create `users`"
    );

    // updates change only rows of the rule
    let id = path_in(&r, "posts", &["id"]);
    let all = filter::compare(path_in(&r, "posts", &["views"]), Op::Ge, toasty_core::stmt::Value::I64(0));
    let updated = s.update(posts, all, &map(json!({ "title": "Renamed" })), "update").await.unwrap();
    assert_eq!(updated.iter().map(|p| p["id"].clone()).collect::<Vec<_>>(), [json!("p3"), json!("p9")]);
    assert!(updated.iter().all(|p| p["title"] == "Renamed"));

    let p1 = filter::compare(id.clone(), Op::Eq, toasty_core::stmt::Value::from("p1"));
    assert!(s.update(posts, p1, &map(json!({ "title": "x" })), "update").await.unwrap().is_empty());

    let p9 = filter::compare(id.clone(), Op::Eq, toasty_core::stmt::Value::from("p9"));
    assert_eq!(
        s.update(posts, p9.clone(), &map(json!({ "id": "p10" })), "update").await.unwrap_err().message(),
        "`id` is the primary key of `posts`: update can't change it"
    );

    // deletes return the rows as they were
    let deleted = s.delete(posts, p9.clone(), "delete").await.unwrap();
    assert_eq!(deleted[0]["title"], "Renamed");
    assert!(s.delete(posts, p9, "delete").await.unwrap().is_empty());

    let p1 = filter::compare(id, Op::Eq, toasty_core::stmt::Value::from("p1"));
    assert!(s.delete(posts, p1, "delete").await.unwrap().is_empty(), "outside the delete rule");
    assert_eq!(s.count(posts, None, None).await.unwrap(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_inside_a_transaction_see_its_writes() {
    let mut b = blog_builder("tx_reads").await;
    allow_all(&mut b, Mode::Planned);

    let posts = b.model("posts").unwrap();
    b.abilities.allow(posts, vec!["create".into()]);

    let r = b.finish().unwrap();
    let tx = r.session(Arc::new(())).begin().await.unwrap();
    let new = map(json!({ "id": "p9", "title": "Draft", "views": 0, "published": false, "ownerId": "u3", "rank": 9 }));
    tx.session().insert(posts, &[new], "create").await.unwrap();

    let query = r#"query InTx { user(id: "u3") { posts { title author { name } } } }"#;
    let res = r.execute(tx.session().clone(), query).await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    assert_eq!(
        serde_json::to_value(&res.data).unwrap()["user"]["posts"],
        json!([{ "title": "Draft", "author": { "name": "Cyd" } }])
    );

    let outside = run(&r, r#"{ user(id: "u3") { posts { title } } }"#).await;
    assert_eq!(outside["user"]["posts"], json!([]), "not before the commit");
    tx.rollback().await.unwrap();
    assert_eq!(run(&r, r#"{ user(id: "u3") { posts { title } } }"#).await["user"]["posts"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn count_queries_count_what_the_caller_may_read() {
    let mut b = blog_builder("counts").await;
    let posts = b.model("posts").unwrap();
    let users = b.model("users").unwrap();
    let published = eq(&b, "posts", &["published"], true);
    grant(&mut b, "posts", Grant { filter: Some(published), ..Default::default() });
    b.abilities.allow(users, vec!["read".into()]);
    b.schema.counts.push(rumble_core::CountConfig::new(posts));

    let mut users_count = rumble_core::CountConfig::new(users);
    users_count.name = Some("people".into());
    users_count.is_allowed = Some(Arc::new(|rumble_core::Caller { ctx, .. }| {
        Box::pin(async move { Ok(ctx.downcast_ref::<bool>() == Some(&true)) })
    }));
    b.schema.counts.push(users_count);

    let r = b.finish().unwrap();
    let data = run(&r, r#"{ postsCount all: postsCount(where: {views: {lt: 100}}) byBob: postsCount(where: {author: {name: {eq: "Bob"}}}) }"#).await;
    assert_eq!(data, json!({ "postsCount": 3, "all": 2, "byBob": 1 }));

    let res = r.execute(r.session(Arc::new(true)), "{ people(where: {age: {isNull: true}}) }").await;
    assert_eq!(serde_json::to_value(&res.data).unwrap(), json!({ "people": 1 }));

    let res = r.execute(r.session(Arc::new(false)), "{ people }").await;
    assert_eq!(res.errors[0].message, "Not allowed");
}

/// An engine whose `posts` and `users` read rule is the `Expr` in the
/// request context, to see how the planner writes expressions.
async fn rule_from_context(name: &str) -> rumble_core::Engine {
    let mut b = blog_builder(name).await;
    for model in ["posts", "users"] {
        let id = b.model(model).unwrap();
        let rule = b.abilities.allow(id, vec!["read".into()]);
        b.abilities.set(
            rule,
            Rule::Dynamic(Arc::new(|rumble_core::Caller { ctx, .. }| {
                let expr = ctx.downcast_ref::<toasty_core::stmt::Expr>().cloned();
                Box::pin(async move { Ok(expr.map_or(rumble_core::Outcome::Deny, |e| Grant::filter(e).into())) })
            })),
        );
    }

    b.finish().unwrap()
}

/// The SQL of `rule` on `model`, its parameters' types and values, or why
/// the planner can't write it.
async fn sql_of(
    r: &rumble_core::Engine,
    model: &str,
    rule: toasty_core::stmt::Expr,
) -> Result<(String, Vec<String>), String> {
    let id = r.meta().by_name(model).unwrap().id;
    match r.session(Arc::new(rule)).ability_sql(id, "read", "t").await {
        Ok((sql, params)) => Ok((sql, params.iter().map(|p| format!("{:?} {:?}", p.ty, p.value)).collect())),
        Err(e) => Err(e.message().to_string()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_planner_writes_expressions_as_sql() {
    use rumble_core::filter::{self, Op};
    use toasty_core::stmt::Expr;
    use toasty_core::stmt::Value as V;
    use toasty_core::stmt::{BinaryOp, ExprAnd, ExprLike};

    let r = rule_from_context("planner_sql").await;
    let p = |segments: &[&str]| path_in(&r, "posts", segments);
    let ok = |res: Result<(String, Vec<String>), String>| res.unwrap();
    let cant = |res: Result<(String, Vec<String>), String>| {
        res.unwrap_err().replace("this ability can't be written as SQL: ", "")
    };

    // values on both sides are typed by their own kind
    for (value, ty) in [
        (V::Bool(true), "Boolean"),
        (V::I8(1), "Integer(2)"),
        (V::I16(1), "Integer(2)"),
        (V::I32(1), "Integer(4)"),
        (V::I64(1), "Integer(8)"),
        (V::U8(1), "Integer(4)"),
        (V::U16(1), "Integer(4)"),
        (V::U32(1), "Integer(8)"),
        (V::U64(1), "Integer(8)"),
        (V::F32(1.0), "Float(4)"),
        (V::F64(1.0), "Float(8)"),
        (V::from("x"), "Text"),
        (V::List(vec![V::I32(1)]), "List(Integer(4))"),
        (V::List(vec![]), "List(Text)"),
    ] {
        let (sql, params) = ok(sql_of(&r, "posts", Expr::eq(value.clone(), value.clone())).await);
        assert_eq!(sql, "($2 = $1)", "the side typing the other comes first");
        assert!(params.iter().all(|p| p.starts_with(&format!("{ty} "))), "{value:?}: {params:?}");
    }

    // a value against a column takes the column's type, also for NULL
    let (sql, params) = ok(sql_of(&r, "posts", filter::compare(p(&["title"]), Op::Ne, V::Null)).await);
    assert_eq!((sql.as_str(), params), (r#"(t."title" <> $1)"#, vec!["Text Null".to_string()]));

    let (sql, params) = ok(sql_of(&r, "posts", Expr::eq(V::I64(3), p(&["views"]).into_stmt())).await);
    assert_eq!((sql.as_str(), params), (r#"($1 = t."views")"#, vec!["Integer(8) I64(3)".to_string()]));

    // a list against a scalar column is a list of its type
    let (_, params) =
        ok(sql_of(&r, "posts", Expr::array_is_superset(V::List(vec!["a".into()]), p(&["title"]).into_stmt())).await);

    assert_eq!(params, ["List(Text) List([String(\"a\")])"]);

    // logic: empty AND and OR, nested NOT
    let empty_and = Expr::And(ExprAnd { operands: vec![] });
    assert_eq!(
        ok(sql_of(&r, "posts", Expr::or_from_vec(vec![empty_and, filter::is_null(p(&["body"]))])).await).0,
        r#"(TRUE OR (t."body" IS NULL))"#
    );

    assert_eq!(
        ok(sql_of(&r, "posts", Expr::not(Expr::not(filter::is_null(p(&["body"]))))).await).0,
        r#"(NOT (NOT (t."body" IS NULL)))"#
    );

    // IN: lists of values, an empty list, but not records or expressions
    let title = || p(&["title"]).into_stmt();
    let (sql, params) =
        ok(sql_of(&r, "posts", Expr::in_list(title(), Expr::list([Expr::from(V::from("a")), V::from("b").into()])))
            .await);

    assert_eq!((sql.as_str(), params.len()), (r#"(t."title" = ANY($1))"#, 1));
    assert_eq!(ok(sql_of(&r, "posts", Expr::in_list(title(), Expr::list(Vec::<Expr>::new()))).await).0, "FALSE");

    assert_eq!(
        cant(sql_of(&r, "posts", Expr::in_list(title(), Expr::list([title()]))).await),
        "IN with something else than a list of values"
    );

    assert_eq!(
        cant(sql_of(&r, "posts", Expr::in_list(title(), title())).await),
        "IN with something else than a list of values"
    );

    // a record of one field is a newtype around the value
    let record = |values: &[&str]| {
        let values = values.iter().map(|v| V::from(*v)).collect();
        V::List(vec![V::Record(toasty_core::stmt::ValueRecord::from_vec(values))])
    };

    let (sql, params) = ok(sql_of(&r, "posts", Expr::in_list(title(), record(&["a"]))).await);
    assert_eq!((sql.as_str(), params), (r#"(t."title" IN ($1))"#, vec!["Text String(\"a\")".to_string()]));

    let two = cant(sql_of(&r, "posts", Expr::in_list(title(), record(&["a", "b"]))).await);
    assert_eq!(two, "a value of several columns");

    // LIKE with an escape character, quoted
    let like = |escape| {
        Expr::Like(ExprLike {
            expr: Box::new(title()),
            pattern: Box::new(V::from("a!%").into()),
            escape,
            case_insensitive: false,
        })
    };

    assert_eq!(ok(sql_of(&r, "posts", like(Some('!'))).await).0, r#"(t."title" LIKE $1 ESCAPE '!')"#);
    assert_eq!(ok(sql_of(&r, "posts", like(Some('\''))).await).0, r#"(t."title" LIKE $1 ESCAPE '''')"#);

    // a column through belongs-to relations, as a value
    let (sql, _) = ok(sql_of(&r, "posts", filter::is_null(p(&["author", "email"]))).await);
    assert_eq!(sql, r#"((SELECT r1."email" FROM "users" r1 WHERE r1."id" = t."owner_id" LIMIT 1) IS NULL)"#);

    let (sql, params) = ok(sql_of(&r, "posts", filter::compare(p(&["author", "age"]), Op::Ge, V::I32(18))).await);
    assert_eq!(sql, r#"EXISTS (SELECT 1 FROM "users" r1 WHERE r1."id" = t."owner_id" AND r1."age" >= $1)"#);
    assert_eq!(params, ["Integer(4) I32(18)"]);

    // a value first only reads as EXISTS for = and <>
    let (sql, _) =
        ok(sql_of(&r, "posts", Expr::binary_op(V::I32(18), BinaryOp::Lt, p(&["author", "age"]).into_stmt())).await);

    assert_eq!(sql, r#"($1 < (SELECT r1."age" FROM "users" r1 WHERE r1."id" = t."owner_id" LIMIT 1))"#);

    // what it can't write
    let u = |segments: &[&str]| path_in(&r, "users", segments);
    assert_eq!(
        cant(sql_of(&r, "posts", Expr::binary_op(p(&["views"]).into_stmt(), BinaryOp::Add, V::I64(1))).await),
        "operator +"
    );

    assert_eq!(cant(sql_of(&r, "posts", rank_between_in(&r, "posts")).await), "expression ExprBetween");

    assert_eq!(
        cant(sql_of(&r, "users", filter::compare(u(&["posts", "title"]), Op::Eq, V::from("x"))).await),
        "a path through a has-many relation"
    );

    let posts = r.meta().by_name("posts").unwrap().id;
    let comments = r.meta().by_name("comments").unwrap().id;
    assert_eq!(
        cant(sql_of(&r, "users", filter::any(u(&["posts", "author", "posts"]), posts, filter::always())).await),
        "a path through a has-many relation"
    );

    assert_eq!(
        cant(sql_of(&r, "users", filter::any(u(&["name"]), posts, filter::always())).await),
        "IN with a subquery on a column"
    );

    assert_eq!(
        cant(sql_of(&r, "users", filter::any(u(&["posts"]), comments, filter::always())).await),
        "a subquery of another model"
    );

    let mut ordered = toasty_core::stmt::Query::new_select(posts, filter::always());
    ordered.order_by = Some(toasty_core::stmt::OrderBy { exprs: vec![] });

    assert_eq!(
        cant(sql_of(&r, "users", Expr::in_subquery(u(&["posts"]).into_stmt(), ordered)).await),
        "a subquery with limit or order"
    );

    assert_eq!(
        cant(
            sql_of(
                &r,
                "users",
                Expr::in_subquery(V::from("x"), toasty_core::stmt::Query::new_select(posts, filter::always()))
            )
            .await
        ),
        "IN with a subquery on something else than a relation"
    );

    let outer = Expr::ref_field(1, toasty_core::schema::app::FieldId { model: posts, index: 0 });
    assert_eq!(cant(sql_of(&r, "posts", Expr::eq(outer, V::from("x"))).await), "a reference to an outer query");
    assert_eq!(cant(sql_of(&r, "posts", Expr::from(V::I32(1))).await), "expression I32");

    // a has-many reached through a belongs-to, and its rows' own relations
    let (sql, _) = ok(sql_of(
        &r,
        "posts",
        filter::any(p(&["author", "comments"]), comments, filter::is_null(path_in(&r, "comments", &["post", "body"]))),
    )
    .await);

    assert_eq!(
        sql,
        r#"EXISTS (SELECT 1 FROM "users" r1, "comments" r2 WHERE r1."id" = t."owner_id" AND r2."author_id" = r1."id" AND ((SELECT r3."body" FROM "posts" r3 WHERE r3."id" = r2."post_id" LIMIT 1) IS NULL))"#
    );
}

/// `rank BETWEEN 0 AND 1` on a finished engine.
fn rank_between_in(r: &rumble_core::Engine, model: &str) -> toasty_core::stmt::Expr {
    toasty_core::stmt::Expr::between(
        path_in(r, model, &["rank"]).into_stmt(),
        toasty_core::stmt::Value::I32(0),
        toasty_core::stmt::Value::I32(1),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn expressions_the_planner_writes_select_the_same_rows() {
    use rumble_core::filter::{self, Op};
    use toasty_core::stmt::{Expr, Value as V};

    // the same rules, planned and level by level (one more rule the planner
    // can't write, matching nothing, makes it give up)
    let r = rule_from_context("planner_rows").await;
    let p = |segments: &[&str]| path_in(&r, "posts", segments);
    let posts = r.meta().by_name("posts").unwrap().id;
    let comments = r.meta().by_name("comments").unwrap().id;
    let rules: Vec<(Expr, &[&str])> = vec![
        (filter::compare(p(&["author", "age"]), Op::Ge, V::I32(18)), &["p1", "p2"]),
        (Expr::eq(V::from("Bob"), p(&["author", "name"]).into_stmt()), &["p3"]),
        (Expr::ne(p(&["author", "name"]).into_stmt(), V::from("Bob")), &["p1", "p2"]),
        (Expr::starts_with(p(&["title"]).into_stmt(), V::from("hello")), &["p2"]),
        (Expr::eq(Expr::array_length(p(&["labels"]).into_stmt()), V::I64(1)), &["p2", "p4"]),
        (Expr::array_intersects(p(&["labels"]).into_stmt(), V::List(vec!["news".into(), "x".into()])), &["p1", "p4"]),
        (
            filter::any(
                p(&["author", "comments"]),
                comments,
                filter::compare(path_in(&r, "comments", &["rank"]), Op::Gt, V::I32(4)),
            ),
            &["p3"],
        ),
        (
            every(p(&["comments"]), comments, filter::is_not_null(path_in(&r, "comments", &["authorId"]))),
            &["p1", "p3", "p4"],
        ),
        (filter::not(filter::any(p(&["comments"]), comments, filter::always())), &["p4"]),
    ];

    let _ = posts;
    let mut failed = vec![];
    for (rule, want) in rules {
        for fallback in [false, true] {
            let rule =
                if fallback { filter::or(vec![rule.clone(), rank_between_in(&r, "posts")]) } else { rule.clone() };

            let rule =
                if fallback { filter::and(vec![rule, filter::compare(p(&["rank"]), Op::Gt, V::I32(1))]) } else { rule };

            let want: Vec<&str> =
                if fallback { want.iter().copied().filter(|id| *id != "p1").collect() } else { want.to_vec() };

            let res = r.execute(r.session(Arc::new(rule.clone())), "{ posts(orderBy: {rank: asc}) { id } }").await;
            let data = serde_json::to_value(&res.data).unwrap();
            let got: Vec<String> =
                data["posts"].as_array().into_iter().flatten().map(|v| v["id"].as_str().unwrap().to_string()).collect();

            if got != want || !res.errors.is_empty() {
                failed.push(format!("fallback {fallback}: {rule:?}\n  got {got:?} want {want:?} {:?}", res.errors));
            }
        }
    }

    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_or_is_false() {
    let r = rule_from_context("empty_or").await;
    let empty = toasty_core::stmt::Expr::Or(toasty_core::stmt::ExprOr { operands: vec![] });
    let (sql, _) = sql_of(&r, "posts", empty).await.unwrap();
    assert_eq!(sql, "FALSE", "an empty OR");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_on_a_related_null_grants_the_same_rows_level_by_level() {
    use rumble_core::filter;
    use toasty_core::stmt::Expr;

    let r = rule_from_context("related_null").await;
    let rule =
        filter::or(vec![filter::is_null(path_in(&r, "posts", &["author", "email"])), rank_between_in(&r, "posts")]);

    let res = r.execute(r.session(Arc::new(rule)), "{ posts(orderBy: {rank: asc}) { id } }").await;
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let data = serde_json::to_value(&res.data).unwrap();
    // p1 by the rank rule, p4 by the missing author
    assert_eq!(column(&data, "posts", "id"), [json!("p1"), json!("p4")], "grants more level by level");

    // statements besides reads take the rule through Toasty, too
    let posts = r.meta().by_name("posts").unwrap().id;
    let null = |segments: &[&str]| filter::is_null(path_in(&r, "posts", segments));
    for (rule, count) in [(null(&["author", "email"]), 1), (Expr::not(null(&["author", "email"])), 3)] {
        assert_eq!(r.session(Arc::new(rule)).count(posts, None, None).await.unwrap(), count);
    }
}

// ---------------------------------------------------------------------------
// models from Rust structs: every integer width, floats, lists

#[derive(Debug, toasty::Model)]
#[table = "gadgets"]
struct Gadget {
    #[key]
    id: u64,
    tiny: i8,
    small: i16,
    int: i32,
    big: i64,
    ubyte: u8,
    ushort: u16,
    uint: u32,
    single: f32,
    double: f64,
    on: bool,
    label: Option<String>,
    tags: Vec<String>,
    counts: Vec<i64>,
}

const GADGETS_DDL: &str = "create table gadgets (id int8 primary key, tiny int2 not null, small int2 not null,
    int int4 not null, big int8 not null, ubyte int2 not null, ushort int4 not null, uint int8 not null,
    single float4 not null, double float8 not null, \"on\" bool not null, label text, tags text[] not null,
    counts int8[] not null);
  insert into gadgets values (1, -8, -16, -32, -64, 8, 16, 32, 0.5, 0.25, true, 'one', '{a,b}', '{1,2}'),
    (2, 127, 32767, 2147483647, 9007199254740993, 255, 65535, 4294967295, -1.5, 1e300, false, null, '{}', '{}');";

#[tokio::test(flavor = "multi_thread")]
async fn rust_models_read_every_integer_width() {
    let url = database("gadgets", GADGETS_DDL);
    let mut db = toasty::Db::builder();
    db.models(toasty::models!(Gadget));

    let db = db.build(rumble_core::sql_bridge::Bridge(PostgreSQL::new(&url).unwrap())).await.unwrap();
    let mut b = Builder::new(db, common::runtime()).unwrap();
    {
        let gadgets = b.model("gadget").unwrap();
        let m = b.meta().model(gadgets).clone();
        let kind = |name: &str| format!("{:?}", m.column(name).unwrap().kind);
        for (column, want) in [
            ("id", "Id"),
            ("tiny", "Int"),
            ("small", "Int"),
            ("int", "Int"),
            ("big", "BigInt"),
            ("ubyte", "Int"),
            ("ushort", "Int"),
            ("uint", "BigInt"),
            ("single", "Float"),
            ("double", "Float"),
            ("on", "Boolean"),
            ("label", "String"),
            ("tags", "String"),
            ("counts", "BigInt"),
        ] {
            assert_eq!(kind(column), want, "{column}");
        }

        assert!(m.column("tags").unwrap().list && !m.column("tags").unwrap().text, "fuzzy search skips arrays");
        assert!(m.column("label").unwrap().text && m.column("label").unwrap().nullable);
        assert!(!m.column("tiny").unwrap().text && m.column("id").unwrap().primary_key);
        assert_eq!(m.primary_key, [0]);
        assert_eq!(m.field_count, 14);
        assert_eq!(m.column_by_index(3).unwrap().name, "int");
        assert!(b.meta().by_name("gadgets").is_err());
        assert_eq!(b.meta().by_name("nope").unwrap_err().message(), "unknown model `nope`");
        assert_eq!(b.meta().models().count(), 1);
    }

    let gadgets = b.model("gadget").unwrap();
    b.schema.objects.push(ObjectConfig::new(gadgets, "Gadget"));

    let mut q = QueryConfig::new(gadgets);
    q.list_name = Some("gadgets".into());
    q.single_name = Some("gadget".into());
    b.schema.queries.push(q);
    b.abilities.allow(gadgets, vec!["read".into()]);

    let r = b.finish().unwrap();
    let fields = "id tiny small int big ubyte ushort uint single double on label tags counts";
    let (data, _, fallbacks) =
        traced(&r, "Gadgets", &format!("{{ gadgets(orderBy: {{id: asc}}) {{ {fields} }} }}")).await;

    assert!(fallbacks.is_empty(), "{fallbacks:?}");

    assert_eq!(
        data["gadgets"],
        json!([
            { "id": "1", "tiny": -8, "small": -16, "int": -32, "big": -64, "ubyte": 8, "ushort": 16, "uint": 32,
              "single": 0.5, "double": 0.25, "on": true, "label": "one", "tags": ["a", "b"], "counts": [1, 2] },
            { "id": "2", "tiny": 127, "small": 32767, "int": 2147483647, "big": "9007199254740993", "ubyte": 255,
              "ushort": 65535, "uint": 4294967295u32, "single": -1.5, "double": 1e300, "on": false, "label": null,
              "tags": [], "counts": [] },
        ])
    );

    let cases: &[(&str, &[&str])] = &[
        ("{ tiny: { lt: 0 } }", &["1"]),
        ("{ ubyte: { gt: 200 } }", &["2"]),
        ("{ uint: { gte: 4294967295 } }", &["2"]),
        ("{ big: { eq: 9007199254740993 } }", &["2"]),
        ("{ single: { lt: 0 } }", &["2"]),
        ("{ on: { eq: true } }", &["1"]),
        (r#"{ id: { in: ["2"] } }"#, &["2"]),
        ("{ counts: { arrayContains: [2] } }", &["1"]),
        (r#"{ label: { isNull: true } }"#, &["2"]),
    ];

    check_filters(&r, "gadgets", cases).await;
}

// ---------------------------------------------------------------------------
// conversions between Toasty values, JSON and GraphQL values

mod values {
    use async_graphql::Value as Gql;
    use rumble_core::meta::ScalarKind as K;
    use rumble_core::value::*;
    use serde_json::json;
    use toasty_core::stmt::Type as T;
    use toasty_core::stmt::Value as V;

    #[test]
    fn to_json_as_reads_text_as_the_kind() {
        assert_eq!(to_json_as(&V::Null, K::Json), json!(null));
        assert_eq!(to_json_as(&V::from("p1"), K::Id), json!("p1"));
        // ids are strings whatever the column type
        assert_eq!(to_json_as(&V::I64(42), K::Id), json!("42"));
        assert_eq!(to_json_as(&V::U8(7), K::Id), json!("7"));
        assert_eq!(to_json_as(&V::List(vec![V::I32(1), V::I32(2)]), K::Id), json!(["1", "2"]));
        // JSON documents and numbers arrive as text
        assert_eq!(to_json_as(&V::from(r#"{"a":[1,true]}"#), K::Json), json!({ "a": [1, true] }));
        assert_eq!(to_json_as(&V::from("not json"), K::Json), json!("not json"));
        assert_eq!(to_json_as(&V::from("12.50"), K::Float), json!(12.5));
        assert_eq!(to_json_as(&V::from("-3"), K::Int), json!(-3.0));
        assert_eq!(to_json_as(&V::from("9007199254740993"), K::BigInt), json!(9007199254740992.0), "as f64");
        assert_eq!(to_json_as(&V::from("NaN"), K::Float), json!("NaN"), "no JSON number for NaN");
        assert_eq!(to_json_as(&V::from("abc"), K::Float), json!("abc"));
        assert_eq!(to_json_as(&V::from("2024-05-01"), K::Date), json!("2024-05-01"));
        assert_eq!(to_json_as(&V::I32(5), K::Int), json!(5));
        assert_eq!(to_json_as(&V::List(vec![V::from("1.5"), V::Null]), K::Float), json!([1.5, null]));
    }

    const UUID: &str = "01900000-0000-7000-8000-000000000001";

    #[test]
    fn from_json_as_reads_the_kind_into_the_type() {
        assert_eq!(from_json_as(&T::I32, K::Int, &json!(null)).unwrap(), V::Null);

        assert_eq!(
            from_json_as(&T::List(Box::new(T::I32)), K::Int, &json!([1, 2])).unwrap(),
            V::List(vec![V::I32(1), V::I32(2)])
        );

        // JSON documents are written as their text
        assert_eq!(from_json_as(&T::String, K::Json, &json!({ "a": 1 })).unwrap(), V::from(r#"{"a":1}"#));
        assert_eq!(from_json_as(&T::String, K::Json, &json!("x")).unwrap(), V::from(r#""x""#));
        // ids arrive as strings, also for integer keys
        assert_eq!(from_json_as(&T::I64, K::Id, &json!("42")).unwrap(), V::I64(42));
        assert_eq!(from_json_as(&T::I32, K::Id, &json!("-1")).unwrap(), V::I32(-1));
        assert_eq!(from_json_as(&T::I32, K::Id, &json!(3)).unwrap(), V::I32(3));
        assert_eq!(from_json_as(&T::I64, K::Id, &json!("4x")).unwrap_err().message(), "`4x` is not a valid id");
        assert_eq!(from_json_as(&T::String, K::Id, &json!("4x")).unwrap(), V::from("4x"));
        assert_eq!(from_json_as(&T::Uuid, K::Id, &json!("a-b")).unwrap_err().message(), "`a-b` is not a valid id");
        assert_eq!(from_json_as(&T::Uuid, K::Id, &json!(UUID)).unwrap(), V::Uuid(UUID.parse().unwrap()));
    }

    #[test]
    fn to_json_writes_every_value() {
        let cases = [
            (V::Null, json!(null)),
            (V::Bool(false), json!(false)),
            (V::I8(-8), json!(-8)),
            (V::I16(-16), json!(-16)),
            (V::I32(-32), json!(-32)),
            (V::I64(i64::MIN), json!(i64::MIN)),
            (V::U8(8), json!(8)),
            (V::U16(16), json!(16)),
            (V::U32(u32::MAX), json!(u32::MAX)),
            (V::U64(u64::MAX), json!(u64::MAX)),
            (V::F32(0.5), json!(0.5)),
            (V::F64(-2.25), json!(-2.25)),
            (V::F64(f64::NAN), json!(null)),
            (V::F32(f32::INFINITY), json!(null)),
            (V::from("s"), json!("s")),
            (V::List(vec![V::I8(1), V::from("x")]), json!([1, "x"])),
            (V::Record(toasty_core::stmt::ValueRecord::from_vec(vec![V::I32(1), V::Null])), json!([1, null])),
        ];

        for (value, want) in cases {
            assert_eq!(to_json(&value), want, "{value:?}");
        }

        assert_eq!(to_json(&V::Bytes(vec![1, 2])), json!("AQI="));
        assert_eq!(to_json(&V::Uuid(UUID.parse().unwrap())), json!(UUID));
    }

    #[test]
    fn graphql_values_out() {
        let list = V::List(vec![V::from("a"), V::from("b")]);
        for (value, kind, shown) in [
            (V::Null, K::String, Gql::Null),
            (V::from("x"), K::Id, Gql::from("x")),
            (V::from("x"), K::String, Gql::from("x")),
            (V::Bool(true), K::Boolean, Gql::Boolean(true)),
            (V::I32(3), K::Int, Gql::from(3)),
            (V::I64(3), K::Int, Gql::from(3)),
            (V::I64(1 << 40), K::BigInt, Gql::from(1i64 << 40)),
            (V::I64(5), K::Id, Gql::from("5")),
            (V::from(r#"{"a":1}"#), K::Json, Gql::from_json(json!({ "a": 1 })).unwrap()),
            (V::from("1.5"), K::Float, Gql::from(1.5)),
            (V::F32(0.1), K::Float, Gql::from(0.1)),
            (list, K::String, Gql::List(vec![Gql::from("a"), Gql::from("b")])),
        ] {
            assert_eq!(to_gql_as(&value, kind).unwrap(), shown, "{value:?}");
        }
    }

    /// The numbers of JavaScript are exact up to 2^53 - 1, so that is where a
    /// `BigInt` becomes text.
    #[test]
    fn integers_are_numbers_as_long_as_javascript_keeps_them() {
        const MAX: i64 = 9_007_199_254_740_991;
        for exact in [0, -5, MAX, -MAX] {
            assert_eq!(to_gql_as(&V::I64(exact), K::BigInt).unwrap(), Gql::from(exact));
        }

        for rounded in [MAX + 1, -MAX - 1, i64::MAX, i64::MIN] {
            assert_eq!(to_gql_as(&V::I64(rounded), K::BigInt).unwrap(), Gql::from(rounded.to_string()));
        }

        assert_eq!(to_gql_as(&V::U64(u64::MAX), K::BigInt).unwrap(), Gql::from(u64::MAX.to_string()));
    }

    #[test]
    fn numbers_without_a_form_in_graphql_are_errors() {
        for value in [
            V::F64(f64::NAN),
            V::F64(f64::NEG_INFINITY),
            V::F32(f32::INFINITY),
            V::from("NaN"),
            V::from("Infinity"),
            V::List(vec![V::F64(1.0), V::F64(f64::NAN)]),
        ] {
            let error = to_gql_as(&value, K::Float).unwrap_err();
            assert!(error.message().starts_with("GraphQL has no number for "), "{value:?}: {}", error.message());
        }

        assert_eq!(to_gql_as(&V::from("NaN"), K::String).unwrap(), Gql::from("NaN"));
    }

    /// The expected numbers are what Postgres 16 writes for each `real`.
    #[test]
    fn reals_read_like_postgres_writes_them() {
        for (value, written) in [
            (0.1f32, 0.1),
            (0.25, 0.25),
            (36777448.0, 36777448.0),
            (16777216.0, 16777216.0),
            (1e30, 1e30),
            (f32::MAX, 3.4028235e38),
            (f32::from_bits(1), 1e-45),
            (-1.1754944e-38, -1.1754944e-38),
        ] {
            assert_eq!(rumble_core::value::real(value), written);
        }
    }

    #[test]
    fn from_json_checks_the_type() {
        let ok = |ty: T, json: serde_json::Value| from_json(&ty, &json).unwrap();
        assert_eq!(ok(T::I8, json!(null)), V::Null);
        assert_eq!(ok(T::String, json!("s")), V::from("s"));
        assert_eq!(ok(T::String, json!(12)), V::from("12"));
        assert_eq!(ok(T::String, json!(true)), V::from("true"));
        assert_eq!(ok(T::Uuid, json!(UUID)), V::Uuid(UUID.parse().unwrap()));
        assert_eq!(ok(T::Bytes, json!("AQI=")), V::Bytes(vec![1, 2]));
        assert_eq!(ok(T::Bool, json!(true)), V::Bool(true));
        assert_eq!(ok(T::I8, json!(-3)), V::I8(-3));
        assert_eq!(ok(T::I16, json!("12")), V::I16(12), "numeric text");
        assert_eq!(ok(T::I32, json!(2.0)), V::I32(2));
        assert_eq!(ok(T::I64, json!(i64::MAX)), V::I64(i64::MAX));
        assert_eq!(ok(T::U8, json!(255)), V::U8(255));
        assert_eq!(ok(T::U16, json!(65535)), V::U16(65535));
        assert_eq!(ok(T::U32, json!(7)), V::U32(7));
        assert_eq!(ok(T::U64, json!(7)), V::U64(7));
        assert_eq!(ok(T::F32, json!(1.5)), V::F32(1.5));
        assert_eq!(ok(T::F64, json!(3)), V::F64(3.0));
        assert_eq!(ok(T::List(Box::new(T::Bool)), json!([true, null])), V::List(vec![V::Bool(true), V::Null]));

        let err = |ty: T, json: serde_json::Value| from_json(&ty, &json).unwrap_err().message().to_string();
        assert_eq!(err(T::Bool, json!("yes")), r#"expected a value of type Bool, got "yes""#);
        assert_eq!(err(T::I32, json!("x")), r#"expected a value of type I32, got "x""#);
        assert_eq!(err(T::I32, json!(2.9)), "expected a value of type I32, got 2.9");
        assert_eq!(err(T::I32, json!([1])), "expected a value of type I32, got [1]");
        assert_eq!(err(T::F64, json!("1.5")), r#"expected a value of type F64, got "1.5""#);
        assert_eq!(err(T::String, json!({})), "expected a value of type String, got {}");
        assert_eq!(err(T::List(Box::new(T::I32)), json!(1)), "expected a value of type List(I32), got 1");
        assert_eq!(err(T::List(Box::new(T::I32)), json!(["a"])), r#"expected a value of type I32, got "a""#);
        assert_eq!(err(T::Bytes, json!("x")), r#""x" is not base64 text"#);
        assert_eq!(err(T::Uuid, json!("u")), r#""u" is not a uuid"#);
        assert_eq!(err(T::Unit, json!("x")), "unsupported column type Unit");
    }

    #[test]
    fn integers_that_do_not_fit_are_refused() {
        let cases = [
            (T::I8, json!(128)),
            (T::I16, json!(-32769)),
            (T::I32, json!(4294967297i64)),
            (T::I32, json!("2147483648")),
            (T::I64, json!(u64::MAX)),
            (T::I64, json!(1e300)),
            (T::U8, json!(256)),
            (T::U16, json!(-1)),
            (T::U32, json!(4294967296i64)),
            (T::U64, json!(-1)),
        ];

        for (ty, json) in cases {
            let err = from_json(&ty, &json).unwrap_err();
            assert_eq!(err.message(), format!("expected a value of type {ty:?}, got {json}"));
        }

        assert_eq!(from_json(&T::U64, &json!(u64::MAX)).unwrap(), V::U64(u64::MAX));
        assert_eq!(from_json_as(&T::U64, K::Id, &json!("18446744073709551615")).unwrap(), V::U64(u64::MAX));
        let err = from_json_as(&T::I32, K::Id, &json!("4294967297")).unwrap_err();
        assert_eq!(err.message(), "`4294967297` is not a valid id");
    }

    #[test]
    fn from_json_owned_moves_and_checks_alike() {
        assert_eq!(from_json_owned(&T::String, json!("s")).unwrap(), V::from("s"));
        assert_eq!(from_json_owned(&T::Uuid, json!(null)).unwrap(), V::Null);

        assert_eq!(
            from_json_owned(&T::List(Box::new(T::String)), json!(["a", "b"])).unwrap(),
            V::List(vec!["a".into(), "b".into()])
        );

        assert_eq!(from_json_owned(&T::I64, json!(5)).unwrap(), V::I64(5));
        assert_eq!(from_json_owned(&T::String, json!(5)).unwrap(), V::from("5"));
        assert!(from_json_owned(&T::List(Box::new(T::I32)), json!([true])).is_err());
    }
}

// ---------------------------------------------------------------------------
// filters by name, and how they simplify

mod filters {
    use rumble_core::filter;
    use toasty_core::stmt::{Expr, Value as V};

    #[test]
    fn and_or_not_drop_what_decides_nothing() {
        let a = || Expr::is_null(V::from("a"));
        let b = || Expr::is_null(V::from("b"));
        assert_eq!(filter::and(vec![]), filter::always());
        assert_eq!(filter::and(vec![filter::always(), a()]), a());
        assert_eq!(filter::and(vec![a(), filter::never(), b()]), filter::never());
        assert_eq!(filter::and(vec![a(), b()]), Expr::and_from_vec(vec![a(), b()]));
        assert_eq!(filter::or(vec![]), filter::never());
        assert_eq!(filter::or(vec![filter::never(), a()]), a());
        assert_eq!(filter::or(vec![a(), filter::always()]), filter::always());
        assert_eq!(filter::or(vec![a(), b()]), Expr::or_from_vec(vec![a(), b()]));
        assert_eq!(filter::not(filter::always()), filter::never());
        assert_eq!(filter::not(filter::never()), filter::always());
        assert_eq!(filter::not(a()), Expr::not(a()));
        assert_eq!(filter::always(), Expr::Value(V::Bool(true)));
        assert_eq!(filter::never(), Expr::Value(V::Bool(false)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn paths_resolve_names_to_fields() {
    use rumble_core::filter::{self, Op};

    let b = blog_builder("paths").await;
    let meta = b.meta();
    let posts = b.model("posts").unwrap();
    let users = b.model("users").unwrap();
    let (_, target) = filter_path::resolve(meta, posts, &["title"]).unwrap();
    assert_eq!((target.model, target.column, target.many), (posts, Some(toasty_core::stmt::Type::String), false));

    let (_, target) = filter_path::resolve(meta, posts, &["author", "tags"]).unwrap();
    assert_eq!((target.model, target.many), (users, false));
    assert_eq!(target.column, Some(toasty_core::stmt::Type::List(Box::new(toasty_core::stmt::Type::String))));

    let (_, target) = filter_path::resolve(meta, users, &["posts"]).unwrap();
    assert_eq!((target.model, target.column, target.many), (posts, None, true));

    let err = |segments: &[&str]| filter_path::resolve(meta, posts, segments).unwrap_err().message().to_string();
    assert_eq!(err(&["title", "length"]), "`title` on `posts` is a column, it has no fields");
    assert_eq!(err(&["nope"]), "unknown field `nope` on `posts`");
    assert_eq!(err(&["author", "nope"]), "unknown field `nope` on `users`");
    assert_eq!(err(&[]), "empty path");

    // IN lists: empty ones decide alone
    let (title, _) = filter_path::resolve(meta, posts, &["title"]).unwrap();
    assert_eq!(filter::in_list(title.clone(), vec![]), filter::never());
    assert_eq!(filter::not_in_list(title.clone(), vec![]), filter::always());

    assert_eq!(
        filter::not_in_list(title.clone(), vec!["a".into()]),
        toasty_core::stmt::Expr::not(filter::in_list(title.clone(), vec!["a".into()]))
    );

    assert_eq!(
        filter::compare(title.clone(), Op::Ge, "a".into()),
        toasty_core::stmt::Expr::binary_op(
            title.clone().into_stmt(),
            toasty_core::stmt::BinaryOp::Ge,
            toasty_core::stmt::Value::from("a")
        )
    );
}

// ---------------------------------------------------------------------------
// host types and the built-in scalars

mod host_types {
    use std::sync::Arc;

    use rumble_core::types::{Codec, EnumType, InputType, ObjectType, ScalarType, TypedName, Types};
    use serde_json::{Value as Json, json};

    fn types() -> Types {
        let mut t = Types::default();
        let upper: Codec = Arc::new(|v: Json| match v {
            Json::String(s) => Ok(Json::String(s.to_uppercase())),
            other => Err(rumble_core::Error::new(format!("not text: {other}"))),
        });

        t.scalars.insert(
            "Code".into(),
            ScalarType {
                name: "Code".into(),
                parse: Some(upper.clone()),
                serialize: Some(upper),
                ..Default::default()
            },
        );

        t.scalars.insert("Plain".into(), ScalarType { name: "Plain".into(), ..Default::default() });

        t.inputs.insert(
            "Range".into(),
            InputType {
                name: "Range".into(),
                description: None,
                fields: vec![TypedName::new("from", "Code!"), TypedName::new("to", "[Code!]")],
                validate: Some(Arc::new(|v: Json| {
                    if v.get("from") == Some(&json!("ZZ")) {
                        Err(rumble_core::Error::new("from must not be ZZ"))
                    } else {
                        Ok(v)
                    }
                })),
            },
        );

        t.inputs.insert(
            "Loose".into(),
            InputType { name: "Loose".into(), description: None, fields: vec![], validate: None },
        );

        t.objects.insert(
            "Pair".into(),
            ObjectType { name: "Pair".into(), description: None, fields: vec![TypedName::new("a", "Int")] },
        );

        t.enums.insert(
            "Color".into(),
            EnumType { name: "Color".into(), description: None, values: vec!["RED".into(), "BLUE".into()] },
        );

        t
    }

    #[test]
    fn arguments_parse_through_scalars_and_inputs() {
        let t = types();
        assert_eq!(t.parse("Code!", json!("ab")).unwrap(), json!("AB"));
        assert_eq!(t.parse("Code", json!(null)).unwrap(), json!(null));
        assert_eq!(t.parse("Code", json!(1)).unwrap_err().message(), "not text: 1");
        assert_eq!(t.parse("Plain", json!({ "x": 1 })).unwrap(), json!({ "x": 1 }));
        assert_eq!(t.parse("Unknown", json!(3)).unwrap(), json!(3));
        assert_eq!(t.parse("[Code!]!", json!(["a", "b"])).unwrap(), json!(["A", "B"]));
        assert_eq!(t.parse(" [Code] ", json!("a")).unwrap(), json!(["A"]), "a single value is a list of one");

        assert_eq!(
            t.parse("Range!", json!({ "from": "x", "to": ["y"], "extra": "z" })).unwrap(),
            json!({ "from": "X", "to": ["Y"], "extra": "z" })
        );

        assert_eq!(t.parse("Range", json!({ "from": "zz" })).unwrap_err().message(), "from must not be ZZ");
        assert_eq!(t.parse("Range", json!("x")).unwrap_err().message(), "expected an object for `Range`");
        assert_eq!(t.parse("Range", json!({ "from": 1 })).unwrap_err().message(), "not text: 1");
        assert_eq!(t.parse("Loose", json!({ "k": 1 })).unwrap(), json!({ "k": 1 }));
        assert_eq!(t.parse("[Range]", json!([{ "to": "q" }])).unwrap(), json!([{ "to": ["Q"] }]));
    }

    #[test]
    fn results_serialize_through_scalars_and_enums() {
        let t = types();
        let value = |ty: &str, v: Json| t.output(ty, v).unwrap().map(|f| f.as_value().cloned());
        assert!(t.output("Code", json!(null)).unwrap().is_none());
        assert_eq!(value("Code!", json!("ab")), Some(Some(async_graphql::Value::from("AB"))));
        assert_eq!(value("Int", json!(3)), Some(Some(async_graphql::Value::from(3))));

        assert_eq!(
            value("Color", json!("RED")),
            Some(Some(async_graphql::Value::Enum(async_graphql::Name::new("RED"))))
        );

        assert_eq!(
            t.output("Color", json!("GREEN")).err().unwrap().message(),
            r#"`"GREEN"` is not a value of `Color`"#
        );

        assert_eq!(t.output("Color", json!(1)).err().unwrap().message(), "`1` is not a value of `Color`");
        assert_eq!(t.output("Code", json!(2)).err().unwrap().message(), "not text: 2");
        assert_eq!(t.output("[Int]", json!(1)).err().unwrap().message(), "expected a list for `[Int]`");

        let list = t.output("[Code]!", json!(["a", null])).unwrap().unwrap();
        let items = list.as_list().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].as_value(), Some(&async_graphql::Value::from("A")));
        assert_eq!(items[1].as_value(), Some(&async_graphql::Value::Null));

        let pair = t.output("Pair!", json!({ "a": 1 })).unwrap().unwrap();
        assert!(pair.as_value().is_none(), "objects resolve field by field");
    }
}

mod scalars {
    use rumble_core::scalars::*;
    use serde_json::json;

    #[test]
    fn emails() {
        assert_eq!(normalize_email_address(&json!("A.b+c@Sub.Example.ORG")).unwrap(), "a.b+c@sub.example.org");
        assert_eq!(normalize_email_address(&json!(5)).unwrap_err().message(), "Email address is not a string: 5");

        assert_eq!(
            normalize_email_address(&json!({ "a": 1 })).unwrap_err().message(),
            "Email address is not a string: [object Object]"
        );

        assert_eq!(
            normalize_email_address(&json!(["a", 1])).unwrap_err().message(),
            "Email address is not a string: a,1"
        );

        assert_eq!(normalize_email_address(&json!("no-at")).unwrap_err().message(), "Invalid email address: no-at");

        let long_label = format!("a@{}.de", "b".repeat(64));
        assert!(normalize_email_address(&json!(long_label)).is_err(), "labels have at most 63 characters");
        assert!(normalize_email_address(&json!(format!("a@{}.de", "b".repeat(63)))).is_ok());
        assert!(normalize_email_address(&json!("a@b-.de")).is_err());
    }

    #[test]
    fn phones() {
        assert_eq!(normalize_phone_number(&json!("+1 650-253-0000")).unwrap(), "+16502530000");

        assert_eq!(
            normalize_phone_number(&json!(null)).unwrap_err().message(),
            "Phone number value is not a string: null"
        );

        assert!(
            normalize_phone_number(&json!("+49 1")).unwrap_err().message().starts_with("Invalid phone number: +49 1.")
        );
    }

    #[test]
    fn person_names() {
        let n = |s: &str| normalize_person_name(&json!(s));
        assert_eq!(n("  Anne\u{2019}Marie   O\u{2010}Neil ").unwrap(), "Anne'Marie O-Neil");
        assert_eq!(n("Jean -  Luc").unwrap(), "Jean-Luc");
        assert_eq!(n("O''Brien").unwrap(), "O'Brien");
        assert_eq!(n("J. R. R. Tolkien").unwrap(), "J. R. R. Tolkien");
        assert_eq!(n("Zo\u{0065}\u{0308}").unwrap(), "Zo\u{00eb}", "NFC");
        assert_eq!(n("A\u{200B}da").unwrap(), "Ada", "invisible characters go");
        assert_eq!(n(" - ' ").unwrap_err().message(), "Name must not be empty.");
        assert_eq!(n(&"a".repeat(201)).unwrap_err().message(), "Name must not be longer than 200 characters.");
        assert!(n(&"a".repeat(200)).is_ok());
        assert!(n("R2D2").unwrap_err().message().starts_with("Invalid name: R2D2."));
        assert!(n("Ada..Lovelace").is_err());
        assert_eq!(normalize_person_name(&json!(1)).unwrap_err().message(), "Name value is not a string: 1");
    }

    #[test]
    fn addresses() {
        let p = |v: serde_json::Value| parse_address_input(&v).map_err(|e| e.message().to_string());
        let ok = p(json!({ "streetAddress": "Unter den Linden 1\n\n  Haus 2 ", "postalCode": " 10117 ", "locality": "Berlin", "countryCode": " de " })).unwrap();
        assert_eq!(
            serde_json::to_value(ok).unwrap(),
            json!({ "streetAddress": "Unter den Linden 1\nHaus 2", "locality": "Berlin", "region": null, "postalCode": "10117", "countryCode": "DE" })
        );

        assert_eq!(p(json!({ "streetAddress": "x" })).unwrap_err(), "countryCode: countryCode is required.");

        assert_eq!(
            p(json!({ "streetAddress": "x", "countryCode": "XX" })).unwrap_err(),
            "countryCode: Unknown country code: XX"
        );

        assert_eq!(
            p(json!({ "countryCode": "DE" })).unwrap_err(),
            "streetAddress: streetAddress is required for country DE. locality: locality is required for country DE. postalCode: postalCode is required for country DE."
        );

        let bad_zip =
            p(json!({ "streetAddress": "x", "locality": "y", "postalCode": "1234", "countryCode": "DE" })).unwrap_err();

        assert!(bad_zip.starts_with("postalCode: Invalid postal code for country DE. Example: "), "{bad_zip}");

        let bad_region =
            p(json!({ "streetAddress": "x", "locality": "y", "region": "Atlantis", "postalCode": "94043", "countryCode": "US" })).unwrap_err();

        assert_eq!(bad_region, "region: Invalid region for country US.");

        // a region by its name, and a postal code of another region
        let ok = p(json!({ "streetAddress": "x", "locality": "y", "region": "New York", "postalCode": "10001", "countryCode": "US" })).unwrap();
        assert_eq!(ok.region.as_deref(), Some("NY"));

        let wrong = p(json!({ "streetAddress": "x", "locality": "y", "region": "NY", "postalCode": "94043", "countryCode": "US" })).unwrap_err();
        assert!(wrong.starts_with("postalCode: Invalid postal code for region NY in country US."), "{wrong}");
        // countries without postal codes or regions; requirements rumble
        // does not model (NZ's dependent locality) are skipped
        assert!(p(json!({ "streetAddress": "x", "countryCode": "AG" })).is_ok());

        assert_eq!(
            p(json!({ "streetAddress": "x", "countryCode": "NZ" })).unwrap_err(),
            "locality: locality is required for country NZ. postalCode: postalCode is required for country NZ."
        );
    }
}

// ---------------------------------------------------------------------------
// list arguments from clients, read without GraphQL validation

/// `(name, value)` arguments from JSON.
fn args(json: Json) -> Vec<(async_graphql::Name, async_graphql::Value)> {
    json.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (async_graphql::Name::new(k), async_graphql::Value::from_json(v.clone()).unwrap()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn list_arguments_from_clients() {
    let r = blog("list_args", Mode::Planned).await;
    let posts = r.meta().by_name("posts").unwrap().id;
    let s = r.session(Arc::new(()));
    let find = |json: Json| {
        let s = s.clone();

        async move {
            let a = s.list_args(posts, &args(json), None).await?;
            let rows = s.find(posts, a, "read").await?;
            Ok::<Vec<String>, rumble_core::Error>(rows.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect())
        }
    };

    let ok = |res: Result<Vec<String>, rumble_core::Error>| res.unwrap();
    let err = |res: Result<Vec<String>, rumble_core::Error>| res.unwrap_err().message().to_string();
    // shorthands GraphQL validation would not let through, but hosts may send
    assert_eq!(ok(find(json!({ "where": { "title": "Bobs post" } })).await), ["p3"], "a bare value is eq");
    assert_eq!(ok(find(json!({ "where": { "id": { "in": "p2" } } })).await), ["p2"], "a single value is a list of one");
    assert_eq!(ok(find(json!({ "where": { "labels": { "in": [["tech"]] } } })).await), ["p2"]);

    assert_eq!(
        ok(find(json!({ "where": { "labels": { "in": ["tech"] } } })).await),
        ["p2"],
        "a single value of an array column is an array of one"
    );

    assert_eq!(ok(find(json!({ "where": { "views": { "OR": { "lt": 5 } } } })).await), ["p4"]);

    assert_eq!(
        ok(find(json!({ "where": { "AND": { "published": { "eq": false } } }, "orderBy": { "id": "desc" } })).await),
        ["p2"]
    );

    assert_eq!(
        ok(find(json!({ "where": null, "orderBy": { "rank": "asc", "id": null }, "offset": 3, "limit": null })).await),
        ["p4"],
        "null is as good as left out"
    );

    for (given, message) in [
        (json!({ "where": "text" }), r#"expected conditions on the fields of `posts`, got "text""#),
        (json!({ "orderBy": { "rank": "sideways" } }), r#"`rank` sorts `asc` or `desc`, not "sideways""#),
    ] {
        assert_eq!(err(find(given).await), message);
    }

    assert!(err(find(json!({ "limit": "x" })).await).contains("limit"));

    assert_eq!(
        err(find(json!({ "where": { "nope": { "eq": 1 } } })).await),
        "unknown field `nope` in the where argument of `posts`"
    );

    assert_eq!(err(find(json!({ "where": { "title": { "regex": "a" } } })).await), "unknown filter operator `regex`");
    assert_eq!(err(find(json!({ "where": { "title": { "like": 5 } } })).await), "expected a string pattern, got 5");

    assert_eq!(
        err(find(json!({ "where": { "views": { "gt": "many" } } })).await),
        r#"expected a value of type I64, got "many""#
    );

    assert_eq!(
        err(find(json!({ "where": { "author": { "nope": { "eq": 1 } } } })).await),
        "unknown field `nope` in the where argument of `users`"
    );

    assert_eq!(err(find(json!({ "orderBy": { "author": "asc" } })).await), "cannot order by `author`");
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_filters_see_only_what_the_caller_may_read() {
    use rumble_core::where_input::{Guard, models_used};
    use std::collections::HashMap;

    let b = blog_builder("guard").await;
    let open = blog_builder("guard_session").await.finish().unwrap();
    let meta = b.meta();
    let posts = b.model("posts").unwrap();
    let users = b.model("users").unwrap();
    let comments = b.model("comments").unwrap();
    let input = async_graphql::Value::from_json(json!({
        "OR": [{ "author": { "name": { "eq": "Ada" } } }],
        "NOT": { "comments": { "post": { "id": { "eq": "p1" } } } },
        "title": { "eq": "x" }
    }))
    .unwrap();

    let mut used = std::collections::HashSet::new();
    models_used(meta, posts, &input, &mut used);
    assert_eq!(used, [posts, users, comments].into_iter().collect());

    // nobody may read anything: every condition is false
    let nothing = Guard { abilities: HashMap::new(), hidden: HashMap::new() };
    assert_eq!(nothing.read_filter(posts), rumble_core::filter::never());
    assert_eq!(nothing.visible(posts, 0), rumble_core::filter::never());

    let title = async_graphql::Value::from_json(json!({ "title": { "eq": "x" } })).unwrap();
    let session = open.session(Arc::new(()));
    assert_eq!(session.client_filter(posts, &title, &nothing).await.unwrap(), rumble_core::filter::never());

    let all = Arc::new(rumble_core::abilities::Resolved::unrestricted());
    let everything =
        Guard { abilities: [(posts, all.clone()), (users, all)].into_iter().collect(), hidden: HashMap::new() };

    let expr = session.client_filter(posts, &title, &everything).await.unwrap();
    assert_eq!(
        expr,
        rumble_core::filter::compare(path(&b, "posts", &["title"]), rumble_core::filter::Op::Eq, "x".into())
    );
    assert!(everything.usable(posts, meta, 1, "filter").is_ok(), "nothing hidden");

    let hidden = Guard { abilities: HashMap::new(), hidden: [(posts, vec![1])].into_iter().collect() };
    assert_eq!(
        hidden.usable(posts, meta, 1, "sort").unwrap_err().message(),
        "cannot sort by `title` of `posts`: it is hidden from AI callers"
    );

    let blocked = rumble_core::abilities::Resolved::blocked();
    assert!(blocked.blocked && blocked.filter == rumble_core::filter::never() && blocked.limit == ListLimit::Default);
}

/// Rules exposing every column of p1 and p2 only, by their nullable owner: p4
/// has none, which makes most of them null there.
fn owner_rules(b: &Builder) -> Vec<toasty_core::stmt::Expr> {
    use rumble_core::filter;
    use toasty_core::stmt::{Expr, Value};

    let owner = || path(b, "posts", &["ownerId"]);

    vec![
        eq(b, "posts", &["ownerId"], "u1"),
        filter::in_list(owner(), vec!["u1".into(), "u9".into()]),
        filter::not(filter::compare(owner(), filter::Op::Ne, "u1".into())),
        filter::not(filter::or(vec![eq(b, "posts", &["ownerId"], "u2"), filter::is_null(owner())])),
        filter::or(vec![filter::like(owner(), "%1".into()), eq(b, "posts", &["ownerId"], "u9")]),
        filter::and(vec![filter::like(owner(), "u%".into()), filter::compare(owner(), filter::Op::Lt, "u2".into())]),
        // through the relation
        eq(b, "posts", &["author", "admin"], true),
        Expr::gt(Value::from("Adb"), path(b, "posts", &["author", "name"]).into_stmt()),
        filter::like(path(b, "posts", &["author", "name"]), "Ada%".into()),
    ]
}

async fn check_negated_filters(mode: Mode) {
    let rules = owner_rules(&blog_builder(&format!("negated_rules_{mode:?}").to_lowercase()).await).len();
    for i in 0..rules {
        let mut b = blog_builder(&format!("negated_{mode:?}_{i}").to_lowercase()).await;
        let mut rule = owner_rules(&b).remove(i);
        if mode == Mode::Fallback {
            rule = rumble_core::filter::and(vec![rule, rank_between(&b, "posts", 0, 100)]);
        }

        let rule_text = format!("{mode:?} {rule:?}");
        grant(&mut b, "posts", Grant { columns: columns(&["id", "title", "rank"]), ..Default::default() });
        grant(&mut b, "posts", Grant { filter: Some(rule), ..Default::default() });
        grant(&mut b, "users", Grant::default());

        let r = b.finish().unwrap();

        // p3 and p4 hide their rating (3 and 1), their body and their author:
        // no filter may tell what these are
        let cases: &[(&str, &[&str])] = &[
            ("{ NOT: { rating: { gt: 0.5 } } }", &["p3", "p4"]),
            ("{ NOT: { rating: { gt: 2 } } }", &["p3", "p4"]),
            ("{ NOT: { rating: { gt: 4 } } }", &["p3", "p4"]),
            ("{ NOT: { rating: { gt: 100 } } }", &["p1", "p3", "p4"]),
            ("{ NOT: { NOT: { rating: { gt: 0.5 } } } }", &["p1"]),
            ("{ NOT: { body: { isNull: true } } }", &["p1", "p3", "p4"]),
            ("{ NOT: { OR: [{ rating: { lt: 2 } }, { views: { gt: 1000 } }] } }", &["p1", "p3", "p4"]),
            (r#"{ NOT: { author: { name: { eq: "Ada" } } } }"#, &["p3", "p4"]),
            (r#"{ NOT: { author: { name: { eq: "Bob" } } } }"#, &["p1", "p2", "p3", "p4"]),
        ];

        for (filter, want) in cases {
            let query = format!("{{ posts(where: {filter}, orderBy: {{rank: asc}}) {{ id }} }}");
            assert_eq!(ids(&r, &query, "posts").await, *want, "{filter} under {rule_text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn negated_filters_do_not_tell_hidden_values_planned() {
    check_negated_filters(Mode::Planned).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn negated_filters_do_not_tell_hidden_values_level_by_level() {
    check_negated_filters(Mode::Fallback).await;
}

/// The columns a client asks to search are found by name, also after a relation.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_looks_at_the_columns_it_names() {
    let ddl = r#"
      create table authors (id text primary key);
      create table notes (id text primary key, body text not null, author_id text references authors(id));
      insert into notes values ('n1', 'first', null), ('n2', 'second', null);
    "#;

    let catalog = r#"{"models":[
     {"name":"authors","table":"authors","fields":[{"name":"id","type":"string","primaryKey":true}]},
     {"name":"notes","table":"notes","fields":[
       {"name":"id","type":"string","primaryKey":true},
       {"name":"author","belongsTo":{"target":"authors","key":["authorId"],"references":["id"]}},
       {"name":"body","type":"string"},
       {"name":"authorId","column":"author_id","type":"string","nullable":true}]}
    ]}"#;

    let mut b = builder("search_names", ddl, catalog).await;
    expose(&mut b, &[("authors", "Author"), ("notes", "Note")]);
    grant(&mut b, "notes", Grant::default());
    b.schema.objects[1].search = SearchColumns::Only(vec!["body".into()]);
    b.schema.search = Some(rumble_core::Search { threshold: Some(0.3) });

    let r = b.finish().unwrap();
    let enums = r.sdl().replace(['\n', '\t'], " ");
    assert!(enums.contains("enum NoteSearchFieldEnum {  body }"), "{enums}");

    let notes = r.meta().by_name("notes").unwrap().id;
    let s = r.session(Arc::new(()));
    let search = args(json!({ "search": { "term": "second", "fields": ["body"] } }));
    let rows = s.find(notes, s.list_args(notes, &search, None).await.unwrap(), "read").await.unwrap();
    assert_eq!(rows.iter().map(|r| &r["id"]).collect::<Vec<_>>(), ["n2"]);
}

/// Orders point at customers with a narrower integer than their key.
#[tokio::test(flavor = "multi_thread")]
async fn relations_join_integers_of_different_widths() {
    let ddl = r#"
      create table customers (id bigint primary key, name text not null);
      create table orders (id int primary key, customer_id int not null, note text not null);
      insert into customers values (1, 'Ada'), (2, 'Bob');
      insert into orders values (10, 1, 'first'), (11, 1, 'second'), (12, 2, 'third');
    "#;

    let catalog = r#"{"models":[
     {"name":"customers","table":"customers","fields":[
       {"name":"id","type":"i64","primaryKey":true},
       {"name":"name","type":"string"},
       {"name":"orders","hasMany":{"target":"orders","pair":"customer"}}]},
     {"name":"orders","table":"orders","fields":[
       {"name":"id","type":"i32","primaryKey":true},
       {"name":"customer","belongsTo":{"target":"customers","key":["customerId"],"references":["id"]}},
       {"name":"note","type":"string"},
       {"name":"customerId","column":"customer_id","type":"i32"}]}
    ]}"#;

    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = builder(&format!("widths_{mode:?}").to_lowercase(), ddl, catalog).await;
        expose(&mut b, &[("customers", "Customer"), ("orders", "Order")]);
        for model in ["customers", "orders"] {
            let every = toasty_core::stmt::Expr::between(
                path(&b, model, &[if model == "orders" { "note" } else { "name" }]).into_stmt(),
                toasty_core::stmt::Value::from("A"),
                toasty_core::stmt::Value::from("zzz"),
            );

            grant(&mut b, model, Grant { filter: (mode == Mode::Fallback).then_some(every), ..Default::default() });
        }

        let r = b.finish().unwrap();
        let data = run(&r, "{ customers(orderBy: {id: asc}) { name orders(orderBy: {id: asc}) { note } } }").await;
        assert_eq!(
            data["customers"],
            json!([
                { "name": "Ada", "orders": [{ "note": "first" }, { "note": "second" }] },
                { "name": "Bob", "orders": [{ "note": "third" }] },
            ]),
            "{mode:?}"
        );

        let data = run(&r, "{ orders(orderBy: {id: asc}) { customer { name } } }").await;
        assert_eq!(
            column(&data, "orders", "customer"),
            ["Ada", "Ada", "Bob"].map(|n| json!({ "name": n })),
            "{mode:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// catalogs

#[tokio::test(flavor = "multi_thread")]
async fn catalog_types_schemas_and_enums() {
    let ddl = r#"
      create schema shop;
      create type shop.level as enum ('low', 'high');
      create table shop.items (id int8 primary key, flags bool[] not null, shorts int2[] not null,
        longs int8[] not null, reals float4[] not null, doubles float8[] not null, level shop.level not null,
        levels shop.level[] not null, net cidr, parent_id int8 references shop.items(id));
      insert into shop.items values
        (1, '{t,f}', '{1}', '{9007199254740993}', '{0.5}', '{0.25}', 'high', '{low,high}', '10.0.0.0/8', null),
        (2, '{}', '{}', '{}', '{}', '{}', 'low', '{low}', '::1/128', 1);"#;

    let catalog = r#"{"models":[{"name":"items","table":"items","schema":"shop","fields":[
      {"name":"id","type":"i64","primaryKey":true},
      {"name":"flags","type":"bool[]"},
      {"name":"shorts","type":"i16[]"},
      {"name":"longs","type":"i64[]"},
      {"name":"reals","type":"f32[]"},
      {"name":"doubles","type":"f64[]"},
      {"name":"level","type":"shop.level","enum":{"name":"Level","values":["low","high"]}},
      {"name":"levels","type":"shop.level[]","enum":{"name":"Level","values":["low","high"]}},
      {"name":"net","type":"cidr","nullable":true},
      {"name":"parentId","column":"parent_id","type":"i64","nullable":true},
      {"name":"parent","belongsTo":{"target":"items","key":["parentId"],"references":["id"]}},
      {"name":"children","hasMany":{"target":"items","pair":"parent"}}
    ]}]}"#;

    let mut b = builder("catalog_types", ddl, catalog).await;
    let items = b.model("items").unwrap();
    let m = b.meta().model(items).clone();
    assert_eq!(
        b.meta().enums,
        [rumble_core::meta::EnumMeta {
            name: "Level".into(),
            values: vec!["low".into(), "high".into()],
            stored: vec![]
        }]
    );

    assert_eq!(m.column("level").unwrap().kind, m.column("levels").unwrap().kind, "one enum, registered once");
    assert_eq!(b.meta().type_name(m.column("level").unwrap().kind), "Level");
    assert_eq!(b.meta().type_name(m.column("parentId").unwrap().kind), "ID", "foreign keys are IDs");
    assert_eq!(b.meta().type_name(m.column("net").unwrap().kind), "String");
    assert_eq!(b.meta().type_name(m.column("longs").unwrap().kind), "BigInt");

    let rel = m.relation("parent").unwrap();
    assert!(!rel.many && rel.nullable && rel.source_fields == [9] && rel.target_fields == [0]);

    let rel = m.relation("children").unwrap();
    assert!(rel.many && !rel.nullable && rel.source_fields == [0] && rel.target_fields == [9]);
    expose(&mut b, &[("items", "Item")]);
    b.abilities.allow(items, vec!["read".into()]);

    let r = b.finish().unwrap();
    let (data, sql, _) = traced(
        &r,
        "CatalogTypes",
        "{ items(orderBy: {id: asc}) { id flags shorts longs reals doubles level levels net parent { id } children { id } } }",
    )
    .await;

    assert!(sql[0].contains(r#"FROM "shop"."items" r1"#), "{}", sql[0]);

    assert_eq!(
        data["items"],
        json!([
            { "id": "1", "flags": [true, false], "shorts": [1], "longs": ["9007199254740993"], "reals": [0.5],
              "doubles": [0.25], "level": "high", "levels": ["low", "high"], "net": "10.0.0.0/8", "parent": null,
              "children": [{ "id": "2" }] },
            { "id": "2", "flags": [], "shorts": [], "longs": [], "reals": [], "doubles": [], "level": "low",
              "levels": ["low"], "net": "::1/128", "parent": { "id": "1" }, "children": [] },
        ])
    );

    check_filters(
        &r,
        "items",
        &[
            ("{ flags: { arrayContains: [false] } }", &["1"]),
            ("{ longs: { eq: [9007199254740993] } }", &["1"]),
            ("{ doubles: { arrayOverlaps: [0.25, 3] } }", &["1"]),
            ("{ children: { id: { eq: 2 } } }", &["1"]),
            ("{ parent: { level: { isNotNull: true } } }", &["2"]),
        ],
    )
    .await;

    // up to ten relations in a row, however the conditions are nested
    let through = |relations: usize| {
        (0..relations).rev().fold("{ id: { eq: 2 } }".to_string(), |inner, step| {
            let name = if step % 2 == 0 { "parent" } else { "children" };
            format!("{{ AND: [{{ {name}: {inner} }}] }}")
        })
    };

    check_filters(&r, "items", &[(&through(10), &["2"])]).await;
    let query = format!("{{ items(where: {}) {{ id }} }}", through(11));
    let refused = r.execute(r.session(Arc::new(())), query.as_str()).await;
    assert_eq!(refused.errors[0].message, "a filter follows at most 10 relations in a row");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_null_text_typed_column_reads_as_null() {
    let ddl = "create table shapes (id int4 primary key, seg lseg); insert into shapes values (1, null);";
    let catalog = r#"{"models":[{"name":"shapes","table":"shapes","fields":[
      {"name":"id","type":"i32","primaryKey":true},{"name":"seg","type":"lseg","nullable":true}]}]}"#;

    let mut b = builder("null_lseg", ddl, catalog).await;
    expose(&mut b, &[("shapes", "Shape")]);
    b.abilities.allow(b.model("shapes").unwrap(), vec!["read".into()]);

    let r = b.finish().unwrap();
    assert_eq!(run(&r, r#"{ shape(id: "1") { seg } }"#).await["shape"]["seg"], json!(null), "a null lseg");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_has_many_must_pair_with_a_belongs_to() {
    let ddl = "create table a (id int4 primary key, other int4);";
    let catalog = r#"{"models":[{"name":"a","table":"a","fields":[
      {"name":"id","type":"i32","primaryKey":true},{"name":"other","type":"i32"},
      {"name":"many","hasMany":{"target":"a","pair":"other"}}]}]}"#;

    let url = database("bad_pair", ddl);
    let catalog = Catalog::from_json(catalog).unwrap();
    let res = catalog.connect(PostgreSQL::new(&url).unwrap(), common::runtime()).await;
    let message = res.err().expect("refused").message().to_string();
    assert!(message.contains("`A::other` is not a `BelongsTo` targeting `A`"), "{message}");
}

// ---------------------------------------------------------------------------
// fuzzy search

#[tokio::test(flavor = "multi_thread")]
async fn search_matches_similar_text_closest_first() {
    for mode in [Mode::Planned, Mode::Fallback] {
        let mut b = blog_builder(&format!("search_{mode:?}").to_lowercase()).await;
        b.schema.search = Some(rumble_core::Search { threshold: Some(0.2) });

        // emails show on Ada's row only: not searched, it would tell hidden values apart
        let users = b.model("users").unwrap();
        grant(&mut b, "users", Grant { columns: columns(&["id", "name", "rank", "admin"]), ..Default::default() });

        let admins = match mode {
            Mode::Planned => eq(&b, "users", &["admin"], true),
            Mode::Fallback => rank_between(&b, "users", 1, 1),
        };

        grant(&mut b, "users", Grant { filter: Some(admins), ..Default::default() });

        for model in ["posts", "comments", "profiles"] {
            let id = b.model(model).unwrap();
            let rule = b.abilities.allow(id, vec!["read".into()]);
            if mode == Mode::Fallback {
                let every = rank_between_any(&b, model);
                b.abilities.set(rule, Rule::Static(Grant { filter: every, ..Default::default() }));
            }
        }

        let (comments, posts) = (b.model("comments").unwrap(), b.model("posts").unwrap());
        b.schema.objects.iter_mut().find(|o| o.model == comments).unwrap().search = SearchColumns::Off;
        b.schema.objects.iter_mut().find(|o| o.model == posts).unwrap().search =
            SearchColumns::Only(vec!["title".into()]);

        let _ = users;
        let r = b.finish().unwrap();
        let sdl = r.sdl();
        let block =
            |name: &str| sdl.split(&format!("enum {name} ")).nth(1).map(|s| s.split('}').next().unwrap().to_string());

        assert_eq!(
            block("PostSearchFieldEnum").unwrap().split_whitespace().collect::<Vec<_>>(),
            ["{", "title"],
            "{mode:?}"
        );

        // every text column, keys included; arrays are not searched
        assert_eq!(
            block("UserSearchFieldEnum").unwrap().split_whitespace().collect::<Vec<_>>(),
            ["{", "id", "name", "email"],
            "{mode:?}"
        );

        assert!(!sdl.contains("CommentSearch"), "{mode:?}");

        let ids = |q: &'static str| {
            let r = &r;
            async move { ids(r, q, q.split(['(', ' ']).nth(1).unwrap()).await }
        };

        assert_eq!(ids(r#"{ posts(search: {term: "Bobs pots"}) { id } }"#).await, ["p3"], "{mode:?}");
        assert_eq!(ids(r#"{ posts(search: {term: "hello wrld"}) { id } }"#).await[0], "p1", "closest first, {mode:?}");

        assert_eq!(
            ids(r#"{ posts(search: {term: ""}, orderBy: {rank: asc}) { id } }"#).await,
            ["p1", "p2", "p3", "p4"],
            "{mode:?}"
        );

        assert_eq!(
            ids(r#"{ posts(search: {term: "hello"}, where: {published: {eq: false}}) { id } }"#).await,
            ["p2"],
            "with a filter, {mode:?}"
        );

        assert!(
            ids(r#"{ posts(search: {term: "first"}) { id } }"#).await.is_empty(),
            "the body is not searched, {mode:?}"
        );

        assert_eq!(ids(r#"{ users(search: {term: "Bob"}) { id } }"#).await, ["u2"], "{mode:?}");

        assert!(
            ids(r#"{ users(search: {term: "x"}) { id } }"#).await.is_empty(),
            "masked emails are not searched, {mode:?}"
        );

        assert!(
            ids(r#"{ users(search: {term: "ada@x", fields: [email]}) { id } }"#).await.is_empty(),
            "nothing searchable: no row, {mode:?}"
        );

        let data = run(&r, r#"{ user(id: "u1") { posts(search: {term: "again"}) { id } } }"#).await;
        assert_eq!(data["user"]["posts"], json!([{ "id": "p2" }]), "{mode:?}");
    }
}

/// A rule matching every row of `model` the planner can't write.
fn rank_between_any(b: &Builder, model: &str) -> Option<toasty_core::stmt::Expr> {
    let id = b.model(model).unwrap();
    let column = if b.meta().model(id).column("rank").is_some() { "rank" } else { "id" };
    let p = path(b, model, &[column]).into_stmt();

    Some(match column {
        "rank" => toasty_core::stmt::Expr::between(
            p,
            toasty_core::stmt::Value::I32(-1000),
            toasty_core::stmt::Value::I32(1000),
        ),
        _ => toasty_core::stmt::Expr::between(
            p,
            toasty_core::stmt::Value::from("a"),
            toasty_core::stmt::Value::from("zzz"),
        ),
    })
}

#[test]
fn a_grant_becomes_an_outcome() {
    use rumble_core::abilities::Outcome;

    assert!(
        matches!(Outcome::from(Grant { limit: ListLimit::Rows(1), ..Default::default() }), Outcome::Grant(g) if g.limit == ListLimit::Rows(1))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn abilities_resolve_once_per_request_until_refreshed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut b = blog_builder("refresh").await;
    let users = b.model("users").unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let rule = b.abilities.allow(users, vec!["read".into()]);
    // refine a registered rule in place
    let dynamic = Rule::Dynamic(Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(rumble_core::Outcome::Allow) })
    }));

    b.abilities.set(rule, dynamic);

    // two grants exposing the same columns share one mask group
    let posts = b.model("posts").unwrap();
    let published = eq(&b, "posts", &["published"], true);
    let mine = eq(&b, "posts", &["ownerId"], "u1");
    grant(&mut b, "posts", Grant { columns: columns(&["id"]), ..Default::default() });
    grant(&mut b, "posts", Grant { filter: Some(published), columns: columns(&["id", "title"]), ..Default::default() });
    grant(&mut b, "posts", Grant { filter: Some(mine), columns: columns(&["title", "id"]), ..Default::default() });
    // hidden from AI on top of a mask, and on a model nobody may read
    b.abilities.hide_from_ai(posts, columns(&["title"]));
    b.abilities.hide_from_ai(b.model("comments").unwrap(), columns(&["text"]));
    b.ai_detect = Some(Arc::new(|ctx: &rumble_core::Ctx| ctx.downcast_ref::<bool>().copied().unwrap_or(false)));

    let r = b.finish().unwrap();
    let s = r.session(Arc::new(false));
    s.ability(users, "read").await.unwrap();
    s.ability(users, "read").await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "resolved once");
    s.refresh_abilities();
    s.ability(users, "read").await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2, "again after a refresh");

    let posts_ability = s.ability(posts, "read").await.unwrap();
    let rumble_core::abilities::ColumnAccess::Masked(mask) = &posts_ability.columns else { panic!("masked") };
    assert_eq!(mask.groups.len(), 1, "{mask:?}");
    assert_eq!(mask.groups[0].columns, [1], "title, on published posts or u1's");

    let data = run(&r, "{ posts(orderBy: {rank: asc}) { title } }").await;
    assert_eq!(
        column(&data, "posts", "title"),
        [json!("Hello World"), json!("hello again"), json!("Bobs post"), json!("Orphan_100%")]
    );

    // the AI sees no title at all; titles are non-null, so that is an error
    let ai = r.session(Arc::new(true));
    let mask = match &ai.ability(posts, "read").await.unwrap().columns {
        rumble_core::abilities::ColumnAccess::Masked(m) => m.clone(),
        _ => panic!("masked"),
    };

    assert!(mask.groups.is_empty() && !mask.guaranteed[1] && mask.guaranteed[0], "{mask:?}");

    let comments = r.meta().by_name("comments").unwrap().id;
    assert!(ai.ability(comments, "read").await.unwrap().blocked, "still blocked");
}

// ------------------------------------------------------------- options

/// A table without rules looks empty: the developer hears why.
#[tokio::test(flavor = "multi_thread")]
async fn tables_nobody_may_read_give_a_warning() {
    let mut b = blog_builder("missing_rules").await;
    let heard: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let hear = heard.clone();
    b.warn = Arc::new(move |message| hear.lock().unwrap().push(message.into()));

    // allowed, but nobody reads by it
    let posts = b.model("posts").unwrap();
    b.abilities.allow(posts, vec!["update".into()]);
    // a rule that grants nothing is one
    let comments = b.model("comments").unwrap();
    let rule = b.abilities.allow(comments, vec!["read".into()]);
    b.abilities.set(rule, Rule::Static(Grant::filter(rumble_core::filter::never())));

    let profiles = b.model("profiles").unwrap();
    b.abilities.allow(profiles, vec!["read".into()]);

    b.finish().unwrap();
    let warning = |table: &str| {
        format!(
            "no ability allows \"read\" on `{table}`, so nobody gets any of its rows. \
             Allow it, or ignore this if you mean it."
        )
    };

    assert_eq!(*heard.lock().unwrap(), [warning("posts"), warning("users")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_builder_starts_with_the_defaults_for_production() {
    let mut b = blog_builder("options").await;
    assert_eq!(b.subscription_debounce, Some(std::time::Duration::from_millis(100)));
    assert!(b.multiplex_subscriptions && b.http.compression && !b.http.graphiql);
    assert!(b.schema.errors.mask, "production masks internal errors");
    assert_eq!(b.schema.limits.max_depth, Some(6));
    assert!(!b.schema.limits.introspection);
    assert!(b.change_feed.is_none() && b.http.rest.is_none() && b.http.mcp.is_none());
    assert!(b.schema.search.is_none(), "apps ask for search");
    assert_eq!(b.default_limit, Some(100));

    // lifts the document limits, not the request limits
    b.schema.limits.query_timeout = Some(std::time::Duration::from_secs(1));
    b.disclose_api();
    assert_eq!(b.schema.limits.max_depth, None);
    assert_eq!(b.schema.limits.query_timeout, Some(std::time::Duration::from_secs(1)));
    assert!(b.schema.limits.introspection && b.http.graphiql && !b.schema.errors.mask);
}

/// The whole response to `query`, errors included.
async fn response(r: &rumble_core::Engine, query: &str) -> Json {
    serde_json::to_value(r.execute(r.session(Arc::new(())), query).await).unwrap()
}

/// An engine over `notes` (arrays, an enum, a nullable text) from a catalog:
/// every note readable, its `secret` only on n2.
async fn notes_engine(name: &str, labels_of_n1: &str) -> rumble_core::Engine {
    let url = database(
        name,
        &format!(
            "create type mood as enum ('happy', 'sad');
             create table notes (id text primary key, tags text[] not null, labels text[], mood mood not null, secret text);
             insert into notes values ('n1', '{{a,b}}', {labels_of_n1}, 'happy', 's1'), ('n2', '{{b}}', '{{x}}', 'sad', 's2');"
        ),
    );

    let catalog = Catalog::from_json(
        r#"{"models":[{"name":"notes","table":"notes","fields":[
            {"name":"id","type":"string","primaryKey":true},
            {"name":"tags","type":"string[]"},
            {"name":"labels","type":"string[]","nullable":true},
            {"name":"mood","type":"mood","enum":{"name":"Mood","values":["happy","sad"]}},
            {"name":"secret","type":"string","nullable":true}]}]}"#,
    )
    .unwrap();

    let mut b = catalog.connect(PostgreSQL::new(&url).unwrap(), common::runtime()).await.unwrap();
    let notes = b.model("notes").unwrap();
    b.schema.objects.push(rumble_core::ObjectConfig::new(notes, "Note"));
    b.schema.queries.push(rumble_core::QueryConfig::new(notes));

    let r = b.abilities.allow(notes, vec!["read".into()]);
    b.abilities.set(r, rumble_core::Rule::Static(common::columns(Grant::all(), &["id", "tags", "labels", "mood"])));

    let r = b.abilities.allow(notes, vec!["read".into()]);
    let (id, _) = filter_path::resolve(b.meta(), notes, &["id"]).unwrap();
    let n2 =
        rumble_core::filter::compare(id, rumble_core::filter::Op::Eq, toasty_core::stmt::Value::String("n2".into()));
    b.abilities.set(r, rumble_core::Rule::Static(Grant::filter(n2)));
    b.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn catalog_arrays_enums_and_masked_nullable_columns() {
    let rumble = notes_engine("catalog", "'{}'").await;
    let sdl = rumble.sdl();
    for line in [
        "tags: [String!]!",
        "labels: [String!]\n",
        "mood: Mood!",
        "enum Mood {\n\thappy\n\tsad\n}",
        "input StringArrayWhereInputArgument {",
        "arrayContains: [String!]",
        "arrayContained: [String!]",
        "arrayOverlaps: [String!]",
        "in: [[String!]!]",
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }

    let res = response(&rumble, "{ notes(orderBy: {id: asc}) { id tags labels mood secret } }").await;
    assert!(res["errors"].is_null(), "a hidden nullable column is null, not an error: {res}");

    assert_eq!(
        res["data"]["notes"],
        json!([
            { "id": "n1", "tags": ["a", "b"], "labels": [], "mood": "happy", "secret": null },
            { "id": "n2", "tags": ["b"], "labels": ["x"], "mood": "sad", "secret": "s2" }
        ])
    );

    let res = response(
        &rumble,
        r#"{ a: notes(where: {tags: {arrayContains: ["a"]}}) { id } b: notes(where: {tags: {arrayOverlaps: ["b"]}}, orderBy: {id: asc}) { id } }"#,
    )
    .await;

    assert_eq!(res["data"], json!({ "a": [{ "id": "n1" }], "b": [{ "id": "n1" }, { "id": "n2" }] }), "{res}");
}

#[tokio::test(flavor = "multi_thread")]
async fn null_in_a_nullable_array_column_reads_as_null() {
    let rumble = notes_engine("null_array", "null").await;
    let res = response(&rumble, r#"{ notes(where: {id: {eq: "n1"}}) { id labels } }"#).await;
    assert!(res["errors"].is_null(), "a null array is null: {res}");
    assert_eq!(res["data"]["notes"], json!([{ "id": "n1", "labels": null }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_fields_returning_rows_take_lenient_shapes() {
    let mut b = blog_builder("lenient_rows").await;
    allow_all(&mut b, Mode::Planned);

    let posts = b.model("posts").unwrap();
    // null for a list, a single key where a list is expected
    for (name, value) in [("nullList", json!(null)), ("oneKey", json!("p1"))] {
        b.schema.query_fields.push(rumble_core::CustomField {
            name: name.into(),
            output: rumble_core::Output::Model { model: posts, list: true, nullable: false },
            args: vec![],
            description: None,
            resolve: Arc::new(move |_| {
                let value = value.clone();
                Box::pin(async move { Ok(value) })
            }),
            mcp: false,
        });
    }

    let r = b.finish().unwrap();
    assert_eq!(
        run(&r, "{ nullList { id } oneKey { id } }").await,
        json!({ "nullList": [], "oneKey": [{ "id": "p1" }] })
    );
}
