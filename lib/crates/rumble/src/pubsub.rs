//! Change notifications for subscriptions and query subscriptions.
//!
//! The engine announces every write it makes as a change of the written
//! model, with the primary keys of the written rows. A query subscription runs
//! again when a change concerns a row it holds; an insert, or an update of
//! a row it does not hold, re-runs it only if the row can enter it (see
//! `graphql::subscription`). A change without keys re-runs every query subscription that
//! reads the model. Writes made outside the engine are announced with
//! [`crate::Engine::changed`] and [`crate::Engine::changed_rows`]. To share
//! changes between several server instances, a host forwards announcements
//! (see [`crate::Builder::on_change`]) to a broker such as Redis or Postgres
//! `NOTIFY`, and passes the ones it receives to [`crate::Engine::notify`].

use std::sync::Arc;

use serde_json::Value as Json;
use tokio::sync::broadcast;

pub type Forward = Arc<dyn Fn(&str) + Send + Sync>;

/// What a write did to its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Insert,
    Update,
    Delete,
}

/// A change to rows of a model.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub model: String,

    /// The written rows' primary keys (see [`key_text`]); `None`: any row.
    pub rows: Option<(ChangeKind, Vec<String>)>,
}

/// Packs announcements into as few messages as fit the limit, for a
/// broker: `<instance>:<change>\n<change>…`. Changes of the same model and
/// kind merge their keys; a change without keys takes in every other change
/// of its model. [`crate::Engine::notify`] takes a message's part after the
/// instance.
pub fn pack(instance: &str, changes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut merged: Vec<Change> = Vec::new();
    for change in changes.into_iter().map(|c| Change::decode(&c)) {
        merge(&mut merged, change);
    }

    let mut out: Vec<String> = Vec::new();
    for change in merged.iter().map(Change::encode) {
        match out.last_mut() {
            Some(last) if last.len() + 1 + change.len() <= MAX_MESSAGE => {
                last.push('\n');
                last.push_str(&change);
            }
            _ => out.push(format!("{instance}:{change}")),
        }
    }

    out
}

fn merge(merged: &mut Vec<Change>, change: Change) {
    let same_model = |c: &Change| c.model == change.model;
    if merged.iter().any(|c| same_model(c) && c.rows.is_none()) {
        return;
    }

    let Some((kind, keys)) = change.rows else {
        merged.retain(|c| !same_model(c));
        merged.push(change);
        return;
    };

    match merged.iter_mut().find(|c| same_model(c) && c.rows.as_ref().is_some_and(|(k, _)| *k == kind)) {
        Some(Change { rows: Some((_, held)), .. }) => {
            for key in keys {
                if !held.contains(&key) {
                    held.push(key);
                }
            }
        }
        _ => merged.push(Change { model: change.model, rows: Some((kind, keys)) }),
    }
}

/// The changes of a message [`pack`] made, without its instance.
pub fn unpack(message: &str) -> impl Iterator<Item = Change> + '_ {
    message.split('\n').filter(|c| !c.is_empty()).map(Change::decode)
}

/// Longest message the backends carry (Postgres `NOTIFY` allows 8000
/// bytes); a change with more keys goes out without them.
const MAX_MESSAGE: usize = 7000;

impl Change {
    /// Any row of `model`.
    pub fn any(model: impl Into<String>) -> Self {
        Self { model: model.into(), rows: None }
    }

    /// The message carried between instances: `post`, or
    /// `post;update;["p1","p2"]`.
    pub fn encode(&self) -> String {
        let Some((kind, keys)) = &self.rows else { return self.model.clone() };
        let kind = match kind {
            ChangeKind::Insert => "insert",
            ChangeKind::Update => "update",
            ChangeKind::Delete => "delete",
        };

        let message = format!("{};{kind};{}", self.model, Json::from(keys.clone()));
        if message.len() > MAX_MESSAGE {
            return self.model.clone();
        }

        message
    }

    pub fn decode(message: &str) -> Self {
        let mut parts = message.splitn(3, ';');
        let model = parts.next().unwrap_or_default().to_owned();
        let kind = match parts.next() {
            Some("insert") => ChangeKind::Insert,
            Some("update") => ChangeKind::Update,
            Some("delete") => ChangeKind::Delete,
            _ => return Self::any(model),
        };

        match parts.next().and_then(|k| serde_json::from_str::<Vec<String>>(k).ok()) {
            Some(keys) => Self { model, rows: Some((kind, keys)) },
            None => Self::any(model),
        }
    }
}

