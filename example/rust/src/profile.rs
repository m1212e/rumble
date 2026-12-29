//! Types for the columns of a model. With `toasty::Embed` they need no table of
//! their own, and show up in the API together with the model.

use rumble::PhoneNumber;

/// A struct becomes an object. Clients can filter and sort by its fields.
#[derive(Clone, Debug, toasty::Embed)]
pub struct Address {
    pub street: String,
    pub city: String,
}

/// An enum becomes an enum: `AUTHOR` and `MODERATOR`.
#[derive(Clone, Debug, toasty::Embed)]
pub enum Role {
    Author,
    Moderator,
}

/// An enum with data becomes an object with the `variant` and a field for each
/// variant: `contact { variant phone { value } chat { server nick } }`. Clients
/// can only filter by the `variant`.
#[derive(Clone, Debug, toasty::Embed)]
pub enum Contact {
    Phone(PhoneNumber),
    Chat { server: String, nick: String },
}
