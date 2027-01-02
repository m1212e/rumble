//! Data that the app describes and reads itself: types that are there when a request
//! names them, as its caller may see them, next to tables and the app's own models.

#[path = "support/runtime.rs"]
mod runtime;
mod support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use rumble::{Entity, EntityNames, EntityQuery, Error, Raw, Resolve, Rumble, RuntimeSchema, async_graphql};
use runtime::{LEAD, Me, SALES, SALES_REPORT, TABLES, call, error, me, permit, start_with};
use serde_json::{Value as Json, json};
use support::{Database, data};

/// A lead sees all of the flights and the aircraft, sales less of the flights.
async fn describe(me: Arc<Me>, _: EntityNames) -> Result<Vec<Entity>, Error> {
    let flight = Entity::new("Flight").description("A flight").field("number", "String!").field("departs", "DateTime");
    let flight = flight.field("stops", "[String!]").field("asked", "JSON").relation("aircraft", "Aircraft");
    let flight = if me.role == "lead" { flight.field("seats", "Int") } else { flight };
    let aircraft = Entity::new("Aircraft").field("maker", "String").relation("owner", "Airline");
    Ok(if me.role == "lead" { vec![flight, aircraft] } else { vec![flight] })
}

/// Two flights that tell what they were asked for.
async fn load(r: Resolve<Me, EntityQuery>) -> Result<Raw, Error> {
    let EntityQuery { entity, count, filter, order_by, limit, offset } = r.args;
    if count {
        return Ok(Raw(json!(if filter.is_null() { 2 } else { 1 })));
    }

    let order: Vec<_> = order_by.iter().map(|by| format!("{} {}", by.field, by.descending)).collect();
    let selected: Vec<_> = r.selection.names().collect();
    let asked = json!({
        "by": r.context.role, "entity": entity, "filter": filter, "order": order, "limit": limit, "offset": offset,
        "selected": selected,
    });
    let first =
        json!({ "number": "LH1", "seats": 180, "stops": ["FRA"], "aircraft": { "maker": "Airbus" }, "asked": asked });
    Ok(Raw(json!([first, { "number": "LH2", "maker": "Boeing" }])))
}

async fn start(name: &str) -> (Database, Rumble) {
    let database = Database::new(&format!("entities_{name}"), &format!("{TABLES}{SALES_REPORT}"));
    let r = start_with(&database, |schema| schema.entities(describe, load)).await;
    r.build().unwrap();
    (database, r)
}