/// A primary key as changes name it: the value's text (`"p1"`, `"42"`),
/// a JSON array of them for composite keys.
pub fn key_text(values: &[Json]) -> String {
    fn one(v: &Json) -> String {
        match v {
            Json::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    match values {
        [single] => one(single),
        many => Json::from(many.iter().map(one).collect::<Vec<_>>()).to_string(),
    }
}

pub(crate) struct PubSub {
    local: broadcast::Sender<Arc<Change>>,
    forward: Option<Forward>,
}

impl PubSub {
    pub fn new(forward: Option<Forward>) -> Self {
        let (local, _) = broadcast::channel(1024);
        Self { local, forward }
    }

    /// A change made by this instance: delivered here and forwarded.
    pub fn publish(&self, change: Change) {
        if let Some(forward) = &self.forward {
            forward(&change.encode());
        }

        self.notify(change);
    }

    /// A change, wherever it was made: delivered to this instance only.
    pub fn notify(&self, change: Change) {
        let _ = self.local.send(Arc::new(change));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Change>> {
        self.local.subscribe()
    }

    /// Passes on the changes of a message from another instance (the part
    /// after `<instance>:`), under a `rumble.pubsub.receive` span.
    pub(crate) fn receive(&self, instance: &str, changes: &str) {
        let changes: Vec<_> = unpack(changes).collect();
        let _span = crate::telemetry::span!(
            parent: None,
            "rumble.pubsub.receive",
            rumble.instance = instance,
            messaging.operation.type = "receive",
            rumble.pubsub.changes = changes.len(),
        )
        .entered();

        for change in changes {
            self.notify(change);
        }
    }
}

/// Receives one message of the backend.
pub type Deliver = Arc<dyn Fn(&str) + Send + Sync>;

/// Carries change announcements between server instances. rumble publishes
/// `"<instance>:<change>"` for each of its changes (see [`Change::encode`]) and ignores its own when
/// they come back. Built in: [`PostgresPubSub`] (feature `postgres`) and
/// [`RedisPubSub`] (feature `redis`), speaking the same channel and format as
/// the TS package, so Rust and TS servers can share one.
#[async_trait::async_trait]
pub trait PubSubBackend: Send + Sync + 'static {
    async fn publish(&self, message: String) -> Result<(), crate::Error>;

    /// Runs after a change and before its message is packed: the changes made
    /// until it returns join that message. Returns at once by default.
    async fn collect(&self) {}

    /// Delivers the messages of every instance until the connection ends.
    async fn subscribe(&self, deliver: Deliver) -> Result<(), crate::Error>;
}

/// The channel the built-in backends use unless told otherwise.
pub const DEFAULT_CHANNEL: &str = "rumble_changes";

/// A random id for this instance's messages.
pub(crate) fn instance_id() -> String {
    use std::hash::{BuildHasher, Hasher};

    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_usize(&h as *const _ as usize);
    format!("{:016x}", h.finish())
}

#[cfg(feature = "postgres")]
pub use postgres::PostgresPubSub;
#[cfg(feature = "redis")]
pub use redis_backend::RedisPubSub;

#[cfg(feature = "postgres")]
mod postgres {
    use std::sync::Mutex;

    use futures_util::StreamExt;
    use tokio::sync::mpsc;
    use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
    use tokio_postgres::{AsyncMessage, NoTls, Socket};

    use super::Deliver;
    use crate::Error;

    /// Postgres `LISTEN`/`NOTIFY` on a connection of its own.
    pub struct PostgresPubSub {
        client: tokio_postgres::Client,
        channel: String,
        notifications: Mutex<Option<mpsc::UnboundedReceiver<(String, String)>>>,
    }

    impl PostgresPubSub {
        /// Connects without TLS; see [`PostgresPubSub::connect_tls`].
        pub async fn connect(url: &str) -> Result<Self, Error> {
            Self::connect_tls(url, NoTls).await
        }

        pub async fn connect_tls<T>(url: &str, tls: T) -> Result<Self, Error>
        where
            T: MakeTlsConnect<Socket>,
            T::Stream: Send + 'static,
            <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
        {
            let (client, mut connection) = tokio_postgres::connect(url, tls).await.map_err(pg)?;
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut messages = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));
                while let Some(Ok(message)) = messages.next().await {
                    if let AsyncMessage::Notification(n) = message {
                        let _ = tx.send((n.channel().to_owned(), n.payload().to_owned()));
                    }
                }
            });

            Ok(Self { client, channel: super::DEFAULT_CHANNEL.into(), notifications: Mutex::new(Some(rx)) })
        }

        /// Uses another channel than `rumble_changes`.
        pub fn channel(mut self, channel: impl Into<String>) -> Self {
            self.channel = channel.into();
            self
        }
    }

    #[async_trait::async_trait]
    impl super::PubSubBackend for PostgresPubSub {
        async fn publish(&self, message: String) -> Result<(), Error> {
            self.client.execute("select pg_notify($1, $2)", &[&self.channel, &message]).await.map_err(pg)?;
            Ok(())
        }

        async fn subscribe(&self, deliver: Deliver) -> Result<(), Error> {
            let mut rx = self
                .notifications
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| Error::new("PostgresPubSub is already subscribed"))?;

            let ident = format!("\"{}\"", self.channel.replace('"', "\"\""));
            self.client.batch_execute(&format!("LISTEN {ident}")).await.map_err(pg)?;

            while let Some((channel, payload)) = rx.recv().await {
                if channel == self.channel {
                    deliver(&payload);
                }
            }

            Ok(())
        }
    }

    fn pg(e: tokio_postgres::Error) -> Error {
        Error::new(format!("postgres pubsub: {e}"))
    }
}

