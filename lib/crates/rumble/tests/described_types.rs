//! Custom fields over types that no Rust type stands for, and what their resolvers
//! learn of the request. They read nothing, so the tests need no tables.

mod support;

use std::sync::{Arc, Mutex};

use rumble::types::{EnumType, InputType, ObjectType, TypedName};
use rumble::{Error, Raw, Resolve, Rumble, Selection};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

use support::{Database, data};

fn fields(fields: &[(&str, &str)]) -> Vec<TypedName> {
    fields.iter().map(|(name, ty)| TypedName::new(*name, *ty)).collect()
}

fn object(name: &str, of: &[(&str, &str)]) -> ObjectType {
    ObjectType { name: name.into(), description: None, fields: fields(of) }
}

async fn connect(name: &str) -> (Database, Rumble) {
    let database = Database::new(name, "select 1");
    let driver = PostgreSQL::new(&database.url).unwrap();
    let r = rumble::rumble().models(toasty::models!()).driver(driver).expose_errors(true).connect().await.unwrap();
    (database, r)
}

/// Flights with their aircraft, which answer with what was asked for.
async fn flights(name: &str) -> (Database, Rumble, Arc<Mutex<Vec<(Json, Selection)>>>) {
    let (database, r) = connect(name).await;
    r.enum_type(EnumType { name: "Class".into(), description: None, values: vec!["ECONOMY".into(), "FIRST".into()] });
    r.object_type(object("Flight", &[("number", "String!"), ("class", "Class"), ("aircraft", "Aircraft")]));
    r.object_type(object("Aircraft", &[("maker", "String"), ("seats", "Int"), ("flights", "[Flight!]!")]));
    r.input_type(InputType {
        name: "FlightFilter".into(),
        description: Some("Which flights.".into()),
        fields: fields(&[("class", "Class"), ("NOT", "FlightFilter")]),
        validate: None,
    });

    let asked = Arc::new(Mutex::new(vec![]));
    let heard = asked.clone();
    r.query_field("flights").arg("where", "FlightFilter").returns("[Flight!]!").resolve(move |r: Resolve<(), Raw>| {
        heard.lock().unwrap().push((r.args.0, r.selection));
        async {
            let aircraft = json!({ "maker": "Airbus", "seats": 180, "flights": [{ "number": "LH2" }] });
            Ok(Raw(json!([{ "number": "LH1", "class": "FIRST", "aircraft": aircraft }, { "number": "LH2" }])))
        }
    });

    (database, r, asked)
}

fn nobody() -> rumble::Ctx {
    Arc::new(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_use_described_types() {
    let (_database, r, asked) = flights("described").await;
    let found = data(
        &r,
        nobody(),
        "{ flights(where: { NOT: { class: FIRST } }) { number class aircraft { seats flights { number } } } }",
    )
    .await;
    assert_eq!(
        found["flights"],
        json!([
            { "number": "LH1", "class": "FIRST", "aircraft": { "seats": 180, "flights": [{ "number": "LH2" }] } },
            { "number": "LH2", "class": null, "aircraft": null },
        ])
    );
    assert_eq!(asked.lock().unwrap()[0].0, json!({ "where": { "NOT": { "class": "FIRST" } } }));

    let refused = r.execute(r.session(nobody()), "{ flights(where: { maker: 1 }) { number } }").await;
    assert!(refused.errors[0].message.contains("FlightFilter"), "{:?}", refused.errors);
}

#[tokio::test(flavor = "multi_thread")]
async fn resolvers_learn_what_is_selected() {
    let (_database, r, asked) = flights("selection").await;
    for document in [
        "{ flights { number aircraft { maker flights { class } } } }",
        // twice under other names, and in fragments
        "{ flights { a: aircraft { maker } ...More __typename } }
         fragment More on Flight { nr: number ... on Flight { b: aircraft { flights { class } } } }",
        "query ($no: Boolean = false) {
            flights { number class @include(if: $no) aircraft { seats @skip(if: true) maker flights { class } } } }",
        "query ($no: Boolean = false) { flights { ...Part } }
         fragment Part on Flight { number class @include(if: $no) aircraft { maker flights { class } } }",
    ] {
        data(&r, nobody(), document).await;
        let selection = asked.lock().unwrap().pop().unwrap().1;
        assert_eq!(selection.names().collect::<Vec<_>>(), ["aircraft", "number"], "{document}");
        assert_eq!(selection.of("aircraft").names().collect::<Vec<_>>(), ["flights", "maker"], "{document}");
        assert!(selection.of("aircraft").of("flights").has("class"), "{document}");
        assert!(!selection.has("class") && !selection.of("class").has("class"), "{document}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scalar_has_no_selection() {
    let (_database, r) = connect("selection_scalar").await;
    r.query_field("one").resolve(|r: Resolve<()>| async move { Ok::<_, Error>(r.selection.names().count() as i32) });
    assert_eq!(data(&r, nobody(), "{ one }").await["one"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn mistakes_show_when_the_schema_is_built() {
    let (_database, r) = connect("described_unknown").await;
    r.object_type(object("Flight", &[("aircraft", "Aircraft")]));
    r.query_field("flight").returns("Flight").resolve(|_: Resolve<()>| async { Ok(Raw(Json::Null)) });
    let problem = r.build().unwrap_err().message().to_owned();
    assert!(problem.contains("Aircraft"), "{problem}");
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "two types are called `Flight` in GraphQL")]
async fn two_described_types_need_names_of_their_own() {
    let (_database, r) = connect("described_twice").await;
    r.object_type(object("Flight", &[("number", "String")]));
    r.enum_type(EnumType { name: "Flight".into(), description: None, values: vec!["A".into()] });
}
