//! The column types behind Toasty's features (`jiff`, `rust_decimal`, `net`)
//! and uuids: written by the guarded API, then read, filtered, sorted and passed
//! as arguments. Bytes next to them must change nothing. Against Postgres:
//! DATABASE_URL or the local dev database.

mod support;

use std::sync::Arc;

use cidr::IpInet;
use jiff::civil::{Date, DateTime, Time};
use jiff::{Timestamp, ZonedDateTime};
use rumble::{Raw, Resolve, Rumble};
use rust_decimal::Decimal;
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_core::stmt::Uuid;
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "visits"]
struct Visit {
    #[key]
    id: Uuid,
    at: Timestamp,
    local: DateTime,
    zoned: ZonedDateTime,
    day: Date,
    time: Time,
    price: Decimal,
    address: IpInet,
    data: Vec<u8>,
    maybe_at: Option<Timestamp>,
    #[index]
    before_id: Option<Uuid>,
    #[belongs_to(key = before_id, references = id)]
    before: toasty::Deferred<Option<Visit>>,
}

const FIRST: Uuid = Uuid::from_u128(1);
const SECOND: Uuid = Uuid::from_u128(2);

fn parsed<T: std::str::FromStr<Err: std::fmt::Debug>>(text: &str) -> T {
    text.parse().unwrap()
}

async fn connect(name: &str) -> (Database, Rumble) {
    let database = Database::new(&format!("features_{name}"), "");
    let db = toasty::Db::builder()
        .models(toasty::models!(Visit))
        .build(PostgreSQL::new(&database.url).unwrap())
        .await
        .unwrap();

    db.push_schema().await.unwrap();

    let r = rumble::rumble()
        .models(toasty::models!(Visit))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .connect()
        .await
        .unwrap();

    r.abilities::<Visit>().allow(["read", "create"]);
    r.implement_object::<Visit>();
    r.implement_query::<Visit>();
    r.mutation_field("add").returns("JSON").resolve(|r: Resolve<(), Raw>| async move {
        let first = Visit::create()
            .id(FIRST)
            .at(parsed::<Timestamp>("2024-03-01T12:30:00.123456Z"))
            .local(parsed::<DateTime>("2024-03-01T12:30:00"))
            .zoned(parsed::<ZonedDateTime>("2024-03-01T12:30:00+00:00[UTC]"))
            .day(parsed::<Date>("2024-03-01"))
            .time(parsed::<Time>("12:30:00"))
            .price(parsed::<Decimal>("19.99"))
            .address(parsed::<IpInet>("10.0.0.1"))
            .data(vec![0u8, 255]);

        let second = Visit::create()
            .id(SECOND)
            .at(parsed::<Timestamp>("2025-03-01T12:30:00Z"))
            .local(parsed::<DateTime>("2025-03-01T12:30:00.5"))
            .zoned(parsed::<ZonedDateTime>("2025-03-01T12:30:00+00:00[UTC]"))
            .day(parsed::<Date>("2025-03-01"))
            .time(parsed::<Time>("13:30:00.25"))
            .price(parsed::<Decimal>("-0.5"))
            .address(parsed::<IpInet>("10.0.0.2/8"))
            .data(vec![1u8])
            .maybe_at(parsed::<Timestamp>("2025-03-01T12:30:00Z"))
            .before_id(FIRST);

        let added = r.guarded.insert_many([first, second]).await?;
        let read = r.guarded.find_many(Visit::all().order_by(Visit::fields().day().asc())).await?;
        Ok(Raw(json!([added, read].map(|visits| format!("{visits:?}")))))
    });

    let added = data(&r, Arc::new(()), "mutation { add }").await["add"].take();
    assert_eq!(added[0], added[1], "the insert answers with what a read gives");
    (database, r)
}

async fn ask(r: &Rumble, document: &str) -> Json {
    data(r, Arc::new(()), document).await
}

