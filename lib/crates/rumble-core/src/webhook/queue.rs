//! The results that wait while a message is on its way.

use std::collections::VecDeque;
use std::sync::Mutex;

use tokio::sync::Notify;

/// How many results wait at most.
const MAX_WAITING: usize = 100;

/// Which results matter when several wait.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Keep {
    /// The newest one, as each is all there is to know: those of a query.
    Newest,

    /// Every one: the events of the host's own subscriptions.
    All,
}

pub(super) struct Queue<T> {
    keep: Keep,
    waiting: Mutex<Waiting<T>>,

    /// Tells that `waiting` changed.
    changed: Notify,
}

struct Waiting<T> {
    results: VecDeque<T>,

    /// No more will come.
    finished: bool,
}

/// More results waited than are kept.
#[derive(Debug)]
pub(super) struct Full;

impl<T> Queue<T> {
    pub(super) fn new(keep: Keep) -> Self {
        let waiting = Waiting { results: VecDeque::new(), finished: false };
        Self { keep, waiting: Mutex::new(waiting), changed: Notify::new() }
    }

    pub(super) fn push(&self, result: T) -> Result<(), Full> {
        let results = &mut self.waiting.lock().unwrap().results;
        if self.keep == Keep::Newest {
            results.clear();
        }

        if results.len() == MAX_WAITING {
            return Err(Full);
        }

        results.push_back(result);
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn finish(&self) {
        self.waiting.lock().unwrap().finished = true;
        self.changed.notify_one();
    }

    /// The next result, once there is one; `None` after the last.
    pub(super) async fn next(&self) -> Option<T> {
        loop {
            {
                let mut waiting = self.waiting.lock().unwrap();
                if !waiting.results.is_empty() || waiting.finished {
                    return waiting.results.pop_front();
                }
            }

            self.changed.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_the_newest_or_all() {
        let rest = async |queue: &Queue<usize>| {
            queue.finish();
            let mut rest = vec![];
            while let Some(result) = queue.next().await {
                rest.push(result);
            }

            rest
        };

        let newest = Queue::new(Keep::Newest);
        (0..200).for_each(|i| newest.push(i).unwrap());
        assert_eq!(rest(&newest).await, [199]);

        let all = Queue::new(Keep::All);
        (0..MAX_WAITING).for_each(|i| all.push(i).unwrap());
        assert!(all.push(MAX_WAITING).is_err());
        assert_eq!(rest(&all).await, (0..MAX_WAITING).collect::<Vec<_>>());
    }
}
