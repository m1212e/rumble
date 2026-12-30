//! Postgres `LISTEN`/`NOTIFY` as a pubsub (feature `postgres`).

use std::sync::Arc;

use futures_util::StreamExt;
use tokio::sync::{Mutex, mpsc};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{AsyncMessage, Client, NoTls, Notification, Socket};

use crate::engine::pubsub::{DEFAULT_CHANNEL, Deliver, Listening, PubSubBackend};
use crate::engine::sql_bridge::quoted;

use crate::{BoxFuture, Error};

/// Postgres `LISTEN`/`NOTIFY` on a connection of its own. Connects again
/// when it is lost.
pub struct PostgresPubSub {
    /// Opens a new connection when the last one is lost.
    connect: Connect,

    connection: Mutex<Connection>,
    channel: String,
}

type Connect = Box<dyn Fn() -> BoxFuture<Result<Connection, Error>> + Send + Sync>;

struct Connection {
    client: Arc<Client>,

    /// Taken by the subscriber.
    notifications: Option<mpsc::UnboundedReceiver<Notification>>,
}

impl PostgresPubSub {
    /// Connects without TLS; see [`PostgresPubSub::connect_tls`].
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Self::connect_tls(url, NoTls).await
    }

    pub async fn connect_tls<T>(url: &str, tls: T) -> Result<Self, Error>
    where
        T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
        T::Stream: Send + 'static,
        T::TlsConnect: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let url = url.to_owned();
        let connect = Box::new(move || -> BoxFuture<_> { Box::pin(open(url.clone(), tls.clone())) });
        let connection = Mutex::new(connect().await?);
        Ok(Self { connect, connection, channel: DEFAULT_CHANNEL.into() })
    }

    /// Uses another channel than `rumble_changes`.
    pub fn channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = channel.into();
        self
    }

    /// The connection, a new one if it was lost.
    async fn connection(&self) -> Result<tokio::sync::MutexGuard<'_, Connection>, Error> {
        let mut connection = self.connection.lock().await;
        if connection.client.is_closed() {
            *connection = (self.connect)().await?;
        }

        Ok(connection)
    }
}

async fn open<T>(url: String, tls: T) -> Result<Connection, Error>
where
    T: MakeTlsConnect<Socket>,
    T::Stream: Send + 'static,
{
    let (client, mut connection) = tokio_postgres::connect(&url, tls).await.map_err(pg)?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut messages = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));
        while let Some(Ok(message)) = messages.next().await {
            if let AsyncMessage::Notification(notification) = message {
                let _ = tx.send(notification);
            }
        }
    });

    Ok(Connection { client: Arc::new(client), notifications: Some(rx) })
}

#[async_trait::async_trait]
impl PubSubBackend for PostgresPubSub {
    async fn publish(&self, message: String) -> Result<(), Error> {
        let client = self.connection().await?.client.clone();
        client.execute("select pg_notify($1, $2)", &[&self.channel, &message]).await.map_err(pg)?;
        Ok(())
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, Error> {
        let mut connection = self.connection().await?;
        if connection.notifications.is_none() {
            return Err(Error::new("PostgresPubSub is already subscribed"));
        }

        connection.client.batch_execute(&format!("LISTEN {}", quoted(&self.channel))).await.map_err(pg)?;

        let notifications = connection.notifications.take();
        let wanted = self.channel.clone();
        Ok(Box::pin(async move {
            let Some(mut notifications) = notifications else { return Ok(()) };
            while let Some(notification) = notifications.recv().await {
                if notification.channel() == wanted {
                    deliver(notification.payload());
                }
            }

            Err(Error::new("postgres pubsub: connection lost"))
        }))
    }
}

fn pg(e: tokio_postgres::Error) -> Error {
    Error::new(format!("postgres pubsub: {e}"))
}
