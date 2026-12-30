//! Query subscriptions: run once, then again after each change that concerns
//! the result.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_graphql::SelectionField;
use async_graphql::dynamic::{FieldValue, ResolverContext, SubscriptionFieldFuture};
use futures_util::future::BoxFuture;
use futures_util::stream;
use toasty_core::schema::app::ModelId;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tracing::Instrument;

use super::watch::{Rows, Verdict, Watch, held};
use super::{gql_err, is_not_found, session};
use crate::engine::loader::Row;
use crate::engine::multiplex::{Parked, Paused, Resume};
use crate::engine::pubsub::Change;
use crate::engine::session::Session;
use crate::engine::telemetry;

/// What one run found.
pub(super) struct Answer<'a> {
    pub value: FieldValue<'a>,

    /// The rows in `value`.
    pub rows: Vec<Arc<Row>>,
}

/// Reads the root field.
pub(super) type Run<'a> = Arc<
    dyn Fn(Arc<Session>, SelectionField<'a>) -> BoxFuture<'a, Result<Answer<'a>, async_graphql::Error>>
        + Send
        + Sync
        + 'a,
>;

/// Asks whether one of the rows can enter a root list.
pub(super) type Ask<'a> =
    Arc<dyn Fn(Arc<Session>, SelectionField<'a>, Vec<String>) -> BoxFuture<'a, bool> + Send + Sync + 'a>;

/// What the root field reads.
pub(super) enum Root<'a> {
    List(Ask<'a>),

    /// The row with this key (see [`key_text`](crate::engine::loader::key_text)), or
    /// `None` when what the client sent may be the key of several.
    Row(Option<String>),
}

/// What a query subscription does next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// The first run, which waits for nothing.
    Run,

    /// Another run once a change concerns the result.
    WaitForChange,

    End,
}

/// What a change led to so far.
enum Judged {
    Skip,
    Run,

    /// The database decides: the change's rows went to the probes.
    Probe,
}

struct QuerySubscription<'a> {
    session: Arc<Session>,
    changes: Receiver<Arc<Change>>,
    next: Next,

    /// The number of the next result, over all executions.
    event_index: usize,

    /// Where it leaves how far it is, between two results.
    parked: Parked,

    /// The rows of the last result.
    held: Rows,

    /// What it reads, which tells the changes that concern it.
    watch: Watch,

    run: Run<'a>,

    /// Only a list has it.
    ask: Option<Ask<'a>>,
    field: SelectionField<'a>,
}

impl<'a> QuerySubscription<'a> {
    /// The next result; `None` when the subscription ends.
    async fn result(&mut self) -> Option<Result<FieldValue<'a>, async_graphql::Error>> {
        match self.next {
            Next::End => return None,
            Next::Run => self.next = Next::WaitForChange,
            Next::WaitForChange => {
                if !self.unpark() || !self.next_change().await {
                    return None;
                }

                if let Err(e) = self.session.renew().await {
                    // the caller lost its context: end with the reason
                    self.next = Next::End;
                    return Some(Err(gql_err(e)));
                }
            }
        }

        let span = telemetry::span!("graphql.subscribe.event", rumble.subscription.event_index = self.event_index);
        self.event_index += 1;

        self.session.as_of.store(self.session.shared.pubsub.next_run(), Ordering::SeqCst);

        let ran = (self.run)(self.session.clone(), self.field).instrument(span.clone()).await;
        // what is read from here on, custom fields read
        self.session.take_reads();

