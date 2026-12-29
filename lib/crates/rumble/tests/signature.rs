//! Arguments and results of typed fields: their GraphQL types and how they
//! convert.

use rumble::{Args, Id, InputType, OutputType, Raw};
use serde_json::json;

#[test]
fn scalars_name_their_graphql_types_and_convert() {
    assert_eq!(<String as OutputType>::type_ref(), "String!");
    assert_eq!(<bool as InputType>::type_ref(), "Boolean!");
    assert_eq!(<i32 as OutputType>::type_ref(), "Int!");
    assert_eq!(<i64 as InputType>::type_ref(), "BigInt!");
    assert_eq!(<f64 as OutputType>::type_ref(), "Float!");
    assert_eq!(<Id as InputType>::type_ref(), "ID!");
    assert_eq!(<serde_json::Value as OutputType>::type_ref(), "JSON!");
    assert_eq!(<Option<i32> as OutputType>::type_ref(), "Int");
    assert_eq!(<Option<String> as InputType>::type_ref(), "String");
    assert_eq!(<Vec<Option<i32>> as OutputType>::type_ref(), "[Int]!");
    assert_eq!(<Option<Vec<Id>> as InputType>::type_ref(), "[ID!]");
    assert_eq!(<Raw as OutputType>::type_ref(), "JSON!");

    assert_eq!(OutputType::into_json(7i64).unwrap(), json!(7));
    assert_eq!(OutputType::into_json(Some(1.5f64)).unwrap(), json!(1.5));
    assert_eq!(OutputType::into_json(None::<bool>).unwrap(), json!(null));
    assert_eq!(OutputType::into_json(vec![Id::from("a"), Id::from("b".to_string())]).unwrap(), json!(["a", "b"]));
    assert_eq!(OutputType::into_json(Raw(json!({ "x": 1 }))).unwrap(), json!({ "x": 1 }));
    // NaN has no JSON number: serde writes null
    assert_eq!(OutputType::into_json(f64::NAN).unwrap(), json!(null));

    assert_eq!(<i32 as InputType>::from_json(json!(3)).unwrap(), 3);
    assert!(<i32 as InputType>::from_json(json!("3")).is_err());
    assert!(<i32 as InputType>::from_json(json!(1i64 << 40)).is_err(), "out of range");
    assert_eq!(<Option<String> as InputType>::from_json(json!(null)).unwrap(), None);
    assert_eq!(<Option<String> as InputType>::from_json(json!("s")).unwrap(), Some("s".into()));
    assert_eq!(<Vec<bool> as InputType>::from_json(json!([true, false])).unwrap(), [true, false]);

    assert_eq!(<Vec<bool> as InputType>::from_json(json!(true)).unwrap(), [true], "a single value is a list of one");

    assert_eq!(<Vec<bool> as InputType>::from_json(json!(null)).unwrap_err().message(), "expected a list");
    assert!(<Vec<bool> as InputType>::from_json(json!([1])).is_err());
    assert_eq!(<Id as InputType>::from_json(json!("x")).unwrap(), Id("x".into()));
    assert_eq!(Id::from("p1").to_string(), "p1");
}

#[test]
fn untyped_arguments_parse_later() {
    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct Greet {
        name: String,
        times: Option<i32>,
    }

    assert!(<Raw as Args>::args().is_empty() && <() as Args>::args().is_empty());

    let raw = <Raw as Args>::from_args(json!({ "name": "Ada" })).unwrap();
    assert_eq!(raw.clone().parse::<Greet>().unwrap(), Greet { name: "Ada".into(), times: None });

    let err = Raw(json!({ "times": 1 })).parse::<Greet>().unwrap_err();
    assert!(err.message().starts_with("invalid arguments: missing field `name`"), "{}", err.message());
    <() as Args>::from_args(json!({ "ignored": 1 })).unwrap();
    assert_eq!(Raw::default(), Raw(json!(null)));
}

/// Rust types whose GraphQL names meet.
mod same_name {
    #[derive(rumble::Enum)]
    #[allow(dead_code)]
    pub enum Status {
        Open,
        Closed,
    }

    pub mod other {
        #[derive(rumble::Output)]
        pub struct Status {
            pub code: i32,
        }

        #[derive(rumble::Enum)]
        #[rumble(name = "Status")]
        #[allow(dead_code)]
        pub enum OrderStatus {
            Paid,
        }
    }
}

