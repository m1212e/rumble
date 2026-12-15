//! Runs GraphQL against Postgres. Needs DATABASE_URL; skipped without it.

use std::sync::Arc;

use rumble::{filter, Builder, Catalog, Grant, ObjectConfig, QueryConfig, CountConfig, Rule};
use toasty_driver_postgresql::PostgreSQL;

const CATALOG: &str = r#"{"models":[
 {"name":"users","table":"users","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"firstName","column":"first_name","type":"string","nullable":true},
   {"name":"email","type":"string"},
   {"name":"posts","hasMany":{"target":"posts","pair":"author"}}]},
 {"name":"posts","table":"posts","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"title","type":"string","nullable":true},
   {"name":"published","type":"bool"},
   {"name":"ownerId","column":"owner_id","type":"string","nullable":true},
   {"name":"author","belongsTo":{"target":"users","key":"ownerId","references":"id"}}]}
]}"#;

async fn setup(name: &str) -> Option<rumble::Builder> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let admin = tokio_postgres_url(&url);
    let db = format!("rumble_rs_test_{name}");
    let _ = std::process::Command::new("psql").arg(&admin).arg("-c").arg(format!("drop database if exists {db}")).output();
    std::process::Command::new("psql").arg(&admin).arg("-c").arg(format!("create database {db}")).output().unwrap();
    let url = replace_db(&url, &db);
    let sql = "create table users (id text primary key, first_name text, email text not null);
        create table posts (id text primary key, title text, published bool not null, owner_id text references users(id));
        insert into users values ('u1','Ada','ada@x'),('u2','Bob','bob@x');
        insert into posts values ('p1','A1',true,'u1'),('p2','A2',false,'u1'),('p3','B1',true,'u2');";
    let out = std::process::Command::new("psql").arg(&url).arg("-c").arg(sql).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let driver = PostgreSQL::new(&url).unwrap();
    let catalog = Catalog::from_json(CATALOG).unwrap();
    Some(Builder::from_catalog(&catalog, driver).await.unwrap())
}

fn tokio_postgres_url(url: &str) -> String {
    url.to_string()
}

fn replace_db(url: &str, db: &str) -> String {
    let i = url.rfind('/').unwrap();
    format!("{}/{db}", &url[..i])
}

fn expose(b: &mut Builder) {
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.objects.push(ObjectConfig::new(posts, "Post"));
    b.schema.queries.push(QueryConfig::new(users));
    b.schema.queries.push(QueryConfig::new(posts));
    b.schema.counts.push(CountConfig { model: posts, name: None, is_allowed: None, list_action: None });
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_with_abilities() {
    let Some(mut b) = setup("reads").await else { return };
    expose(&mut b);
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    let r = b.abilities.allow(posts, vec!["read".into()]);
    let (p, _) = filter::path(b.meta(), posts, &["published"]).unwrap();
    b.abilities.set(r, Rule::Static(Grant { filter: Some(filter::compare(p, filter::Op::Eq, rumble::Value::Bool(true))), ..Default::default() }));
    let rumble = b.build().unwrap();
    let s = rumble.session(Arc::new(()));
    let res = rumble
        .execute(s, r#"{ users(orderBy: {id: asc}) { id firstName posts { id title } } postsCount post(id: "p3") { title author { email } } }"#)
        .await;
    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["postsCount"], 2);
    assert_eq!(json["data"]["users"][0]["posts"].as_array().unwrap().len(), 1);
    assert_eq!(json["data"]["post"]["author"]["email"], "bob@x");

    let s = rumble.session(Arc::new(()));
    let res = rumble
        .execute(s, r#"{ users(where: {posts: {title: {eq: "B1"}}}) { id } posts(where: {author: {firstName: {ilike: "ad%"}}}) { id } }"#)
        .await;
    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["users"][0]["id"], "u2");
    assert_eq!(json["data"]["posts"][0]["id"], "p1");
}

#[tokio::test(flavor = "multi_thread")]
async fn masks_columns_per_row() {
    let Some(mut b) = setup("masks").await else { return };
    expose(&mut b);
    let users = b.model("users").unwrap();
    // every user shows id and firstName; only u1 shows its email
    let r = b.abilities.allow(users, vec!["read".into()]);
    b.abilities.set(r, Rule::Static(Grant { columns: Some(vec!["id".into(), "firstName".into()]), ..Default::default() }));
    let r = b.abilities.allow(users, vec!["read".into()]);
    let (p, _) = filter::path(b.meta(), users, &["id"]).unwrap();
    b.abilities.set(r, Rule::Static(Grant { filter: Some(filter::compare(p, filter::Op::Eq, rumble::Value::String("u1".into()))), columns: None, limit: None }));
    let rumble = b.build().unwrap();
    let res = rumble
        .execute(rumble.session(Arc::new(())), r#"{ users(orderBy: {id: asc}) { id firstName email } }"#)
        .await;
    let json = serde_json::to_value(&res).unwrap();
    println!("{json}");
    assert_eq!(res.errors.len(), 1, "{:?}", res.errors);
    assert_eq!(serde_json::to_value(&res.errors[0].path).unwrap(), serde_json::json!(["users", 1, "email"]));
    // email is non-null, so the error nulls the row, the list and the data
    assert_eq!(json["data"], serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_with_trigrams() {
    let Some(mut b) = setup("search").await else { return };
    expose(&mut b);
    b.schema.search = Some(rumble::Search::default());
    let users = b.model("users").unwrap();
    let posts = b.model("posts").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.abilities.allow(posts, vec!["read".into()]);
    let rumble = b.build().unwrap();
    rumble.raw("create extension if not exists pg_trgm").await.unwrap();
    let res = rumble
        .execute(
            rumble.session(Arc::new(())),
            r#"{ users(search: {term: "Ada"}) { id posts(search: {term: "A2", fields: [title]}) { id } } }"#,
        )
        .await;
    let json = serde_json::to_value(&res).unwrap();
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(json["data"]["users"], serde_json::json!([{ "id": "u1", "posts": [{ "id": "p2" }] }]));
}
