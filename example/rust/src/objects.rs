//! The object types: a model's columns and relations, and fields of your own.

use rumble::{Error, Resolve, Rumble};

use crate::context::Caller;
use crate::models::{Comment, Post, User};

/// Doc comments describe the arguments in the schema.
#[derive(rumble::Args)]
struct Greeting {
    /// How to greet, `Hello` by default.
    word: Option<String>,
}

pub fn expose(r: &Rumble) {
    r.implement_object::<User>().field("greeting").resolve(|r: Resolve<Caller, Greeting, User>| async move {
        let word = r.args.word.as_deref().unwrap_or("Hello");
        Ok::<_, Error>(format!("{word} {}", r.parent.name))
    });

    r.implement_object::<Post>();
    r.implement_object::<Comment>();
}
