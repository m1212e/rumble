//! Names in the schema and in SQL: plurals, type references, tables of a
//! Postgres schema, and what the search bridge makes of its markers.

use rumble_core::async_graphql;
use toasty_core::stmt::Value;
use toasty_driver_postgresql::PostgreSQL;

#[test]
fn names_and_type_references() {
    use async_graphql::dynamic::TypeRef;
    use rumble_core::graphql::{camel_case, plural, singular, type_ref, upper_first};

    assert_eq!(plural("post"), "posts");
    assert_eq!(singular("posts"), "post");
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
fn trigram_markers_and_table_names() {
    use rumble_core::sql_bridge::{rewrite, split_table_name, table_name, trigram_distance, trigram_match};
    use toasty_core::driver::operation::TypedValue;
    use toasty_core::schema::app::ModelId;
    use toasty_core::schema::db::Type;
    use toasty_core::stmt::{Expr, Path};

    let text = |s: &str| TypedValue { value: Value::String(s.into()), ty: Type::Text };
    let as_param = |e: Expr| match e {
        Expr::Value(value) => TypedValue { value, ty: Type::Text },
        other => panic!("{other:?} is no value"),
    };

    // twelve parameters: the marker in $1 must not take $12's place
    let mut params: Vec<TypedValue> = (0..12).map(|i| text(&format!("v{i}"))).collect();
    let Expr::Like(marker) = trigram_match(Path::field(ModelId(0), 0), "ada") else { panic!("not a LIKE") };
    params[0] = as_param(*marker.pattern);

    let sql = r#"SELECT 1 FROM t WHERE t."note" LIKE $12 AND t."name" LIKE $1"#;
    assert_eq!(rewrite(sql, &mut params), r#"SELECT 1 FROM t WHERE t."note" LIKE $12 AND t."name" % $1"#);
    assert!(matches!(&params[0].value, Value::String(s) if s == "ada"), "the plain term is bound");
    assert!(matches!(&params[11].value, Value::String(s) if s == "v11"), "other parameters stay");

    // a single distance marker is no sum
    let Some(Expr::StartsWith(marker)) = trigram_distance(vec![Path::field(ModelId(0), 0)], "ada") else {
        panic!("not a prefix")
    };

    let mut params = vec![as_param(*marker.prefix)];
    assert_eq!(
        rewrite(r#"ORDER BY (t."name" ^@ $1) ASC"#, &mut params),
        r#"ORDER BY (COALESCE(t."name"::text <-> $1, 1)) ASC"#
    );

    // nothing to rewrite, also when a client sends what looks like a marker
    for value in ["plain", "\u{1}trgm-match:ada", "\u{1}-match:ada"] {
        let mut params = vec![text(value)];
        assert_eq!(rewrite("t.a LIKE $1", &mut params), "t.a LIKE $1");
        assert!(matches!(&params[0].value, Value::String(s) if s == value), "{value:?} stays");
    }

    assert!(trigram_distance(vec![], "x").is_none(), "no columns, no distance");

    assert_eq!(table_name(Some("app"), "posts"), "app\".\"posts");
    assert_eq!(table_name(None, "posts"), "posts");
    assert_eq!(split_table_name(&table_name(Some("app"), "posts")), (Some("app"), "posts"));
    assert_eq!(split_table_name("posts"), (None, "posts"));
}

#[test]
fn the_bridge_passes_the_driver_through() {
    use toasty_core::driver::Driver;

    let url = "postgresql://postgres:postgres@localhost:5432/rumble_rs_test_api_bridge";
    let bridge = rumble_core::sql_bridge::Bridge(PostgreSQL::new(url).unwrap());
    let plain = PostgreSQL::new(url).unwrap();
    assert_eq!(bridge.url(), plain.url());
    assert_eq!(bridge.max_connections(), plain.max_connections());
    assert!(std::ptr::eq(bridge.capability(), plain.capability()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_connects_and_resets_through_the_driver() {
    use toasty_core::driver::{ConnectContext, Driver};

    let url = database();
    let bridge = rumble_core::sql_bridge::Bridge(PostgreSQL::new(&url).unwrap());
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
