//! The column types Toasty stores without its optional features: written by the
//! guarded API, read by GraphQL and by the guarded API, filtered and sorted.
//! Bytes can't be part of the one statement a query usually becomes, so
//! selecting them next to other fields reads level by level: the second way
//! every test here compares. Against Postgres: DATABASE_URL or the local dev
//! database.

mod support;

use std::sync::Arc;

use rumble::{Error, Raw, Resolve, Rumble};
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_core::stmt::Uuid;
use toasty_driver_postgresql::PostgreSQL;

#[derive(Clone, Debug, PartialEq, toasty::Embed)]
struct Code(String);

#[derive(Clone, Debug, PartialEq, toasty::Embed)]
enum Level {
    #[column(variant = "low")]
    Low,
    #[column(variant = "high")]
    High,
}

#[derive(Clone, Debug, PartialEq, toasty::Embed)]
struct Size {
    width: i32,
    unit: Option<String>,
}

#[derive(Debug, toasty::Model)]
#[table = "items"]
struct Item {
    #[key]
    id: i64,
    text: String,
    maybe_text: Option<String>,
    flag: bool,
    maybe_flag: Option<bool>,
    tiny: i8,
    small: i16,
    int: i32,
    big: i64,
    maybe_big: Option<i64>,
    unsigned_tiny: u8,
    unsigned_small: u16,
    unsigned_int: u32,
    unsigned_big: u64,
    single: f32,
    double: f64,
    maybe_double: Option<f64>,
    texts: Vec<String>,
    numbers: Vec<i64>,
    code: Code,
    maybe_code: Option<Code>,
    level: Level,
    maybe_level: Option<Level>,
    size: Size,
    data: Option<Vec<u8>>,
}

#[derive(Debug, toasty::Model)]
#[table = "things"]
struct Thing {
    #[key]
    id: Uuid,
    name: String,
}

#[derive(Debug, toasty::Model)]
#[table = "articles"]
struct Article {
    #[key]
    id: i64,
    // loaded on demand by Toasty's own queries
    summary: toasty::Deferred<Option<String>>,
    data: Option<Vec<u8>>,
}

/// The tables as Toasty makes them.
async fn connect(name: &str) -> (Database, Rumble) {
    let database = Database::new(&format!("columns_{name}"), "");
    let db = toasty::Db::builder()
        .models(toasty::models!(Item, Thing, Article))
        .build(PostgreSQL::new(&database.url).unwrap())
        .await
        .unwrap();

    db.push_schema().await.unwrap();

    let r = rumble::rumble()
        .models(toasty::models!(Item, Thing, Article))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .api_docs(true)
        .connect()
        .await
        .unwrap();

    r.abilities::<Item>().allow(["read", "create"]);
    r.abilities::<Thing>().allow(["read", "create"]);
    r.abilities::<Article>().allow("read");
    r.implement_object::<Item>();
    r.implement_object::<Thing>();
    r.implement_object::<Article>();
    r.implement_query::<Item>();
    r.implement_query::<Thing>();
    r.implement_query::<Article>();
    (database, r)
}

