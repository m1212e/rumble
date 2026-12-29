//! Who is calling: built once per request, then given to every ability and
//! resolver.

use rumble::{Error, RequestHead};

pub struct Caller {
    /// `None`: not signed in.
    pub user_id: Option<i32>,

    /// A bot that uses GraphQL or REST. `main` tells rumble to treat it as AI.
    pub is_bot: bool,
}

impl Caller {
    pub fn signed_in(&self) -> Result<i32, Error> {
        self.user_id.ok_or_else(|| Error::unauthenticated("Sign in first."))
    }
}

/// Reads the caller from the `x-user-id` header. A real server would check a
/// session or a token here. An `Err` refuses the request.
pub async fn caller(request: RequestHead) -> Result<Caller, Error> {
    let is_bot = request.headers.contains_key("x-bot");
    let Some(header) = request.headers.get("x-user-id") else {
        return Ok(Caller { user_id: None, is_bot });
    };

    let id = header.to_str().ok().and_then(|id| id.parse().ok());
    let id = id.ok_or_else(|| Error::unauthenticated("`x-user-id` is not a user id."))?;
    Ok(Caller { user_id: Some(id), is_bot })
}
