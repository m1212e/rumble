//! The messages to a target, as Apollo's callback protocol has them. No crate has
//! their types without a client or a router around them:
//! <https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/callback-protocol>

use async_graphql::Response;
use serde::Serialize;
use serde_json::{Value as Json, json};

/// A message about the subscription `id`.
#[derive(Serialize)]
pub(super) struct Message<'a> {
    pub kind: Kind,

    #[serde(flatten)]
    pub action: Action,

    pub id: &'a str,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier: Option<&'a str>,
}

/// The only one there is.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Subscription,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub(super) enum Action {
    /// Asks whether the target wants the messages.
    Check,

    /// A result of the subscription.
    Next { payload: Box<Response> },

    /// The subscription ended. `errors` say what went wrong, if something did.
    Complete {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        errors: Vec<Json>,
    },
}

/// Why a subscription ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// Its caller stopped it.
    Stopped,

    /// There are no more results.
    Completed,

    /// Its last result was an error.
    Failed,

    /// It ran as long as it may.
    Lifetime,

    /// The target didn't take a message.
    Undeliverable,

    /// The target answered that it wants no more messages.
    Unwanted,

    /// More events waited than are kept.
    TooManyEvents,

    /// The instance shuts down.
    Shutdown,
}

impl End {
    /// The last message, for a target that wants to hear it.
    pub(super) fn message(self) -> Option<Action> {
        let (code, message) = match self {
            Self::Unwanted => return None,
            Self::Stopped | Self::Completed => return Some(Action::Complete { errors: vec![] }),
            Self::Failed => ("SUBSCRIPTION_FAILED", "The subscription ended with an error."),
            Self::Lifetime => ("MAX_LIFETIME_REACHED", "The subscription ran as long as it may."),
            Self::Undeliverable => ("DELIVERY_FAILED", "A message could not be delivered."),
            Self::TooManyEvents => ("TOO_MANY_EVENTS", "More events waited for delivery than are kept."),
            Self::Shutdown => ("SERVER_SHUTDOWN", "The server shuts down. Start the subscription again."),
        };

        Some(Action::Complete { errors: vec![json!({ "message": message, "extensions": { "code": code } })] })
    }

    /// The codes of [`message`](Self::message), for the description of the API.
    pub(crate) fn codes() -> impl Iterator<Item = Json> {
        let ends = [Self::Failed, Self::Lifetime, Self::Undeliverable, Self::TooManyEvents, Self::Shutdown];
        ends.into_iter().filter_map(|end| match end.message()? {
            Action::Complete { mut errors } => Some(errors.pop()?["extensions"]["code"].take()),
            _ => None,
        })
    }
}
