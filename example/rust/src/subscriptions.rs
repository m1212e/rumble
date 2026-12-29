//! Streams of your own events, besides the subscriptions every query has.

use std::time::Duration;

use futures_util::stream;
use rumble::{Resolve, Rumble};

use crate::context::Caller;

#[derive(rumble::Args)]
struct Countdown {
    from: i32,
}

pub fn expose(r: &Rumble) {
    // counts down to zero, one number a second
    r.subscription_field("countdown").stream(|r: Resolve<Caller, Countdown>| {
        stream::unfold(r.args.from, |left| async move {
            if left < 0 {
                return None;
            }

            tokio::time::sleep(Duration::from_secs(1)).await;
            Some((Ok(left), left - 1))
        })
    });
}
