//! Where the time of a read goes (not a test: `cargo test --release --test perf -- --ignored --nocapture`).

#[path = "engine/mod.rs"]
mod common;

use rumble::engine::{ObjectConfig, QueryConfig};
use rumble_wasm::catalog::Catalog;
use std::sync::Arc;
use toasty_driver_postgresql::PostgreSQL;

const CATALOG: &str = r#"{"models":[
 {"name":"users","table":"users","fields":[
   {"name":"id","type":"string","primaryKey":true},
   {"name":"firstName","column":"first_name","type":"string","nullable":true},
   {"name":"lastName","column":"last_name","type":"string","nullable":true},
   {"name":"email","type":"string"}]}
]}"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let db = format!("{}/rumble_rs_perf", &url[..url.rfind('/').unwrap()]);
    let _ =
        std::process::Command::new("psql").arg(&url).arg("-c").arg("drop database if exists rumble_rs_perf").output();

    std::process::Command::new("psql").arg(&url).arg("-c").arg("create database rumble_rs_perf").output().unwrap();
    std::process::Command::new("psql").arg(&db).arg("-c").arg("create table users (id text primary key, first_name text, last_name text, email text not null); insert into users select 'user-'||i, 'F'||i, 'L'||i, 'e'||i from generate_series(0,499) i").output().unwrap();

    let mut b =
        Catalog::from_json(CATALOG).unwrap().connect(PostgreSQL::new(&db).unwrap(), common::runtime()).await.unwrap();

    let users = b.model("users").unwrap();
    b.abilities.allow(users, vec!["read".into()]);
    b.schema.objects.push(ObjectConfig::new(users, "User"));
    b.schema.queries.push(QueryConfig::new(users));

    let r = b.finish().unwrap();
    for n in [10, 100, 500] {
        let q = format!("{{ users(limit: {n}) {{ id firstName lastName email }} }}");
        for _ in 0..20 {
            r.execute(r.session(Arc::new(())), q.as_str()).await;
        }

        let t = std::time::Instant::now();
        for _ in 0..100 {
            let res = r.execute(r.session(Arc::new(())), q.as_str()).await;
            assert!(res.errors.is_empty(), "{:?}", res.errors);
        }

        let total = t.elapsed() / 100;
        let t = std::time::Instant::now();
        for _ in 0..100 {
            r.raw(&format!("select * from users limit {n}")).await.unwrap();
        }

        eprintln!("{n} rows: execute {:?}, a plain statement {:?}", total, t.elapsed() / 100);
    }
}

/// The floor: a bare async-graphql dynamic schema resolving the same shape from memory.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn dynamic_floor() {
    use async_graphql::Value;
    use async_graphql::dynamic::*;

    let mut user = Object::new("User");
    for f in ["id", "firstName", "lastName", "email"] {
        user = user.field(Field::new(f, TypeRef::named_nn(TypeRef::STRING), move |_| {
            FieldFuture::Value(Some(FieldValue::value(Value::String("abc".into()))))
        }));
    }

    let query = Object::new("Query").field(
        Field::new("users", TypeRef::named_nn_list_nn("User"), |ctx| {
            let n: usize = ctx.args.get("limit").unwrap().u64().unwrap() as usize;
            FieldFuture::Value(Some(FieldValue::list((0..n).map(|_| FieldValue::owned_any(())))))
        })
        .argument(InputValue::new("limit", TypeRef::named_nn(TypeRef::INT))),
    );

    let schema = Schema::build("Query", None, None).register(user).register(query).finish().unwrap();
    for n in [10, 100, 500] {
        let q = format!("{{ users(limit: {n}) {{ id firstName lastName email }} }}");
        for _ in 0..20 {
            schema.execute(q.as_str()).await;
        }

        let t = std::time::Instant::now();
        for _ in 0..100 {
            schema.execute(q.as_str()).await;
        }

        eprintln!("{n} rows: bare async-graphql {:?}", t.elapsed() / 100);
    }
}
