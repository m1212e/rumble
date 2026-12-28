//! Scalars that are the types of a model's fields, against Postgres:
//! DATABASE_URL or the local dev database.

use std::process::Command;
use std::sync::Arc;

use rumble::{EmailAddress, PhoneNumber, Rumble};
use serde_json::{Value as Json, json};
use toasty_driver_postgresql::PostgreSQL;

/// A lowercase name for URLs.
#[derive(Clone, Debug, PartialEq, toasty::Embed, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[serde(try_from = "String", into = "String")]
struct Slug(String);

impl TryFrom<String> for Slug {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let slug = text.trim().to_lowercase().replace(' ', "-");
        if slug.is_empty() { Err("a slug can't be empty") } else { Ok(Self(slug)) }
    }
}

impl From<Slug> for String {
    fn from(slug: Slug) -> Self {
        slug.0
    }
}

/// An amount in euros, kept as cents.
#[derive(Clone, Copy, Debug, PartialEq, toasty::Embed, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[rumble(name = "Euros")]
#[serde(from = "f64", into = "f64")]
struct Cents(i64);

impl From<f64> for Cents {
    fn from(euros: f64) -> Self {
        Self((euros * 100.0).round() as i64)
    }
}

impl From<Cents> for f64 {
    fn from(cents: Cents) -> Self {
        cents.0 as f64 / 100.0
    }
}

#[derive(Clone, Debug, PartialEq, toasty::Embed)]
struct Plan {
    slug: Slug,
    price: Cents,
}

/// A newtype that is no scalar itself.
#[derive(Clone, Debug, PartialEq, toasty::Embed)]
struct Login(EmailAddress);

#[derive(Debug, toasty::Model)]
#[table = "members"]
struct Member {
    #[key]
    id: Slug,
    email: EmailAddress,
    phone: Option<PhoneNumber>,
    login: Login,
    balance: Cents,
    plan: Plan,
}

fn database(name: &str) -> String {
    let admin = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());

    let db = format!("rumble_rs_test_scalars_{name}");
    let url = format!("{}/{db}", &admin[..admin.rfind('/').unwrap()]);
    let psql = |url: &str, sql: &str| {
        let out = Command::new("psql").args([url, "-v", "ON_ERROR_STOP=1", "-c", sql]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };

    psql(&admin, &format!("drop database if exists {db}"));
    psql(&admin, &format!("create database {db}"));
    psql(
        &url,
        "create table members (id text primary key, email text not null, phone text, login text not null,
            balance int8 not null, plan_slug text not null, plan_price int8 not null);
        insert into members values
            ('ada', 'ada@example.org', '+4915123456789', 'ada@login.org', 1250, 'pro', 999),
            ('old', 'NOT AN ADDRESS', null, 'old@login.org', 5, 'free', 0);",
    );

    url
}

async fn open(name: &str) -> Rumble {
    let r = rumble::rumble()
        .models(toasty::models!(Member))
        .driver(PostgreSQL::new(database(name)).unwrap())
        .api_docs(true)
        .rest(true)
        .connect()
        .await
        .unwrap();

    r.abilities::<Member>().allow(["read", "create", "update"]);
    r.implement_object::<Member>();
    r.implement_query::<Member>();
    r
}

async fn run(r: &Rumble, query: &str) -> Result<Json, String> {
    let res = r.execute(r.session(Arc::new(())), query).await;
    match res.errors.first() {
        Some(error) => Err(error.message.clone()),
        None => Ok(res.data.into_json().unwrap()),
    }
}

/// The ids of the members `filter` matches.
async fn ids(r: &Rumble, filter: &str) -> Result<Vec<String>, String> {
    let data = run(r, &format!("{{ members(where: {{ {filter} }}, orderBy: {{ id: asc }}) {{ id }} }}")).await?;
    Ok(data["members"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().into()).collect())
}

#[test]
fn checked_texts_are_normalized_once_and_read_as_text() {
    let email: EmailAddress = "Ada@Example.ORG".parse().unwrap();
    assert_eq!(email.as_str(), "ada@example.org");
    assert_eq!(email.to_string(), "ada@example.org");
    assert_eq!(serde_json::to_value(&email).unwrap(), json!("ada@example.org"));
    assert_eq!(serde_json::from_value::<EmailAddress>(json!("ADA@example.org")).unwrap(), email);
    assert_eq!(String::from(email), "ada@example.org");

    let refused = "no address".parse::<EmailAddress>().unwrap_err();
    assert_eq!(refused.message(), "Invalid email address: no address");
    let refused = serde_json::from_value::<EmailAddress>(json!("no address")).unwrap_err();
    assert_eq!(refused.to_string(), "Invalid email address: no address");
}

