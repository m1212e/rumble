//! Server-sent events: answers that stream.

use std::time::Duration;

use futures_util::future::{Either, select};
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};

use super::{Body, HttpResponse};
use crate::engine::Runtime;

/// How long an event stream may stay quiet before it sends a comment, so
/// proxies and servers (Bun closes idle connections after 10 seconds) don't
/// cut it.
const KEEP_ALIVE: Duration = Duration::from_secs(5);

/// An empty comment.
const OPENING: &[u8] = b":\n\n";

impl HttpResponse {
    /// Sends `events` as they come, after a comment. Whatever compresses the
    /// answer on its way decides by the first bytes whether to collect more, and
    /// would keep the first event of a quiet stream.
    pub(crate) fn event_stream(events: impl Stream<Item = Vec<u8>> + Send + 'static) -> Self {
        let headers = [
            ("content-type", "text/event-stream; charset=utf-8"),
            ("cache-control", "no-cache, no-transform"),
            // nginx would collect the events otherwise
            ("x-accel-buffering", "no"),
        ];

        Self {
            status: 200,
            headers: headers.map(|(name, value)| (name.into(), value.into())).into(),
            body: Body::Stream(stream::once(async { OPENING.to_vec() }).chain(events).boxed()),
        }
    }

    /// Sends comments while an event stream is quiet.
    pub(super) fn kept_alive(mut self, runtime: &Runtime) -> Self {
        if let Body::Stream(events) = self.body {
            self.body = Body::Stream(pinging(events, runtime.clone(), KEEP_ALIVE));
        }

        self
    }
}

/// Interleaves `: ping` comments into an event stream while it is quiet.
fn pinging(events: BoxStream<'static, Vec<u8>>, runtime: Runtime, every: Duration) -> BoxStream<'static, Vec<u8>> {
    stream::unfold(events, move |mut events| {
        let tick = runtime.sleep(every);

        async move {
            let next = match select(events.next(), tick).await {
                Either::Left((item, _)) => item,
                Either::Right(_) => Some(b": ping\n\n".to_vec()),
            };

            next.map(|chunk| (chunk, events))
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pings_quiet_streams() {
        let runtime = Runtime::new(|task| drop(tokio::spawn(task)), |time| Box::pin(tokio::time::sleep(time)));
        let (tx, rx) = futures_channel::mpsc::unbounded::<Vec<u8>>();
        let mut out = pinging(rx.boxed(), runtime, Duration::from_millis(20));
        assert_eq!(out.next().await, Some(b": ping\n\n".to_vec()));
        tx.unbounded_send(b"event".to_vec()).unwrap();
        assert_eq!(out.next().await, Some(b"event".to_vec()));
        drop(tx);
        assert_eq!(out.next().await, None);
    }
}
