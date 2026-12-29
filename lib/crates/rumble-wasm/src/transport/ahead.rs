//! Streams whose reader sets the pace.

use std::future::poll_fn;

use futures_channel::mpsc::{Receiver, channel};
use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};

use crate::runtime;

/// Runs `items` in the background, one ahead of the reader. Without the wait
/// for it, a client that doesn't read would fill the memory with results; the
/// subscription behind makes one out of all changes meanwhile.
pub(super) fn one_ahead<T: 'static>(mut items: BoxStream<'static, T>) -> (AbortHandle, Receiver<T>) {
    let (mut sender, receiver) = channel(0);
    let (abort, registration) = AbortHandle::new_pair();

    let run = async move {
        while poll_fn(|cx| sender.poll_ready(cx)).await.is_ok() {
            let Some(item) = items.next().await else { break };
            let _ = sender.start_send(item);
        }
    };

    runtime::spawn_detached(Abortable::new(run, registration).map(drop));
    (abort, receiver)
}