#[tokio::test(flavor = "multi_thread")]
async fn columns_are_the_scalars_of_their_fields() {
    let r = open("types").await;
    let sdl = r.sdl();

    for line in [
        // a key stays an `ID`
        "\tid: ID!",
        "\temail: EmailAddress!",
        "\tphone: PhoneNumber",
        "\tlogin: EmailAddress!",
        "\tbalance: Euros!",
        "\tslug: Slug!",
        "\tprice: Euros!",
        "\temail: EmailAddressWhereInputArgument",
        "\tgt: Euros",
        "\tilike: String",
        "\"\"\"\nAn amount in euros, kept as cents.\n\"\"\"\nscalar Euros",
    ] {
        assert!(sdl.contains(line), "missing `{line}` in\n{sdl}");
    }

    let member = "id email phone login balance plan { slug price }";
    assert_eq!(
        run(&r, &format!("{{ members(orderBy: {{ id: asc }}) {{ {member} }} }}")).await.unwrap()["members"],
        json!([
            {
                "id": "ada", "email": "ada@example.org", "phone": "+4915123456789", "login": "ada@login.org",
                "balance": 12.5, "plan": { "slug": "pro", "price": 9.99 },
            },
            // what the database holds is not checked
            {
                "id": "old", "email": "NOT AN ADDRESS", "phone": null, "login": "old@login.org",
                "balance": 0.05, "plan": { "slug": "free", "price": 0.0 },
            },
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn filters_check_and_convert() {
    let r = open("filters").await;

    for (filter, expected) in [
        (r#"email: { eq: "Ada@Example.org" }"#, &["ada"][..]),
        (r#"email: "Ada@Example.org""#, &["ada"]),
        (r#"email: { in: ["ADA@example.org", "eve@example.org"] }"#, &["ada"]),
        (r#"email: { ne: "ADA@example.org" }"#, &["old"]),
        // patterns are compared as they are
        (r#"email: { ilike: "%NOT AN%" }"#, &["old"]),
        (r#"phone: { eq: "+49 151 23456789" }"#, &["ada"]),
        ("phone: { isNull: true }", &["old"]),
        (r#"login: { eq: "ADA@login.org" }"#, &["ada"]),
        ("balance: { gte: 12.5 }", &["ada"]),
        ("balance: { lt: 12.5 }", &["old"]),
        (r#"plan: { slug: { eq: " Pro " }, price: { gt: 9.98 } }"#, &["ada"]),
    ] {
        assert_eq!(ids(&r, filter).await.unwrap(), expected, "{filter}");
    }

    for (filter, error) in [
        (r#"email: { eq: "ada" }"#, "Invalid email address: ada"),
        (r#"email: { in: ["a@b.c", "ada"] }"#, "Invalid email address: ada"),
        (r#"plan: { slug: { eq: " " } }"#, "a slug can't be empty"),
    ] {
        assert_eq!(ids(&r, filter).await.unwrap_err(), error, "{filter}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn arguments_and_fields_share_the_type() {
    #[derive(rumble::Args)]
    struct Join {
        email: EmailAddress,
        slug: Slug,
        balance: Cents,
    }

    let r = open("arguments").await;
    r.mutation_field("join").resolve(|r: rumble::Resolve<(), Join>| async move {
        let Join { email, slug, balance } = r.args;
        let plan = Plan { slug: slug.clone(), price: Cents(100) };

        r.guarded
            .insert(Member::create().id(slug).email(email.clone()).login(Login(email)).balance(balance).plan(plan))
            .await
    });

    r.query_field("mailOf").resolve(|r: rumble::Resolve<(), Join>| async move {
        let same = Member::filter(Member::fields().email().eq(r.args.email));
        Ok(r.guarded.find_first(same).await?.map(|member| member.email))
    });

    let args = r#"email: "Eve@Example.org", slug: "Eve", balance: 0.07"#;
    assert_eq!(
        run(&r, &format!("mutation {{ join({args}) {{ id email balance plan {{ slug price }} }} }}")).await.unwrap(),
        json!({ "join": {
            "id": "eve", "email": "eve@example.org", "balance": 0.07, "plan": { "slug": "eve", "price": 1.0 },
        } })
    );

    assert_eq!(run(&r, &format!("{{ mailOf({args}) }}")).await.unwrap(), json!({ "mailOf": "eve@example.org" }));

    let refused = run(&r, r#"{ mailOf(email: "eve", slug: "eve", balance: 1) }"#).await.unwrap_err();
    assert_eq!(refused, "Invalid email address: eve");
}

#[cfg(feature = "tower")]
#[tokio::test(flavor = "multi_thread")]
async fn rest_describes_what_serde_reads() {
    use http_body_util::{BodyExt, Full};
    use tower::ServiceExt;

    let service = rumble::tower::service(open("rest").await);
    let request = http::Request::get("/api/openapi.json").body(Full::new(bytes::Bytes::new())).unwrap();
    let body = service.oneshot(request).await.unwrap().into_body().collect().await.unwrap();
    let docs: Json = serde_json::from_slice(&body.to_bytes()).unwrap();
    let schemas = &docs["components"]["schemas"];
    assert_eq!(schemas["Slug"], json!({ "type": "string", "description": "A lowercase name for URLs." }));
    assert_eq!(schemas["Euros"], json!({ "type": "number", "description": "An amount in euros, kept as cents." }));
    assert_eq!(schemas["EmailAddress"]["type"], "string");
    assert_eq!(schemas["EurosWhereInputArgument"]["properties"]["eq"], json!({ "$ref": "#/components/schemas/Euros" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scalar_of_several_values_is_no_column() {
    #[derive(Clone, Debug, toasty::Embed, serde::Serialize, serde::Deserialize, rumble::Scalar)]
    struct Point {
        x: i64,
        y: i64,
    }

    #[derive(Debug, toasty::Model)]
    struct Place {
        #[key]
        id: String,
        at: Point,
    }

    let driver = PostgreSQL::new(database("several")).unwrap();
    let refused = rumble::rumble().models(toasty::models!(Place)).driver(driver).connect().await.err().unwrap();
    assert_eq!(
        refused.message(),
        "the scalar `Point` can't be a column: make it a struct around one plain value, like `struct Point(String)`"
    );
}
