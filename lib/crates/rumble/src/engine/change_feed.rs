//! Follows writes made outside rumble (other services, migrations, psql)
//! through Postgres logical decoding, and announces them like rumble's own.
//!
//! The feed keeps a logical replication slot (plugin `test_decoding`, which
//! ships with Postgres) and reads what it collected every interval. Postgres
//! needs `wal_level = logical`. Every instance may run the feed: one reads
//! the slot at a time, and what it reads reaches the others through the
//! pubsub. A slot holds back WAL until it is read, so drop it
//! (`select pg_drop_replication_slot('rumble_changes')`) when you turn the
//! feed off for good.

mod test_decoding;

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value as Json;
use toasty_core::stmt::Type;
use tracing::Instrument;

use self::test_decoding::{Line, Tuple, parse_line};
use crate::engine::meta::ScalarKind;
use crate::engine::pubsub::{Change, key_text, merge};
use crate::engine::retry::Retry;
use crate::engine::shared::Shared;
use crate::engine::sql_bridge::split_table_name;
use crate::engine::text_rows;
use crate::engine::{Error, ErrorReport, Runtime, telemetry};

/// Where the feed reads from and how often.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct ChangeFeed {
    /// The replication slot, created when missing (default `rumble_changes`).
    pub slot: String,

    /// The time between reads (default 500 ms, at least 10 ms).
    #[cfg_attr(
        feature = "typescript",
        serde(rename = "intervalMs", with = "crate::engine::millis"),
        tsify(type = "number")
    )]
    pub interval: Duration,

    /// The schema of the tables (default: the connection's current schema).
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub schema: Option<String>,
}

impl Default for ChangeFeed {
    fn default() -> Self {
        Self { slot: "rumble_changes".into(), interval: Duration::from_millis(500), schema: None }
    }
}

const SHORTEST_INTERVAL: Duration = Duration::from_millis(10);

/// Reads what the slot collected. The slot moves on even when the answer turns
/// out to be too large, so a long line, and every line of a large write, comes
/// without its rows (`table public.posts: UPDATE:`): any row may have changed.
const READ: &str = "
    with changes as materialized (
        select left(data, 4001) as line from pg_logical_slot_get_changes(
            $1, null, null, 'skip-empty-xacts', '1', 'include-xids', '0')
    ), size as (select count(*) as lines from changes)
    select coalesce(jsonb_agg(distinct case
        when length(line) > 4000 or lines > 10000 then substring(line from '^table .+?: [A-Z]+:')
        else line end), '[]')::text
    from changes, size where line like 'table %'";

/// Moves the slot past what it has collected, without decoding it.
const SKIP: &str = "select pg_replication_slot_advance($1, pg_current_wal_lsn())::text";

/// A table's model and primary key columns.
struct Table {
    model: String,
    keys: Vec<String>,

    /// The keys here read as the engine has them. Postgres writes a time
    /// differently, and bytes; every row may have changed then.
    legible: bool,
}

/// See [`Builder::other_tables`](crate::engine::Builder::other_tables).
pub(crate) type OtherTables = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

struct Feed {
    config: ChangeFeed,
    others: Option<OtherTables>,

    /// By schema (none: the connection's) and table.
    tables: HashMap<(Option<String>, String), Table>,
}

impl Feed {
    fn new(shared: &Shared, config: ChangeFeed, others: Option<OtherTables>) -> Self {
        let schema = shared.db.schema();
        let tables = shared
            .meta
            .models()
            .map(|m| {
                let keys = m
                    .primary_key
                    .iter()
                    // one column, also when it is a newtype or an enum
                    .filter_map(|i| schema.mapping_for(m.id).fields[*i].columns().next())
                    .map(|(column, _)| schema.db.column(column).name.clone())
                    .collect();

                let (in_schema, name) = split_table_name(&schema.table_for(m.id).name);
                let legible = m.key_columns().all(|c| c.kind != ScalarKind::DateTime && c.ty != Type::Bytes);
                let table = Table { model: m.name.clone(), keys, legible };
                ((in_schema.map(str::to_string), name.to_string()), table)
            })
            .collect();

        Self { config, others, tables }
    }

    /// Reads the slot until the engine is gone, or someone drops the slot.
    async fn run(self, shared: Weak<Shared>, runtime: Runtime, mut retry: Retry) {
        let interval = self.config.interval.max(SHORTEST_INTERVAL);
        let mut schema = None;
        loop {
            let Some(engine) = shared.upgrade() else { return };
            let wait = match self.follow(&engine, &mut schema).await {
                Ok(()) => {
                    // the slot moved past the changes of a failed read
                    if retry.succeeded() {
                        engine.meta.models().for_each(|m| engine.pubsub.publish(Change::any(&m.name)));
                    }

                    interval
                }
                // another instance reads the slot right now
                Err(e) if e.message().contains("is active for PID") => interval,
                // dropped on purpose: don't hold back WAL with a new one
                Err(e) if schema.is_some() && e.message().contains("does not exist") => {
                    retry.failed(&reported(format!("{}; stopped", e.message())));
                    return;
                }
                Err(e) => {
                    self.skip(&engine).await;
                    retry.failed(&reported(e.message())).max(interval)
                }
            };

            drop(engine);
            runtime.sleep(wait).await;
        }
    }