        match ran {
            Ok(Answer { value, rows }) => {
                self.held.clear();
                held(self.session.meta(), &rows, self.field, &mut self.held);
                self.park(false);
                Some(Ok(value))
            }
            Err(e) => {
                telemetry::fail(&span, &e.message);

                if self.watch.single.is_some() && is_not_found(&e) {
                    self.park(true);
                }

                Some(Err(e))
            }
        }
    }

    /// Leaves how far it is, for itself or for another execution.
    fn park(&mut self, is_missing: bool) {
        let unused = self.changes.resubscribe();
        let changes = std::mem::replace(&mut self.changes, unused);
        let paused = Paused { changes, held: std::mem::take(&mut self.held), is_missing };
        *self.parked.lock().unwrap() = Some(paused);
    }

    /// Goes on from where it was; `false` when another execution does.
    fn unpark(&mut self) -> bool {
        let Some(Paused { changes, held, .. }) = self.parked.lock().unwrap().take() else { return false };
        self.changes = changes;
        self.held = held;
        true
    }

    /// Waits for a change that concerns the result; `false` when the
    /// engine is gone. The changes arriving within the debounce window
    /// after the first one cause one run, and list probes for their rows
    /// go to Postgres as one query.
    async fn next_change(&mut self) -> bool {
        self.watch.used = self.session.take_reads();
        let mut used = HashSet::new();
        self.session.models_of_rules(|model| self.watch.minds_rules_of(&self.held, model), &mut used).await;
        self.watch.used.extend(used);

        let mut probes = Vec::new();
        loop {
            let first = match self.changes.recv().await {
                Ok(change) => self.judge(&change, &mut probes),
                Err(RecvError::Lagged(_)) => return true,
                Err(RecvError::Closed) => return false,
            };

            if matches!(first, Judged::Skip) {
                continue;
            }

            let gathered = self.gather(&mut probes).await;
            if matches!(first, Judged::Run) || gathered || self.enters(std::mem::take(&mut probes)).await {
                return true;
            }
        }
    }

    /// Whether one of these rows now enters the list.
    async fn enters(&self, rows: Vec<String>) -> bool {
        let Some(ask) = &self.ask else { return false };
        let entered = ask(self.session.clone(), self.field, rows).await;
        tracing::debug!(entered, "query subscription probed whether changed rows enter its list");
        entered
    }

    fn judge(&self, change: &Change, probes: &mut Vec<String>) -> Judged {
        // a table without a model
        let Ok(model) = self.session.meta().by_name(&change.model) else { return Judged::Skip };
        match self.watch.verdict(&self.held, change, model.id) {
            Verdict::Skip => Judged::Skip,
            Verdict::Run(reason) => {
                tracing::debug!(model = %change.model, reason, "query subscription runs again");
                Judged::Run
            }
            Verdict::Ask(keys) => {
                probes.extend(keys);
                Judged::Probe
            }
        }
    }

    /// Waits out the debounce window and takes in what arrived meanwhile;
    /// `true` when one of those changes needs a run.
    async fn gather(&mut self, probes: &mut Vec<String>) -> bool {
        if let Some(window) = self.session.shared.debounce {
            self.session.shared.runtime.sleep(window).await;
        }

        let mut run = false;
        loop {
            match self.changes.try_recv() {
                Ok(change) => run |= matches!(self.judge(&change, probes), Judged::Run),
                Err(TryRecvError::Lagged(_)) => run = true,
                Err(_) => return run,
            }
        }
    }
}

/// A query subscription: runs once, then again after each change that concerns
/// its result (see [`Watch`]).
pub(super) fn subscription<'a>(
    ctx: ResolverContext<'a>,
    model: ModelId,
    list_action: Option<&str>,
    root: Root<'a>,
    run: Run<'a>,
) -> SubscriptionFieldFuture<'a> {
    let list_action = list_action.map(str::to_owned);
    SubscriptionFieldFuture::new(async move {
        let session = session(&ctx)?.clone();
        let field = ctx.ctx.field();
        let mut watch = Watch::new(session.meta(), model, field);
        let ask = match root {
            Root::Row(key) => {
                watch.single = Some((model, key));
                None
            }
            Root::List(ask) => {
                watch.list = Some(model);
                Some(ask)
            }
        };

        let shared = &session.shared;
        let action = list_action.as_ref().unwrap_or(&shared.read_action);
        watch.note_filtered(|model| shared.filters_reads(model, action));

        let resume = ctx.ctx.data_opt::<Resume>();
        let parked = resume.map(|r| r.parked.clone()).unwrap_or_default();
        let goes_on = parked.lock().unwrap().is_some();

        let state = QuerySubscription {
            // one that goes on after an earlier execution had its result
            next: if goes_on { Next::WaitForChange } else { Next::Run },
            // subscribe before the first run so no change slips through
            changes: session.shared.pubsub.subscribe(),
            session,
            event_index: resume.map_or(0, |r| r.earlier),
            parked,
            held: Rows::new(),
            watch,
            run,
            ask,
            field,
        };

        Ok(stream::unfold(state, |mut state| async move { Some((state.result().await?, state)) }))
    })
}
