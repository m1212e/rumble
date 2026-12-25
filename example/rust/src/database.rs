//! Creates and fills the example's tables. Your project would have its
//! migrations instead.

use toasty::Db;
use toasty_driver_postgresql::PostgreSQL;

use crate::AnyError;
use crate::models::{Comment, Post, User};

const TABLES: [&str; 3] = [
    "create table if not exists rust_example_users (
        id serial primary key,
        name text not null,
        email text
    )",
    "create table if not exists rust_example_posts (
        id serial primary key,
        title text not null,
        published boolean not null,
        author_id integer not null references rust_example_users on delete cascade
    )",
    "create table if not exists rust_example_comments (
        id serial primary key,
        text text not null,
        post_id integer not null references rust_example_posts on delete cascade
    )",
];

pub async fn prepare(url: &str) -> Result<(), AnyError> {
    let mut db = Db::builder().models(toasty::models!(User, Post, Comment)).build(PostgreSQL::new(url)?).await?;
    for table in TABLES {
        toasty::sql::statement(table).exec(&mut db).await?;
    }

    if User::all().count().exec(&mut db).await? == 0 {
        fill(&mut db).await?;
    }

    Ok(())
}

async fn fill(db: &mut Db) -> Result<(), AnyError> {
    let users = toasty::create!(User::[
        { name: "Ada", email: "ada@example.com" },
        { name: "Bob", email: "bob@example.com" },
    ])
    .exec(db)
    .await?;

    let [ada, bob] = [users[0].id, users[1].id];
    let posts = toasty::create!(Post::[
        { title: "Hello world", published: true, author_id: ada },
        { title: "An unfinished thought", published: false, author_id: ada },
        { title: "Bob's first post", published: true, author_id: bob },
    ])
    .exec(db)
    .await?;

    toasty::create!(Comment::[
        { text: "Welcome!", post_id: posts[0].id },
        { text: "Buy spam today", post_id: posts[0].id },
        { text: "Nobody sees this yet", post_id: posts[1].id },
    ])
    .exec(db)
    .await?;

    Ok(())
}