    /// Announces what the slot collected; the first time it finds the slot
    /// and the `schema` to follow.
    async fn follow(&self, shared: &Shared, schema: &mut Option<String>) -> Result<(), Error> {
        let schema = match schema {
            Some(schema) => schema,
            None => {
                self.ensure_slot(shared).await?;
                schema.insert(self.schema(shared).await?)
            }
        };

        let span = telemetry::span!(
            parent: None,
            "rumble.change_feed.read",
            rumble.instance = shared.instance.as_str(),
            rumble.change_feed.changes = tracing::field::Empty,
        );

        let lines = self.read(shared).instrument(span.clone()).await?;
        let changes = self.changes(schema, &lines);
        span.record("rumble.change_feed.changes", changes.len());
        changes.into_iter().for_each(|change| shared.pubsub.publish(change));
        Ok(())
    }

    /// Creates the slot if missing.
    async fn ensure_slot(&self, shared: &Shared) -> Result<(), Error> {
        let slot = &self.config.slot;
        let count = "select count(*)::text from pg_replication_slots where slot_name = $1";
        if text_rows::one_for(&mut *shared.executor().await?, count, slot).await? != "0" {
            return Ok(());
        }

        let create = "select pg_create_logical_replication_slot($1, 'test_decoding')::text";
        match text_rows::one_for(&mut *shared.executor().await?, create, slot).await {
            // another instance was faster
            Err(e) if e.message().contains("already exists") => Ok(()),
            created => created.map(drop),
        }
    }

    async fn schema(&self, shared: &Shared) -> Result<String, Error> {
        match &self.config.schema {
            Some(schema) => Ok(schema.clone()),
            None => {
                text_rows::one_for(
                    &mut *shared.executor().await?,
                    "select current_schema()::text where $1::text is not null",
                    "",
                )
                .await
            }
        }
    }

    async fn read(&self, shared: &Shared) -> Result<Vec<String>, Error> {
        let json = text_rows::one_for(&mut *shared.executor().await?, READ, &self.config.slot).await?;
        serde_json::from_str(&json).map_err(|e| Error::new(e.to_string()))
    }

    /// Leaves out what could not be read. Postgres may never be able to decode
    /// it ("could not map filenumber"), and the slot holds back WAL until then.
    async fn skip(&self, shared: &Shared) {
        let skip = async { text_rows::one_for(&mut *shared.executor().await?, SKIP, &self.config.slot).await };
        if let Err(e) = skip.await {
            tracing::debug!(error = %e, "the change feed's slot stays where it is");
        }
    }

    /// The changes of decoded lines, for tables of known models.
    fn changes(&self, schema: &str, lines: &[String]) -> Vec<Change> {
        let lines = lines.iter().filter_map(|line| parse_line(line));
        merge(lines.flat_map(|line| {
            let change = |(s, name): &(&str, &str)| match self.table(schema, s, name) {
                Some(table) => Some(table.change(&line)),
                None => self.others.as_ref().and_then(|others| others(s, name)).map(Change::any),
            };

            line.tables.iter().filter_map(change).collect::<Vec<_>>()
        }))
    }

    /// A table that has a model. Those without a schema are in the
    /// connection's, `current`.
    fn table(&self, current: &str, schema: &str, table: &str) -> Option<&Table> {
        let named = self.tables.get(&(Some(schema.to_owned()), table.to_owned()));
        named.or_else(|| self.tables.get(&(None, table.to_owned())).filter(|_| schema == current))
    }
}

impl Table {
    fn change(&self, line: &Line<'_>) -> Change {
        let keys = || line.rows.iter().map(|row| self.key(row)).collect::<Option<Vec<_>>>();
        let keys = if self.legible { keys() } else { None };
        Change { model: self.model.clone(), rows: line.kind.zip(keys) }
    }

    fn key(&self, row: &Tuple<'_>) -> Option<String> {
        let value = |key: &String| Some(Json::from(row.iter().find(|(name, _)| name == key)?.1.as_str()));
        Some(key_text(&self.keys.iter().map(value).collect::<Option<Vec<_>>>()?))
    }
}

/// The feed's error as the host sees it, among those of requests.
fn reported(message: impl std::fmt::Display) -> Error {
    Error::new(format!("change feed: {message}"))
}

/// Follows the slot in the background.
pub(crate) fn start(
    shared: &Arc<Shared>,
    config: ChangeFeed,
    others: Option<OtherTables>,
    report: Option<ErrorReport>,
) {
    let feed = Feed::new(shared, config, others);
    let retry = Retry::new("change feed", report);
    shared.runtime.spawn(feed.run(Arc::downgrade(shared), shared.runtime.clone(), retry));
}