#[test]
#[should_panic(expected = "two types are called `Status` in GraphQL")]
fn an_enum_and_an_object_need_names_of_their_own() {
    let mut types = rumble::types::Types::default();
    <same_name::Status as OutputType>::register(&mut types);
    <same_name::other::Status as OutputType>::register(&mut types);
}

#[test]
#[should_panic(expected = "two types are called `Status` in GraphQL")]
fn two_enums_need_names_of_their_own() {
    let mut types = rumble::types::Types::default();
    <same_name::Status as OutputType>::register(&mut types);
    <same_name::other::OrderStatus as OutputType>::register(&mut types);
}

#[test]
fn a_type_registers_once_even_when_it_holds_itself() {
    #[derive(rumble::Output)]
    struct Folder {
        name: String,
        folders: Vec<Folder>,
    }

    let mut types = rumble::types::Types::default();
    <Folder as OutputType>::register(&mut types);
    <Folder as OutputType>::register(&mut types);
    let fields = &types.objects["Folder"].fields;
    assert_eq!(
        *fields,
        [("name", "String!"), ("folders", "[Folder!]!")].map(|(n, t)| rumble::types::TypedName::new(n, t))
    );
    let folder = Folder { name: "a".into(), folders: vec![] };
    assert_eq!(folder.into_json().unwrap(), json!({ "name": "a", "folders": [] }));
}

/// An amount in cents, which clients read and write as euros.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[serde(try_from = "f64", into = "f64")]
#[rumble(name = "Euros")]
struct Cents(i64);

impl TryFrom<f64> for Cents {
    type Error = &'static str;

    fn try_from(euros: f64) -> Result<Self, Self::Error> {
        if euros < 0.0 { Err("a price can't be negative") } else { Ok(Self((euros * 100.0).round() as i64)) }
    }
}

impl From<Cents> for f64 {
    fn from(cents: Cents) -> Self {
        cents.0 as f64 / 100.0
    }
}

#[test]
fn own_scalars_convert_with_serde() {
    assert_eq!(<Cents as InputType>::type_ref(), "Euros!");
    assert_eq!(<Option<Vec<Cents>> as OutputType>::type_ref(), "[Euros!]");

    assert_eq!(<Cents as InputType>::from_json(json!(12.5)).unwrap(), Cents(1250));
    assert_eq!(Cents(1250).into_json().unwrap(), json!(12.5));

    let refused = |value| <Cents as InputType>::from_json(value).unwrap_err().message().to_owned();
    assert_eq!(refused(json!(-1)), "a price can't be negative");
    assert_eq!(refused(json!("x")), "invalid type: string \"x\", expected f64");

    let mut types = rumble::types::Types::default();
    <Cents as InputType>::register(&mut types);
    <Cents as OutputType>::register(&mut types);
    let description = types.scalars["Euros"].description.as_deref();
    assert_eq!(description, Some("An amount in cents, which clients read and write as euros."));
}

#[test]
#[should_panic(expected = "two types are called `EmailAddress` in GraphQL")]
fn an_own_scalar_leaves_the_built_in_ones_alone() {
    #[derive(serde::Serialize, serde::Deserialize, rumble::Scalar)]
    struct EmailAddress(String);

    let mut types = rumble::types::Types::default();
    let built_in = rumble::types::ScalarType {
        name: "EmailAddress".into(),
        parse: Some(std::sync::Arc::new(Ok)),
        ..Default::default()
    };

    types.scalars.insert("EmailAddress".into(), built_in);
    <EmailAddress as InputType>::register(&mut types);
}

/// A crate that passes rumble on.
mod api {
    pub use rumble as graph;
}

#[test]
fn the_derives_find_rumble_where_they_are_told() {
    #[derive(rumble::Enum, Debug, PartialEq)]
    #[rumble(crate = "api::graph")]
    enum Problem {
        HTTPError,
        #[rumble(name = "NONE")]
        Nothing,
    }

    #[derive(rumble::Input)]
    #[rumble(crate = "api::graph", name = "ProblemInput")]
    struct Report {
        problem: Problem,
    }

    assert_eq!(<Report as InputType>::type_ref(), "ProblemInput!");
    let report = <Report as InputType>::from_json(json!({ "problem": "HTTP_ERROR" })).unwrap();
    assert_eq!(report.problem, Problem::HTTPError);
    assert_eq!(Problem::Nothing.into_json().unwrap(), "NONE");
}
