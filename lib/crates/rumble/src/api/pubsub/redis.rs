//! Redis as a pubsub (feature `redis`).

use futures_util::StreamExt;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use tokio::sync::Mutex;

use crate::engine::pubsub::{DEFAULT_CHANNEL, Deliver, Listening, PubSubBackend};

use crate::Error;

/// Redis `PUBLISH`/`SUBSCRIBE`; subscribing uses a connection of its own.
/// Connects again when a connection is lost.
pub struct RedisPubSub {
    client: redis::Client,
    publisher: Mutex<MultiplexedConnection>,
    channel: String,
}

impl RedisPubSub {
    /// Connects to `redis://...`.
    pub async fn connect(url: &str) -> Result<Self, Error> {
        let client = redis::Client::open(url).map_err(rd)?;
        let publisher = client.get_multiplexed_async_connection().await.map_err(rd)?;
        Ok(Self { client, publisher: Mutex::new(publisher), channel: DEFAULT_CHANNEL.into() })
    }

    /// Uses another channel than `rumble_changes`.
    pub fn channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = channel.into();
        self
    }
}

#[async_trait::async_trait]
impl PubSubBackend for RedisPubSub {
    async fn publish(&self, message: String) -> Result<(), Error> {
        let mut publisher = self.publisher.lock().await;
        let sent: Result<i64, _> = publisher.publish(&self.channel, &message).await;
        match sent {
            Err(e) if e.is_unrecoverable_error() => {
                *publisher = self.client.get_multiplexed_async_connection().await.map_err(rd)?;
                let _: i64 = publisher.publish(&self.channel, &message).await.map_err(rd)?;
                Ok(())
            }
            sent => sent.map(|_| ()).map_err(rd),
        }
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, Error> {
        let mut pubsub = self.client.get_async_pubsub().await.map_err(rd)?;
        pubsub.subscribe(&self.channel).await.map_err(rd)?;

        Ok(Box::pin(async move {
            let mut messages = pubsub.on_message();
            while let Some(message) = messages.next().await {
                if let Ok(payload) = message.get_payload::<String>() {
                    deliver(&payload);
                }
            }

            Err(Error::new("redis pubsub: connection lost"))
        }))
    }
}

fn rd(e: redis::RedisError) -> Error {
    Error::new(format!("redis pubsub: {e}"))
}
