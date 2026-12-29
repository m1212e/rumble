//! Migrates the database and fills it with example data.
//!
//! The migrations in `toasty/migrations` come from the models. After a change
//! to a model, write the next one with the Toasty CLI
//! (`cargo install toasty-cli`):
//!
//! ```sh
//! toasty -p rumble-example migrate generate --name add_likes
//! ```

use rumble::EmailAddress;
use toasty::Db;
use toasty::migration::MigrationSet;
use toasty_driver_postgresql::PostgreSQL;

use crate::AnyError;
use crate::models::{Comment, Post, User};
use crate::profile::{Address, Contact, Role};

/// The files in `toasty/migrations`, compiled into the program.
const MIGRATIONS: MigrationSet = toasty::embed_migrations!();

/// Applies the migrations the database doesn't have yet, and adds the example
/// data if there is none. Returns the connection.
pub async fn prepare(url: &str) -> Result<Db, AnyError> {
    let mut db = Db::builder().models(toasty::models!(User, Post, Comment)).build(PostgreSQL::new(url)?).await?;
    MIGRATIONS.apply(&db).await?;

    if User::all().count().exec(&mut db).await? == 0 {
        fill(&mut db).await?;
    }

    Ok(db)
}

async fn fill(db: &mut Db) -> Result<(), AnyError> {
    let users = toasty::create!(User::[
        {
            name: "Ada",
            email: "ada@example.com".parse::<EmailAddress>()?,
            role: Role::Moderator,
            address: Address { street: "Mill Lane 1".into(), city: "Bonn".into() },
            contact: Contact::Phone("+49 228 123456".parse()?),
        },
        {
            name: "Bob",
            email: "bob@example.com".parse::<EmailAddress>()?,
            role: Role::Author,
            contact: Contact::Chat { server: "chat.example.com".into(), nick: "bob".into() },
        },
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
