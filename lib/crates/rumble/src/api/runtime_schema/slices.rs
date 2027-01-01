//! The small APIs: each has the models of the app and the few tables that some
//! requests needed together. They are built when first asked for, and the ones
//! used last are kept.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{OnceCell, Semaphore};

use super::rights::Rights;
use crate::api::{Error, ErrorCode};
use crate::engine::{Ending, Engine};

/// What a small API has to have. Requests with the same needs share one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct Needs {
    /// The tables made at runtime that clients can read, by their names in the
    /// database. With names, all other columns are hidden.
    pub tables: BTreeMap<String, Option<BTreeSet<String>>>,

    /// Those that only the rules look at.
    pub behind: BTreeSet<String>,

    /// Clients get fields they don't name, so columns can be hidden.
    pub is_open: bool,

    /// The names of fields that the app's models or its own ones may have;
    /// `None` for all of them.
    pub fields: Option<BTreeSet<String>>,
}

/// How many are built at once: it keeps a processor busy, which running
/// requests need as well.
const BUILDERS: usize = 2;

/// How many more wait for their turn. One is built in milliseconds, so this is a
/// burst that only someone who tries to keep others out sends.
const MOST_WAITING: usize = 500;

pub(super) struct Slices {
    /// How many are kept.
    most: usize,
    kept: Mutex<Kept>,
    builders: Semaphore,
    waiting: Semaphore,

    /// Counts the uses, to tell which was the last.
    uses: AtomicU64,
}

#[derive(Default)]
struct Kept {
    slices: HashMap<Needs, Arc<Slice>>,

    /// Those not kept any more whose subscriptions may go on.
    left: Vec<(Needs, Ending)>,
}

/// A small API.
#[derive(Clone)]
pub(super) struct Built {
    pub engine: Engine,
    pub rights: Arc<Rights>,
}

#[derive(Default)]
struct Slice {
    built: OnceCell<Built>,
    last_use: AtomicU64,

    /// One of its tables changed, maybe after it was read.
    outdated: AtomicBool,
}

impl Slices {
    pub fn new(most: usize) -> Self {
        Self {
            most,
            kept: Mutex::default(),
            builders: Semaphore::new(BUILDERS),
            waiting: Semaphore::new(BUILDERS + MOST_WAITING),
            uses: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.kept.lock().unwrap().slices.len()
    }

    /// The API that `needs` says. Requests that ask for the same one meanwhile
    /// wait for one build.
    pub async fn get<F, Fut>(&self, needs: &Needs, build: F) -> Result<Built, Error>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Built, Error>>,
    {
        loop {
            let slice = self.slice(needs);
            let build = || async {
                let busy = |_| Error::new("too many new requests at once, try again").with_code(ErrorCode::Timeout);
                let _place = self.waiting.try_acquire().map_err(busy)?;
                let _turn = self.builders.acquire().await;
                build().await
            };

            let built = slice.built.get_or_try_init(build).await.cloned();
            let mut kept = self.kept.lock().unwrap();
            match &built {
                Ok(_) => kept.make_room(self.most),
                // one that others wait for is theirs to build or to remove
                Err(_) if Arc::strong_count(&slice) == 2 => drop(kept.slices.remove(needs)),
                Err(_) => {}
            }

            drop(kept);
            let built = built?;
            if !slice.outdated.load(Ordering::SeqCst) {
                return Ok(built);
            }
        }
    }

    fn slice(&self, needs: &Needs) -> Arc<Slice> {
        let mut kept = self.kept.lock().unwrap();
        let slice = match kept.slices.get(needs) {
            Some(slice) => slice.clone(),
            None => kept.slices.entry(needs.clone()).or_default().clone(),
        };

        slice.last_use.store(self.uses.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        slice
    }

    /// Forgets those with one of the `changed` tables and ends their
    /// subscriptions. Requests that run on them go on.
    pub fn forget(&self, changed: &HashSet<String>) {
        let has_changed = |needs: &Needs| needs.tables.keys().chain(&needs.behind).any(|table| changed.contains(table));
        let mut kept = self.kept.lock().unwrap();
        kept.slices.retain(|needs, slice| {
            let stays = !has_changed(needs);
            if !stays {
                slice.outdated.store(true, Ordering::SeqCst);
                if let Some(built) = slice.built.get() {
                    built.engine.ending().end();
                }
            }

            stays
        });

        kept.left.retain(|(needs, ending)| {
            let stays = !has_changed(needs);
            if !stays {
                ending.end();
            }

            stays && ending.is_needed()
        });
    }
}

impl Kept {
    /// Keeps the `most` that were used last.
    fn make_room(&mut self, most: usize) {
        if self.slices.len() <= most {
            return;
        }

        // those that are being built can't be told to end yet
        let built = self.slices.iter().filter(|(_, slice)| slice.built.initialized());
        let mut built: Vec<_> = built.map(|(needs, slice)| (slice.last_use.load(Ordering::Relaxed), needs)).collect();
        built.sort_unstable_by_key(|(last_use, _)| *last_use);

        let too_many = built.len().saturating_sub(most);
        let oldest: Vec<Needs> = built.into_iter().take(too_many).map(|(_, needs)| needs.clone()).collect();
        self.left.retain(|(_, ending)| ending.is_needed());
        for needs in oldest {
            let slice = self.slices.remove(&needs);
            let ending = slice.and_then(|slice| slice.built.get().map(|built| built.engine.ending()));
            self.left.extend(ending.map(|ending| (needs, ending)));
        }
    }
}
