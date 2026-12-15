//! Native latency of the spike queries (same as spike/bench.ts), through
//! Toasty's own tokio-postgres driver.
//! DATABASE_URL=... cargo run --release -p rumble-engine --example bench

use std::time::Instant;

use rumble_engine::{Abilities, Catalog, Condition, Engine, FindMany, IncludeSpec, filter};
use toasty_core::stmt::Value;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let catalog = Catalog::from_json(include_str!("../../../spike/catalog.json")).unwrap();
    let engine = Engine::from_catalog(
        &catalog,
        toasty_driver_postgresql::PostgreSQL::new(url).unwrap(),
    )
    .await
    .unwrap();
    let post = engine.names().model("post").unwrap();
    let p = |m: &str, s: &[&str]| engine.path(m, s).unwrap().0;
    let mut abilities = Abilities::default();
    abilities.allow(
        post,
        "read",
        Condition::When(filter::compare(
            p("post", &["published"]),
            filter::Op::Eq,
            Value::Bool(true),
        )),
    );
    let visible = || {
        let own = Condition::When(filter::compare(
            p("post", &["authorId"]),
            filter::Op::Eq,
            Value::I64(1),
        ));
        abilities.filter(post, "read", &[own])
    };

    let cases: Vec<(&str, &str, Box<dyn Fn() -> FindMany>)> = vec![
        (
            "one post by id",
            "post",
            Box::new(|| FindMany {
                filter: Some(filter::and(vec![
                    visible(),
                    filter::compare(p("post", &["id"]), filter::Op::Eq, Value::I64(7)),
                ])),
                ..Default::default()
            }),
        ),
        (
            "5 posts of a user, author included",
            "post",
            Box::new(|| FindMany {
                filter: Some(filter::and(vec![
                    visible(),
                    filter::compare(
                        p("post", &["author", "name"]),
                        filter::Op::Eq,
                        Value::String("user 2".into()),
                    ),
                ])),
                include: vec![IncludeSpec {
                    field: "author".into(),
                    filter: None,
                }],
                limit: Some(5),
            }),
        ),
        (
            "a user with readable posts included (20)",
            "user",
            Box::new(|| FindMany {
                filter: Some(filter::compare(
                    p("user", &["id"]),
                    filter::Op::Eq,
                    Value::I64(1),
                )),
                include: vec![IncludeSpec {
                    field: "posts".into(),
                    filter: Some(visible()),
                }],
                limit: None,
            }),
        ),
        (
            "all readable posts (1,340 rows)",
            "post",
            Box::new(|| FindMany {
                filter: Some(visible()),
                ..Default::default()
            }),
        ),
    ];

    let n: usize = std::env::var("N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    println!("| Query | native engine p50 (ms) |");
    println!("| --- | --- |");
    for (name, model, q) in &cases {
        for _ in 0..30 {
            engine.find_many(model, q()).await.unwrap();
        }
        let mut t = Vec::with_capacity(n);
        for _ in 0..n {
            let s = Instant::now();
            let rows = engine.find_many(model, q()).await.unwrap();
            // match the JS side, which receives a JSON string
            std::hint::black_box(rows.to_string());
            t.push(s.elapsed().as_secs_f64() * 1000.0);
        }
        t.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("| {name} | {:.2} |", t[n / 2]);
    }
}