/// Two items with the smallest and the largest values, inserted by the guarded
/// API.
async fn with_items(name: &str) -> (Database, Rumble) {
    let (database, r) = connect(name).await;
    r.mutation_field("add").returns("JSON").resolve(|r: Resolve<(), Raw>| async move {
        let low = Item::create()
            .id(1)
            .text("")
            .flag(false)
            .tiny(i8::MIN)
            .small(i16::MIN)
            .int(i32::MIN)
            .big(i64::MIN)
            .unsigned_tiny(0)
            .unsigned_small(0)
            .unsigned_int(0)
            .unsigned_big(0)
            .single(-0.1)
            .double(-1.5e300)
            .texts(Vec::<String>::new())
            .numbers(Vec::<i64>::new())
            .code(Code("a".into()))
            .level(Level::Low)
            .size(Size { width: 1, unit: None });

        let high = Item::create()
            .id(2)
            .text("O'Neil \"q\" \\ \n {x} \u{1f600}")
            .maybe_text("null".to_string())
            .flag(true)
            .maybe_flag(true)
            .tiny(i8::MAX)
            .small(i16::MAX)
            .int(i32::MAX)
            .big(i64::MAX)
            .maybe_big(9_007_199_254_740_993)
            .unsigned_tiny(u8::MAX)
            .unsigned_small(u16::MAX)
            .unsigned_int(u32::MAX)
            .unsigned_big(i64::MAX as u64)
            .single(0.1)
            .double(0.1)
            .maybe_double(1e-300)
            .texts(["a,b", "{}", "\"", "NULL", ""].map(String::from).to_vec())
            .numbers(vec![3, i64::MAX, -1])
            .code(Code("b".into()))
            .maybe_code(Code("c d".into()))
            .level(Level::High)
            .maybe_level(Level::Low)
            .size(Size { width: 2, unit: Some("cm".into()) })
            .data(vec![0u8, 255]);

        let added = r.guarded.insert_many([low, high]).await?;
        let read = r.guarded.find_many(Item::all().order_by(Item::fields().id().asc())).await?;
        Ok(Raw(json!([added, read].map(|items| items.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>()))))
    });

    (database, r)
}

fn ctx() -> rumble::Ctx {
    Arc::new(())
}

