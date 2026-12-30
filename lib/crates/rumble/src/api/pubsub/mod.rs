//! Shares changes between instances, so query subscriptions see each other's
//! writes: with [`PostgresPubSub`] (feature `postgres`), [`RedisPubSub`]
//! (feature `redis`) or a [`PubSubBackend`] of your own. All speak the format
//! of the TypeScript package, so Rust and TypeScript servers can share one.

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "redis")]
mod redis;

pub use crate::engine::pubsub::{Change, ChangeKind, DEFAULT_CHANNEL, Deliver, Listening, PubSubBackend};

#[cfg(feature = "postgres")]
pub use postgres::PostgresPubSub;
#[cfg(feature = "redis")]
pub use redis::RedisPubSub;
