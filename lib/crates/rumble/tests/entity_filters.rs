//! Filters in the host's own code (`filter(..).keep`, `by` and `prefetch`):
//! rows that several parents share, keys of every shape, order, and filters
//! that keep nothing or fail. A `should_panic` marks a known bug; take it away
//! with the bug. Against Postgres: DATABASE_URL or the local dev database.

mod support;

use std::sync::Arc;

use rumble::{Error, FilterArgs, Rumble};
use serde_json::{Value as Json, json};
use support::{Database, data};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug, toasty::Model)]
#[table = "users"]
struct User {
    #[key]
    id: i64,
    name: String,
    #[has_many(pair = owner)]
    posts: toasty::Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "posts"]
struct Post {
    #[key]
    id: i64,
    title: String,
    #[index]
    owner_id: i64,
    #[belongs_to(key = owner_id, references = id)]
    owner: toasty::Deferred<User>,
}

#[derive(Clone, Debug, PartialEq, toasty::Embed)]
struct Sku(String);

#[derive(Debug, toasty::Model)]
#[table = "parts"]
struct Part {
    #[key]
    sku: Sku,
    name: String,
}

#[derive(Debug, toasty::Model)]
#[table = "shelves"]
#[key(row, slot)]
struct Shelf {
    row: String,
    slot: i64,
    label: String,
}

async fn connect(name: &str) -> (Database, Rumble) {
    let database = Database::new(
        &format!("filters_{name}"),
        "create table users (id bigint primary key, name text not null);
         create table posts (id bigint primary key, title text not null, owner_id bigint not null references users);
         insert into users values (1, 'Ada'), (2, 'Bob');
         insert into posts values (1, 'a', 1), (2, 'b', 1), (3, 'c', 1), (4, 'd', 2), (5, 'e', 2);
         create table parts (sku text primary key, name text not null);
         insert into parts values ('n-1', 'nut'), ('b-1', 'bolt'), ('b-2', 'long bolt');
         create table shelves (row text, slot bigint, label text not null, primary key (row, slot));
         insert into shelves values ('a', 1, 'one'), ('a', 2, 'two'), ('b', 1, 'three'), ('b', 2, 'four');",
    );

    let r = rumble::rumble()
        .models(toasty::models!(User, Post, Part, Shelf))
        .driver(PostgreSQL::new(&database.url).unwrap())
        .connect()
        .await
        .unwrap();

    r.abilities::<User>().allow("read");
    r.abilities::<Post>().allow("read");
    r.abilities::<Part>().allow("read");
    r.abilities::<Shelf>().allow("read");
    r.implement_object::<User>();
    r.implement_object::<Post>();
    r.implement_object::<Part>();
    r.implement_object::<Shelf>();
    r.implement_query::<User>();
    r.implement_query::<Post>();
    r.implement_query::<Part>();
    r.implement_query::<Shelf>();
    r.implement_count::<Post>();
    (database, r)
}

async fn ask(r: &Rumble, document: &str) -> Json {
    data(r, Arc::new(()), document).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_row_is_gone_from_lists_counts_and_relations() {
    let (_database, r) = connect("dropped").await;
    r.abilities::<Post>().filter("read").keep(|_: &(), post: &Post| post.id != 2);

    let found =
        ask(&r, "{ posts(orderBy: { id: asc }) { id } postsCount users(orderBy: { id: asc }) { posts { id } } }").await;

    assert_eq!(found["posts"], json!([{ "id": "1" }, { "id": "3" }, { "id": "4" }, { "id": "5" }]));
    assert_eq!(found["postsCount"], json!(4));
    let related: Vec<_> =
        found["users"].as_array().unwrap().iter().map(|u| u["posts"].as_array().unwrap().len()).collect();
    assert_eq!(related, [2, 2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_filled_with_kept_rows() {
    let (_database, r) = connect("page").await;
    r.abilities::<Shelf>().filter("read").keep(|_: &(), shelf: &Shelf| shelf.label != "two");

    let found = ask(&r, "{ shelves(orderBy: { row: asc, slot: asc }, limit: 2, offset: 1) { label } }").await;
    assert_eq!(found, json!({ "shelves": [{ "label": "three" }, { "label": "four" }] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_can_neither_change_nor_add_rows() {
    let (_database, r) = connect("forged").await;
    r.abilities::<Post>().filter("read").by(|f: FilterArgs<(), Post>| async move {
        let forged = |id| Post { id, title: "forged".into(), owner_id: 2, owner: Default::default() };
        Ok(f.entities.iter().map(|post| forged(post.id)).chain([forged(99)]).collect())
    });

    let found = ask(&r, "{ posts(orderBy: { id: asc }, limit: 2) { id title } postsCount }").await;
    let posts = json!([{ "id": "1", "title": "a" }, { "id": "2", "title": "b" }]);
    assert_eq!(found, json!({ "posts": posts, "postsCount": 5 }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_prefetch_shows_no_rows() {
    let (_database, r) = connect("prefetch").await;
    r.abilities::<Post>()
        .filter("read")
        .prefetch(|_: Arc<()>| async { Err::<(), _>(Error::new("the service is down")) })
        .keep(|_, _, _| true);

    let answer = r.execute(r.session(Arc::new(())), "{ posts { id } }").await;
    assert_eq!(answer.errors.len(), 1);
    assert_eq!(serde_json::to_value(&answer.data).unwrap(), Json::Null);
}

/// Today only the last of them keeps the owner.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "a post lost the owner it shares")]
async fn posts_with_one_owner_all_keep_it() {
    let (_database, r) = connect("shared").await;
    r.abilities::<User>().filter("read").keep(|_: &(), _: &User| true);

    // `owner` is required, so a lost one is an error
    let answer = r.execute(r.session(Arc::new(())), "{ posts(orderBy: { id: asc }) { owner { name } } }").await;
    assert!(answer.errors.is_empty(), "a post lost the owner it shares: {:?}", answer.errors);
}

/// Today no row with such a key is found again after the filter.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "the kept parts are gone")]
async fn rows_with_a_newtype_as_key_are_kept() {
    let (_database, r) = connect("newtype").await;
    r.abilities::<Part>().filter("read").keep(|_: &(), part: &Part| part.name != "nut");

    let found = ask(&r, "{ parts(orderBy: { name: asc }) { name } }").await;
    assert_eq!(found["parts"], json!([{ "name": "bolt" }, { "name": "long bolt" }]), "the kept parts are gone");
}
