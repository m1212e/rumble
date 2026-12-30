//! Names in the schema and in SQL: plurals, type references, tables of a
//! Postgres schema.

use rumble::engine::async_graphql;
use toasty_driver_postgresql::PostgreSQL;

#[test]
fn names_and_type_references() {
    use async_graphql::dynamic::TypeRef;
    use rumble::engine::graphql::{camel_case, plural, singular, type_ref, upper_first};

    assert_eq!(plural("post"), "posts");
    assert_eq!(singular("posts"), "post");
    assert_eq!(singular("conferenceSeries"), "conferenceSeries");
    assert_eq!(singular("conference_series"), "conference_series");
    assert_eq!(singular("ConferenceSeries"), "ConferenceSeries");
    assert_eq!(singular("blogPosts"), "blogPost");
    assert_eq!(singular("userURLs"), "userURL");
    assert_eq!(plural("teamPerson"), "teamPeople");
    assert_eq!(plural("userID"), "userIDs");
    assert_eq!(plural("userURL"), "userURLs");
    assert_eq!(camel_case("reading_list_id"), "readingListId");
    assert_eq!(camel_case("readingList"), "readingList");
    assert_eq!(camel_case("_id"), "id");
    assert_eq!(upper_first("post"), "Post");
    assert_eq!(upper_first("ärger"), "Ärger");
    assert_eq!(upper_first(""), "");
    assert_eq!(type_ref(" [String!]! ").to_string(), "[String!]!");
    assert_eq!(type_ref("[[Int]!]").to_string(), "[[Int]!]");
    assert!(matches!(type_ref("Post"), TypeRef::Named(n) if n == "Post"));
}

#[test]
fn table_names_hold_their_schema() {
    use rumble::engine::sql_bridge::{split_table_name, table_name};

    assert_eq!(table_name(Some("app"), "posts"), "app\".\"posts");
    assert_eq!(table_name(None, "posts"), "posts");
    assert_eq!(split_table_name(&table_name(Some("app"), "posts")), (Some("app"), "posts"));
    assert_eq!(split_table_name("posts"), (None, "posts"));
}

#[test]
fn the_bridge_passes_the_driver_through() {
    use toasty_core::driver::Driver;

    let url = "postgresql://postgres:postgres@localhost:5432/rumble_rs_test_api_bridge";
    let bridge = rumble::engine::sql_bridge::Bridge(PostgreSQL::new(url).unwrap());
    let plain = PostgreSQL::new(url).unwrap();
    assert_eq!(bridge.url(), plain.url());
    assert_eq!(bridge.max_connections(), plain.max_connections());
    assert!(std::ptr::eq(bridge.capability(), plain.capability()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_connects_and_resets_through_the_driver() {
    use toasty_core::driver::{ConnectContext, Driver};

    let url = database();
    let bridge = rumble::engine::sql_bridge::Bridge(PostgreSQL::new(&url).unwrap());
    let mut conn = bridge.connect(&ConnectContext::default()).await.unwrap();
    assert!(conn.is_valid());
    conn.ping().await.unwrap();
    drop(conn);

    let tables = || {
        let out = std::process::Command::new("psql")
            .arg(&url)
            .arg("-tAc")
            .arg("select count(*) from information_schema.tables where table_schema = 'public'")
            .output()
            .unwrap();

        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    assert_eq!(tables(), "2");
    bridge.reset_db().await.unwrap();
    assert_eq!(tables(), "0", "the driver's reset ran");
}

/// A fresh database with two tables; its URL.
fn database() -> String {
    let server = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into());
    let db = "rumble_rs_test_bridge_reset";
    let url = format!("{}/{db}", &server[..server.rfind('/').unwrap()]);

    for (url, sql) in [
        (&server, format!("drop database if exists {db} with (force)")),
        (&server, format!("create database {db}")),
        (&url, "create table users (id text); create table posts (id text)".to_string()),
    ] {
        let out = std::process::Command::new("psql").arg(url).arg("-c").arg(sql).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    url
}