#[tokio::test(flavor = "multi_thread")]
async fn is_queried_like_a_table() {
    let (database, r) = start("query").await;
    permit(&database, "sales_q1", "lead", None, None);
    let document = r#"query ($seats: Int = 100) {
        flight(
            where: { seats: { gt: $seats }, OR: [{ aircraft: { maker: { eq: "Airbus" } } }, { number: { like: "LH%" } }] }
            orderBy: { seats: desc, THEN: { number: asc } }, limit: 10, offset: 5
        ) { number asked plane: aircraft { maker } }
        flightCount
        some: flightCount(where: { number: { eq: "LH1" } })
        salesQ1Count
        users(limit: 1) { name }
    }"#;
    let found = data(&r, me(LEAD), document).await;
    let filter = json!({
        "seats": { "gt": 100 },
        "OR": [{ "aircraft": { "maker": { "eq": "Airbus" } } }, { "number": { "like": "LH%" } }],
    });
    let asked = json!({
        "by": "lead", "entity": "Flight", "filter": filter, "order": ["seats true", "number false"], "limit": 10,
        "offset": 5, "selected": ["aircraft", "asked", "number"],
    });
    let flights = json!([
        { "number": "LH1", "asked": asked, "plane": { "maker": "Airbus" } },
        { "number": "LH2", "asked": null, "plane": null },
    ]);
    let users = json!([{ "name": "Ada" }]);
    assert_eq!(found, json!({ "flight": flights, "flightCount": 2, "some": 1, "salesQ1Count": 3, "users": users }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_has_an_end() {
    let (_database, r) = start("limits").await;
    let asked = data(&r, me(LEAD), "{ flight { asked } big: flight(limit: 999999) { asked } }").await;
    let limits = ["flight", "big"].map(|field| asked[field][0]["asked"]["limit"].as_u64().unwrap());
    assert!(limits[0] == limits[1] && limits[0] < 999_999, "{limits:?}");

    let message = error(&r, me(LEAD), "{ flight(limit: -1) { number } }").await;
    assert!(message.contains("`limit` can't be negative"), "{message}");
}

/// What the caller may not see is answered like what nobody ever described.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_described_does_not_exist() {
    let (_database, r) = start("rights").await;
    assert_eq!(data(&r, me(SALES), "{ flight { number } }").await["flight"][0], json!({ "number": "LH1" }));
    for (hidden, unknown) in [
        ("{ aircraft { maker } }", "{ nothingx { maker } }"),
        ("{ aircraftCount }", "{ nothingxCount }"),
        ("{ flight { seats } }", "{ flight { nothingx } }"),
        ("{ flight { aircraft { maker } } }", "{ flight { nothingx { maker } } }"),
        ("{ flight(where: { seats: { gt: 1 } }) { number } }", "{ flight(where: { nothingx: { gt: 1 } }) { number } }"),
        (
            "{ flight(where: { aircraft: { maker: { eq: \"a\" } } }) { number } }",
            "{ flight(where: { nothingx: { maker: { eq: \"a\" } } }) { number } }",
        ),
        ("{ flight(orderBy: { seats: asc }) { number } }", "{ flight(orderBy: { nothingx: asc }) { number } }"),
    ] {
        data(&r, me(LEAD), hidden).await;
        let message = error(&r, me(SALES), hidden).await;
        let word = if hidden.contains("seats") { "seats" } else { "aircraft" };
        assert_eq!(message.replace(word, "nothingx"), error(&r, me(SALES), unknown).await, "{hidden}");
    }

    // nobody describes an airline, so the way to it is not there either
    let message = error(&r, me(LEAD), "{ aircraft { owner { name } } }").await;
    assert!(message.contains("owner") && !message.contains("Airline"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn over_http() {
    let (_database, r) = start("http").await;
    let app = rumble::axum::router(r.clone());
    let flights = call(&app, "POST", "/graphql", json!({ "query": "{ flight { number } }" })).await.1;
    assert_eq!(flights["data"]["flight"][1]["number"], "LH2");

    let (status, flights) = call(&app, "GET", "/api/flight?limit=3", Json::Null).await;
    assert_eq!(
        (status, &flights[0]["number"], &flights[0]["asked"]["limit"]),
        (200, &json!("LH1"), &json!(3)),
        "{flights}"
    );
    assert_eq!(flights[0]["aircraft"], json!({ "maker": "Airbus" }));

    let tool = json!({ "name": "flight", "arguments": { "where": { "number": { "eq": "LH1" } } } });
    let tool = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": tool });
    let answer = call(&app, "POST", "/mcp", tool).await.1.to_string();
    assert!(answer.contains("Airbus") && answer.contains("LH2"), "{answer}");

    let schema = json!({ "query": "{ __schema { types { name } } }" });
    let types = call(&app, "POST", "/graphql", schema.clone()).await.1.to_string();
    assert!(!types.contains("Flight") && !types.contains("Aircraft"), "{types}");
    let types = call(&app, "POST", "/graphql?tables=flight,aircraft", schema).await.1.to_string();
    assert!(types.contains("\"Flight\"") && types.contains("AircraftWhereInputArgument"), "{types}");

    let ty = json!({ "query": "{ __type(name: \"Flight\") { description fields { name } } }" });
    let ty = call(&app, "POST", "/graphql", ty).await.1;
    assert_eq!(ty["data"]["__type"]["description"], "A flight", "{ty}");
}

/// The app's fields and the tables that a caller may read come first.
#[tokio::test(flavor = "multi_thread")]
async fn takes_no_name_of_others() {
    async fn describe(_: Arc<Me>, _: EntityNames) -> Result<Vec<Entity>, Error> {
        let of = |name: &str| Entity::new(name).field("name", "String");
        Ok(vec![
            of("User"),
            of("Users"),
            of("SalesQ1"),
            of("Twice").field("name", "Int"),
            of("Wrong").field("id", "Integer"),
            of("Right").relation("sale", "SalesQ1"),
            of("HeadCount"),
            of("Crew"),
            of("CrewCount"),
            of("Sales"),
            of("Spaced").field("id", " Int ! "),
            of("Required").field("id", "Int!!"),
            of("Listed").field("ids", "[Int!]!"),
            Entity::new("Empty"),
        ])
    }

    let database = Database::new("entities_names", &format!("{TABLES}{SALES_REPORT}"));
    let r = start_with(&database, |schema| schema.entities(describe, load)).await;
    assert_eq!(data(&r, me(LEAD), "{ users(limit: 1) { name } right { name } }").await["users"][0]["name"], "Ada");
    for left_out in ["user", "twice", "wrong", "empty", "spaced", "required"] {
        error(&r, me(LEAD), &format!("{{ {left_out} {{ name }} }}")).await;
    }

    data(&r, me(LEAD), "{ salesQ1 { name } }").await;
    permit(&database, "sales_q1", "lead", None, None);
    assert_eq!(data(&r, me(LEAD), "{ salesQ1ByKey(id: 1) { title } }").await["salesQ1ByKey"]["title"], "first");
    error(&r, me(LEAD), "{ salesQ1 { name } }").await;
    error(&r, me(LEAD), "{ salesQ1ByKey(id: 1) { title } right { sale { name } } }").await;
    data(&r, me(LEAD), "{ salesQ1ByKey(id: 1) { title } right { name } headCount { name } headCountCount }").await;
    assert_eq!(data(&r, me(LEAD), "{ crewCount crew { name } listed { name } }").await["crewCount"], 2);
}

/// There are as many as the app has: only those that a request names cost anything, and
/// what the app says of them counts at the next one.
#[tokio::test(flavor = "multi_thread")]
async fn there_can_be_thousands() {
    static ASKED: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
    static VERSION: AtomicU32 = AtomicU32::new(1);

    async fn describe(_: Arc<Me>, asked: EntityNames) -> Result<Vec<Entity>, Error> {
        ASKED.lock().unwrap().push(asked.names().to_vec());
        let field = format!("field{}", VERSION.load(Ordering::SeqCst));
        let all = (0..30_000).map(|n| (n, format!("Kind{n}"))).filter(|(_, name)| asked.has(name));
        let all =
            all.map(|(n, name)| Entity::new(name).field(&field, "String").relation("next", format!("Kind{}", n + 1)));
        Ok(all.collect())
    }

    let database = Database::new("entities_many", TABLES);
    let r = start_with(&database, |schema| schema.keep(3).entities(describe, load)).await;
    data(&r, me(LEAD), "{ users { name } }").await;
    assert!(ASKED.lock().unwrap().is_empty(), "the app's own API needs none");

    data(&r, me(LEAD), "{ kind7 { field1 next { next { field1 } } } }").await;
    let asked: Vec<_> = ASKED.lock().unwrap().drain(..).collect();
    assert_eq!(
        asked,
        [["kind7", "Kind7"], ["kind8", "Kind8"], ["kind9", "Kind9"]].map(|names| names.map(String::from).to_vec())[..]
    );

    let document = r"query ($where: Kind7WhereInputArgument) { kind7(where: $where) { ...A } }
        fragment A on Kind7 { next { ...B } } fragment B on Kind8 { next { field1 } }";
    data(&r, me(LEAD), document).await;
    let variables = json!({ "where": { "next": { "next": { "next": { "field1": { "eq": "a" } } } } } });
    let request = async_graphql::Request::new(document).variables(async_graphql::Variables::from_json(variables));
    let response = r.execute(r.session(me(LEAD)), request).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);

    let deep =
        format!("{{ kind7(where: {}{}) {{ field1 }} }}", "{ next: ".repeat(40), "{}".to_owned() + &" }".repeat(40));
    ASKED.lock().unwrap().clear();
    let message = error(&r, me(LEAD), &deep).await;
    assert!(message.contains("10 relations in a row") && ASKED.lock().unwrap().len() == 11, "{message}");

    VERSION.store(2, Ordering::SeqCst);
    data(&r, me(LEAD), "{ kind7 { field2 } }").await;
    error(&r, me(LEAD), "{ kind7 { field1 } }").await;

    // the same few are kept, whatever was asked for
    for n in 0..20 {
        data(&r, me(LEAD), &format!("{{ kind{n} {{ field2 }} }}")).await;
    }
    assert!(r.runtime_tables().1 <= 3);

    let many: String = (0..60).map(|n| format!("kind{n} {{ field2 }} ")).collect();
    let message = error(&r, me(LEAD), &format!("{{ {many} }}")).await;
    assert!(message.contains("a request can use 50"), "{message}");
}

/// Mistakes of the app fail the request and tell its caller nothing of them.
#[tokio::test(flavor = "multi_thread")]
async fn mistakes_of_the_app() {
    async fn load(r: Resolve<Me, EntityQuery>) -> Result<Raw, Error> {
        if r.args.count { Ok(Raw(json!("two"))) } else { Err(Error::bad_request("the source is down")) }
    }

    let database = Database::new("entities_mistakes", TABLES);
    let r = start_with(&database, |schema| schema.entities(describe, load)).await;
    assert_eq!(error(&r, me(LEAD), "{ flight { number } }").await, "the source is down");
    assert!(error(&r, me(LEAD), "{ flightCount }").await.contains("the count of an entity is a number"));

    let schema = |schema: RuntimeSchema| {
        schema.entities(|_: Arc<Me>, _| async { Err(Error::bad_request("who are you?")) }, load)
    };
    let r = start_with(&database, schema).await;
    assert_eq!(error(&r, me(LEAD), "{ flight { number } }").await, "who are you?");
    data(&r, me(LEAD), "{ users { name } }").await;

    let mut events = r.execute_stream(r.session(me(LEAD)), "subscription { flight { number } }");
    assert!(!events.next().await.unwrap().errors.is_empty());
}
