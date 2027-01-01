//! The small APIs: each has the models of the app and the few tables that some
//! requests needed together. They are built when first asked for, and the ones
//! used last are kept.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{OnceCell, Semaphore};

use super::rights::Rights;
use crate::api::Error;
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

pub(super) struct Slices {
    /// How many are kept.
    most: usize,
    kept: Mutex<Kept>,
    builders: Semaphore,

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
        Self { most, kept: Mutex::default(), builders: Semaphore::new(BUILDERS), uses: AtomicU64::new(0) }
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
                let _turn = self.builders.acquire().await;
                build().await
            };

            let built = slice.built.get_or_try_init(build).await?.clone();
            if !slice.outdated.load(Ordering::SeqCst) {
                return Ok(built);
            }
        }
    }

    fn slice(&self, needs: &Needs) -> Arc<Slice> {
        let mut kept = self.kept.lock().unwrap();
        let slice = match kept.slices.get(needs) {
            Some(slice) => slice.clone(),
            None => {
                kept.make_room(self.most);
                kept.slices.entry(needs.clone()).or_default().clone()
            }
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
    fn make_room(&mut self, most: usize) {
        if self.slices.len() < most {
            return;
        }

        // one that is being built can't be told to end yet
        let built = self.slices.iter().filter(|(_, slice)| slice.built.initialized());
        let oldest = built.min_by_key(|(_, slice)| slice.last_use.load(Ordering::Relaxed));
        let Some(needs) = oldest.map(|(needs, _)| needs.clone()) else { return };
        let ending = self.slices.remove(&needs).and_then(|slice| slice.built.get().map(|built| built.engine.ending()));
        self.left.retain(|(_, ending)| ending.is_needed());
        self.left.extend(ending.map(|ending| (needs, ending)));
    }
}