#[cfg(feature = "redis")]
mod redis_backend {

    use futures_util::StreamExt;
    use redis::AsyncCommands;

    use super::Deliver;
    use crate::Error;

    /// Redis `PUBLISH`/`SUBSCRIBE`; subscribing uses a connection of its own.
    pub struct RedisPubSub {
        client: redis::Client,
        publisher: redis::aio::MultiplexedConnection,
        channel: String,
    }

    impl RedisPubSub {
        /// Connects to `redis://...`.
        pub async fn connect(url: &str) -> Result<Self, Error> {
            let client = redis::Client::open(url).map_err(rd)?;
            let publisher = client.get_multiplexed_async_connection().await.map_err(rd)?;
            Ok(Self { client, publisher, channel: super::DEFAULT_CHANNEL.into() })
        }

        /// Uses another channel than `rumble_changes`.
        pub fn channel(mut self, channel: impl Into<String>) -> Self {
            self.channel = channel.into();
            self
        }
    }

    #[async_trait::async_trait]
    impl super::PubSubBackend for RedisPubSub {
        async fn publish(&self, message: String) -> Result<(), Error> {
            let mut c = self.publisher.clone();
            let _: i64 = c.publish(&self.channel, message).await.map_err(rd)?;
            Ok(())
        }

        async fn subscribe(&self, deliver: Deliver) -> Result<(), Error> {
            let mut pubsub = self.client.get_async_pubsub().await.map_err(rd)?;
            pubsub.subscribe(&self.channel).await.map_err(rd)?;

            let mut messages = pubsub.on_message();
            while let Some(msg) = messages.next().await {
                if let Ok(payload) = msg.get_payload::<String>() {
                    deliver(&payload);
                }
            }

            Ok(())
        }
    }

    fn rd(e: redis::RedisError) -> Error {
        Error::new(format!("redis pubsub: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(model: &str, kind: ChangeKind, keys: &[&str]) -> Change {
        Change { model: model.into(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
    }

    #[test]
    fn packs_changes() {
        let changes = [
            "posts;update;[\"p1\"]",
            "posts;update;[\"p2\",\"p1\"]",
            "users",
            "users;update;[\"u1\"]",
            "posts;delete;[\"p3\"]",
        ];

        let messages = pack("i", changes.map(String::from));
        assert_eq!(messages, ["i:posts;update;[\"p1\",\"p2\"]\nusers\nposts;delete;[\"p3\"]"]);

        let back: Vec<Change> = unpack(messages[0].split_once(':').unwrap().1).collect();
        assert_eq!(back.len(), 3);

        // large batches split at the message limit
        let many = (0..2000).map(|i| format!("m{i}"));
        let messages = pack("i", many);
        assert!(messages.len() > 1 && messages.iter().all(|m| m.len() <= 7000));
        assert_eq!(messages.iter().map(|m| unpack(m.split_once(':').unwrap().1).count()).sum::<usize>(), 2000);
    }

    #[test]
    fn change_messages() {
        let c = change("posts", ChangeKind::Update, &["p1", "[\"a\",\"1\"]"]);
        assert_eq!(Change::decode(&c.encode()), c);
        assert_eq!(Change::decode("posts"), Change::any("posts"));

        let many = Change { model: "posts".into(), rows: Some((ChangeKind::Delete, vec!["x".repeat(100); 100])) };
        assert_eq!(many.encode(), "posts", "too long for NOTIFY: any row");
    }
}