/// Unlike the digits of a second, the zeros of an address count.
#[tokio::test(flavor = "multi_thread")]
async fn an_address_keeps_its_zeros() {
    let (database, r) = connect("mapped").await;
    database.sql("update visits set address = '::ffff:192.100.20.30'");
    let found = ask(&r, "{ visits { address } }").await;
    assert_eq!(found["visits"][0]["address"], "::ffff:192.100.20.30");
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_served_as_clients_know_them() {
    let (_database, r) = connect("served").await;
    let columns = "id at local zoned day time price address maybeAt before { id day }";
    let first = json!({
        "id": FIRST.to_string(), "at": "2024-03-01T12:30:00.123Z", "local": "2024-03-01T12:30:00.000Z",
        "zoned": "2024-03-01T12:30:00.000Z", "day": "2024-03-01", "time": "12:30:00", "price": "19.99",
        "address": "10.0.0.1", "maybeAt": null, "before": null,
    });

    let second = json!({
        "id": SECOND.to_string(), "at": "2025-03-01T12:30:00.000Z", "local": "2025-03-01T12:30:00.500Z",
        "zoned": "2025-03-01T12:30:00.000Z", "day": "2025-03-01", "time": "13:30:00.25", "price": "-0.5",
        "address": "10.0.0.2/8", "maybeAt": "2025-03-01T12:30:00.000Z",
        "before": { "id": FIRST.to_string(), "day": "2024-03-01" },
    });

    let found = ask(&r, &format!("{{ visits(orderBy: {{ day: asc }}) {{ {columns} }} }}")).await;
    assert_eq!(found["visits"], json!([first, second]));

    let bytes = ask(&r, "{ visits(orderBy: { day: asc }) { data } }").await;
    assert_eq!(bytes["visits"], json!([{ "data": "AP8=" }, { "data": "AQ==" }]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_takes_what_the_api_shows() {
    let (_database, r) = connect("filters").await;
    let filters = [
        r#"id: { eq: "00000000-0000-0000-0000-000000000001" }"#,
        r#"id: { in: ["00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000009"] }"#,
        r#"at: { lt: "2024-06-01T00:00:00Z" }"#,
        r#"at: { lte: "2024-03-01T14:30:01+02:00" }"#,
        r#"at: { eq: "2024-03-01T12:30:00.123Z" }"#,
        r#"at: { in: ["2024-03-01T12:30:00.123Z"] }"#,
        r#"at: { eq: "2024-03-01T12:30:00.123456Z" }"#,
        r#"local: { eq: "2024-03-01T12:30:00.000Z" }"#,
        r#"local: { eq: "2024-03-01T14:30:00+02:00" }"#,
        r#"local: { in: ["2024-03-01T12:30:00Z", "2023-03-01T12:30:00Z"] }"#,
        r#"zoned: { eq: "2024-03-01T12:30:00Z" }"#,
        r#"day: { eq: "2024-03-01" }"#,
        r#"day: { in: ["2024-03-01", "2024-03-02"] }"#,
        r#"time: { lt: "13:00" }"#,
        "price: { eq: 19.99 }",
        "price: { in: [19.99, 1] }",
        "price: { gt: 1 }",
        r#"price: { eq: "19.990" }"#,
        r#"price: { in: ["1999e-2"] }"#,
        r#"address: { eq: "10.0.0.1" }"#,
        r#"data: { eq: "AP8=" }"#,
        r#"data: { in: ["AP8=", ""] }"#,
        "maybeAt: { isNull: true }",
        r#"beforeId: { isNull: true }"#,
    ];

    for filter in filters {
        for bytes in ["", "data"] {
            let found = ask(&r, &format!("{{ visits(where: {{ {filter} }}) {{ day {bytes} }} }}")).await;
            let days: Vec<_> = found["visits"].as_array().unwrap().iter().map(|visit| &visit["day"]).collect();
            assert_eq!(days, ["2024-03-01"], "{filter} with {bytes:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_no_value_of_a_column_is_refused() {
    let (_database, r) = connect("refused").await;
    let filters = [
        r#"id: { eq: "1" }"#,
        r#"at: { eq: "infinity" }"#,
        r#"time: { eq: "noon" }"#,
        "price: { eq: 1e40 }",
        r#"price: { eq: "a lot" }"#,
        r#"address: { eq: "here" }"#,
        r#"data: { eq: "%" }"#,
    ];

    for filter in filters {
        let answer =
            r.execute(r.session(Arc::new(())), &format!("{{ visits(where: {{ {filter} }}) {{ day }} }}")).await;
        assert_eq!(answer.errors.len(), 1, "{filter}");
        let message = &answer.errors[0].message;
        assert!(message.contains(" is not "), "{filter}: {message}");
    }
}