/// The ids a list field answers with.
fn ids(rows: &Json) -> Vec<&str> {
    rows.as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn values_come_back_as_they_were_written() {
    let (database, r) = with_items("round_trip").await;
    let added = data(&r, ctx(), "mutation { add }").await["add"].take();
    assert_eq!(added[0], added[1], "the insert answers with what a read gives");

    let second = added[0][1].as_str().unwrap();
    for part in ["int: 2147483647, big: 9223372036854775807", "code: Code(\"b\")", "data: Some([0, 255])"] {
        assert!(second.contains(part), "{part}: {second}");
    }

    let expected = json!([
        {
            "id": "1", "text": "", "maybeText": null, "flag": false, "maybeFlag": null, "tiny": -128,
            "small": -32768, "int": -2147483648, "big": i64::MIN.to_string(), "maybeBig": null, "unsignedTiny": 0,
            "unsignedSmall": 0, "unsignedInt": 0, "unsignedBig": 0, "single": -0.1, "double": -1.5e300,
            "maybeDouble": null, "texts": [], "numbers": [], "code": "a", "maybeCode": null, "level": "LOW",
            "maybeLevel": null, "size": { "width": 1, "unit": null },
        },
        {
            "id": "2", "text": "O'Neil \"q\" \\ \n {x} \u{1f600}", "maybeText": "null", "flag": true,
            "maybeFlag": true, "tiny": 127, "small": 32767, "int": 2147483647, "big": i64::MAX.to_string(),
            "maybeBig": "9007199254740993", "unsignedTiny": 255, "unsignedSmall": 65535, "unsignedInt": 4294967295u32,
            "unsignedBig": i64::MAX.to_string(), "single": 0.1, "double": 0.1, "maybeDouble": 1e-300,
            "texts": ["a,b", "{}", "\"", "NULL", ""], "numbers": [3, i64::MAX.to_string(), -1], "code": "b", "maybeCode": "c d",
            "level": "HIGH", "maybeLevel": "LOW", "size": { "width": 2, "unit": "cm" },
        },
    ]);

    let columns = "id text maybeText flag maybeFlag tiny small int big maybeBig unsignedTiny unsignedSmall
        unsignedInt unsignedBig single double maybeDouble texts numbers code maybeCode level maybeLevel
        size { width unit }";

    for bytes in ["", "data"] {
        let document = format!("{{ items(orderBy: {{ id: asc }}) {{ {columns} {bytes} }} }}");
        let mut items = data(&r, ctx(), &document).await["items"].take();
        items.as_array_mut().unwrap().iter_mut().for_each(|item| drop(item.as_object_mut().unwrap().remove("data")));
        assert_eq!(items, expected, "with {bytes:?}");
    }

    let stored = database.sql("select texts, numbers, code, level, size_width, data from items where id = 2");
    assert_eq!(stored, r#"{"a,b","{}","\"","NULL",""}|{3,9223372036854775807,-1}|b|high|2|\x00ff"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_on_a_column_finds_the_value_it_shows() {
    let (_database, r) = with_items("filters").await;
    data(&r, ctx(), "mutation { add }").await;

    let filters: &[(&str, &[&str])] = &[
        (r#"text: { eq: "O'Neil \"q\" \\ \n {x} 😀" }"#, &["2"]),
        (r#"maybeText: { eq: "null" }"#, &["2"]),
        ("maybeText: { isNull: true }", &["1"]),
        ("maybeFlag: { eq: true }", &["2"]),
        ("tiny: { eq: 127 }", &["2"]),
        ("small: { eq: -32768 }", &["1"]),
        ("maybeBig: { eq: 9007199254740993 }", &["2"]),
        ("maybeBig: { eq: 9007199254740992 }", &[]),
        (r#"big: { eq: "9223372036854775807" }"#, &["2"]),
        ("unsignedInt: { eq: 4294967295 }", &["2"]),
        // a `real` holds 0.1 less exactly than a `double precision`
        ("single: { eq: 0.1 }", &["2"]),
        ("single: { in: [-0.1] }", &["1"]),
        ("single: { gt: 0.1 }", &[]),
        ("double: { eq: 0.1 }", &["2"]),
        ("maybeDouble: { eq: 1e-300 }", &["2"]),
        (r#"texts: { eq: ["a,b", "{}", "\"", "NULL", ""] }"#, &["2"]),
        ("texts: { eq: [] }", &["1"]),
        (r#"texts: { arrayContains: ["{}", "NULL"] }"#, &["2"]),
        ("numbers: { arrayContains: [9223372036854775807] }", &["2"]),
        (r#"code: { eq: "b" }"#, &["2"]),
        (r#"maybeCode: { like: "c%" }"#, &["2"]),
        ("maybeCode: { isNull: true }", &["1"]),
        ("level: { eq: HIGH }", &["2"]),
        ("maybeLevel: { in: [LOW, HIGH] }", &["2"]),
        (r#"size: { unit: { eq: "cm" } }"#, &["2"]),
        ("size: { unit: { isNull: true } }", &["1"]),
        (r#"id: { in: ["2", "3"] }"#, &["2"]),
    ];

    for (filter, expected) in filters {
        for bytes in ["", "data"] {
            let found = data(&r, ctx(), &format!("{{ items(where: {{ {filter} }}) {{ id {bytes} }} }}")).await;
            assert_eq!(ids(&found["items"]), *expected, "{filter} with {bytes:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_number_no_column_can_hold_is_a_bad_request() {
    let (_database, r) = with_items("too_large").await;
    for filter in ["tiny: { eq: 128 }", "unsignedSmall: { eq: -1 }", r#"unsignedBig: { eq: "9223372036854775808" }"#] {
        let answer = r.execute(r.session(ctx()), format!("{{ items(where: {{ {filter} }}) {{ id }} }}")).await;
        let answer = serde_json::to_value(&answer).unwrap();
        assert_eq!(answer["errors"][0]["extensions"]["code"], "BAD_REQUEST", "{filter}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_sorts_both_ways_with_missing_values_last_going_up() {
    let (_database, r) = with_items("sorts").await;
    data(&r, ctx(), "mutation { add }").await;

    // the second item has the larger value of each, or the only one
    let full = ["text", "flag", "tiny", "big", "unsignedInt", "unsignedBig", "single", "double", "texts", "code"];
    let missing = ["maybeText", "maybeFlag", "maybeBig", "maybeDouble", "maybeCode", "maybeLevel"];
    let cases = full.map(|column| (column, ["1", "2"])).into_iter().chain(missing.map(|column| (column, ["2", "1"])));

    for (column, up) in cases {
        for bytes in ["", "data"] {
            let list = |direction: &str| format!("items(orderBy: {{ {column}: {direction} }}) {{ id {bytes} }}");
            let found = data(&r, ctx(), &format!("{{ up: {} down: {} }}", list("asc"), list("desc"))).await;
            assert_eq!(ids(&found["up"]), up, "{column} going up with {bytes:?}");
            assert_eq!(ids(&found["down"]), [up[1], up[0]], "{column} going down with {bytes:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_are_served_in_a_form_a_client_can_read() {
    let (_database, r) = with_items("bytes").await;
    data(&r, ctx(), "mutation { add }").await;

    let found = data(&r, ctx(), r#"{ item(id: "2") { id data } }"#).await["item"].take();
    assert_eq!(found["id"], "2");
    assert!(!found["data"].to_string().contains("Bytes"), "the bytes are Rust debug text: {found}");
}

const ONE: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);

/// Inserts a thing by the guarded API, then runs `document`.
async fn with_thing(name: &str, document: &str) -> (Database, rumble::async_graphql::Response) {
    let (database, r) = connect(name).await;
    r.mutation_field("add").returns("JSON").resolve(|r: Resolve<(), Raw>| async move {
        let added = r.guarded.insert(Thing::create().id(ONE).name("one")).await?;
        let found = r.guarded.find_first_or_throw(Thing::filter_by_id(ONE)).await?;
        Ok::<_, Error>(Raw(json!([added.map(|t| t.name), found.name, found.id == ONE])))
    });

    let added = data(&r, ctx(), "mutation { add }").await;
    assert_eq!(added["add"], json!(["one", "one", true]), "the guarded API reads and writes uuids");
    let answer = r.execute(r.session(ctx()), document).await;
    (database, answer)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_uuid_key_is_served_as_its_text() {
    let (database, answer) = with_thing("uuid_text", "{ things { id name } }").await;
    let things = answer.data.into_json().unwrap()["things"].take();
    assert_eq!(things[0]["name"], "one", "{:?}", answer.errors);
    assert_eq!(things[0]["id"], database.sql("select id from things"), "the id is not the uuid");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_is_found_by_its_uuid() {
    let (_database, answer) = with_thing("uuid_key", &format!(r#"{{ thing(id: "{ONE}") {{ name }} }}"#)).await;
    let found = answer.data.into_json().unwrap();
    assert_eq!(found, json!({ "thing": { "name": "one" } }), "no thing by its uuid: {:?}", answer.errors);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_column_is_read_on_both_ways() {
    let (database, r) = connect("deferred").await;
    database.sql("insert into articles values (1, 'the summary', null)");

    let article = data(&r, ctx(), "{ articles { summary } }").await["articles"][0].take();
    assert_eq!(article["summary"], "the summary", "on its own");

    let article = data(&r, ctx(), "{ articles { summary data } }").await["articles"][0].take();
    assert_eq!(article["summary"], "the summary", "the deferred column is lost");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_with_a_deferred_column_reaches_resolvers() {
    let (database, r) = connect("deferred_guarded").await;
    database.sql("insert into articles values (1, 'the summary', null)");
    r.query_field("unloaded").returns("JSON").resolve(|r: Resolve<(), Raw>| async move {
        let articles = r.guarded.find_many(Article::all()).await?;
        Ok(Raw(json!(articles.iter().map(|article| article.summary.is_unloaded()).collect::<Vec<_>>())))
    });

    // as Toasty's own queries leave it
    assert_eq!(data(&r, ctx(), "{ unloaded }").await["unloaded"], json!([true]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsigned_column_has_a_type_that_holds_its_values() {
    let (_database, r) = connect("unsigned").await;
    let sdl = r.sdl();
    let ty = |column: &str| sdl.lines().find_map(|line| line.trim().strip_prefix(&format!("{column}: "))).unwrap();
    assert_eq!([ty("unsignedSmall"), ty("unsignedBig")], ["Int!", "BigInt!"]);
    assert_eq!(ty("unsignedInt"), "BigInt!", "an `Int` can't hold every `u32`");
}
