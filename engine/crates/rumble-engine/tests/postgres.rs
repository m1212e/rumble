//! Runs against a local Postgres seeded with `spike/schema.sql`.
//! Set `DATABASE_URL` to enable, e.g. postgresql://postgres:postgres@localhost:5432/postgres

use rumble_engine::{Abilities, Catalog, Condition, Engine, FindMany, IncludeSpec, filter};
use toasty_core::stmt::Value;

async fn engine() -> Option<Engine> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let catalog = Catalog::from_json(include_str!("../../../spike/catalog.json")).unwrap();
    let driver = toasty_driver_postgresql::PostgreSQL::new(url).unwrap();
    Some(Engine::from_catalog(&catalog, driver).await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn ability_filtered_reads() {
    let Some(engine) = engine().await else {
        eprintln!("DATABASE_URL not set, skipping");
        return;
    };
    let post = engine.names().model("post").unwrap();

    // everyone reads published posts; the request's user also reads their own
    let mut abilities = Abilities::default();
    let (published, _) = engine.path("post", &["published"]).unwrap();
    abilities.allow(
        post,
        "read",
        Condition::When(filter::compare(
            published,
            filter::Op::Eq,
            Value::Bool(true),
        )),
    );
    let (author_id, _) = engine.path("post", &["authorId"]).unwrap();
    let own = Condition::When(filter::compare(author_id, filter::Op::Eq, Value::I64(1)));

    let visible = abilities.filter(post, "read", &[own]);
    let rows = engine
        .find_many(
            "post",
            FindMany {
                filter: Some(visible.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1334 + 6);

    // client filter on top, through the belongs-to path, with the author included
    let (author_name, _) = engine.path("post", &["author", "name"]).unwrap();
    let rows = engine
        .find_many(
            "post",
            FindMany {
                filter: Some(filter::and(vec![
                    visible,
                    filter::compare(author_name, filter::Op::Eq, Value::String("user 2".into())),
                ])),
                include: vec![IncludeSpec {
                    field: "author".into(),
                    filter: None,
                }],
                limit: Some(5),
            },
        )
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["author"]["name"], "user 2");
    assert_eq!(rows[0]["published"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn has_many_any_and_filtered_include() {
    let Some(engine) = engine().await else { return };
    let post = engine.names().model("post").unwrap();

    // users with at least one post titled "post 1999"
    let (posts, target) = engine.path("user", &["posts"]).unwrap();
    assert_eq!(target, post);
    let (title, _) = engine.path("post", &["title"]).unwrap();
    let any = filter::any(
        posts,
        post,
        filter::compare(title, filter::Op::Eq, Value::String("post 1999".into())),
    );
    let rows = engine
        .find_many(
            "user",
            FindMany {
                filter: Some(any),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], 100);

    // the included posts of user 1 only show what the ability allows
    let (published, _) = engine.path("post", &["published"]).unwrap();
    let (id, _) = engine.path("user", &["id"]).unwrap();
    let rows = engine
        .find_many(
            "user",
            FindMany {
                filter: Some(filter::compare(id, filter::Op::Eq, Value::I64(1))),
                include: vec![IncludeSpec {
                    field: "posts".into(),
                    filter: Some(filter::compare(
                        published,
                        filter::Op::Eq,
                        Value::Bool(true),
                    )),
                }],
                limit: None,
            },
        )
        .await
        .unwrap();
    let posts = rows[0]["posts"].as_array().unwrap();
    assert_eq!(posts.len(), 14);
    assert!(posts.iter().all(|p| p["published"] == true));
}
