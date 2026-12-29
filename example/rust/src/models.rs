//! The tables. Fields and relations become the fields of the GraphQL types.

use rumble::EmailAddress;
use toasty::Deferred;

use crate::profile::{Address, Contact, Role};

#[derive(Debug, toasty::Model)]
#[table = "rust_example_users"]
pub struct User {
    #[key]
    #[auto]
    pub id: i32,

    pub name: String,

    /// Only the user reads it (see `abilities`). A column that a rule may hide
    /// has to be an `Option`. As an `EmailAddress` it is one in the API, too:
    /// filters check and normalize the address they look for.
    pub email: Option<EmailAddress>,

    pub role: Role,

    /// An object in the API: `where: { address: { city: { eq: "Bonn" } } }`.
    pub address: Option<Address>,

    pub contact: Option<Contact>,

    #[has_many(pair = author)]
    pub posts: Deferred<Vec<Post>>,
}

#[derive(Debug, toasty::Model)]
#[table = "rust_example_posts"]
pub struct Post {
    #[key]
    #[auto]
    pub id: i32,

    pub title: String,
    pub published: bool,

    #[index]
    pub author_id: i32,

    #[belongs_to(key = author_id, references = id)]
    pub author: Deferred<User>,

    #[has_many(pair = post)]
    pub comments: Deferred<Vec<Comment>>,
}

#[derive(Debug, toasty::Model)]
#[table = "rust_example_comments"]
pub struct Comment {
    #[key]
    #[auto]
    pub id: i32,

    pub text: String,

    #[index]
    pub post_id: i32,

    #[belongs_to(key = post_id, references = id)]
    pub post: Deferred<Post>,
}
