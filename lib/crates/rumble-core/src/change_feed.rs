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

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value as Json;
use toasty_core::stmt::Type;
use tracing::Instrument;

use crate::meta::ScalarKind;
use crate::pubsub::{Change, ChangeKind, key_text, merge};
use crate::retry::Retry;
use crate::shared::Shared;
use crate::sql_bridge::{self, split_table_name};
use crate::{Error, ErrorReport, Runtime, telemetry};

/// Where the feed reads from and how often.
#[derive(Debug, Clone)]
pub struct ChangeFeed {
    /// The replication slot, created when missing (default `rumble_changes`).
    pub slot: String,

    /// The time between reads (default 500 ms, at least 10 ms).
    pub interval: Duration,

    /// The schema of the tables (default: the connection's current schema).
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

struct Feed {
    config: ChangeFeed,

    /// By schema (none: the connection's) and table.
    tables: HashMap<(Option<String>, String), Table>,
}

impl Feed {
    fn new(shared: &Shared, config: ChangeFeed) -> Self {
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
                let mut columns = m.primary_key.iter().filter_map(|i| m.column_by_index(*i));
                let legible = columns.all(|c| c.kind != ScalarKind::DateTime && c.ty != Type::Bytes);
                let table = Table { model: m.name.clone(), keys, legible };
                ((in_schema.map(str::to_string), name.to_string()), table)
            })
            .collect();

        Self { config, tables }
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
        if sql_bridge::text(&mut *shared.executor().await?, count, slot).await? != "0" {
            return Ok(());
        }

        let create = "select pg_create_logical_replication_slot($1, 'test_decoding')::text";
        match sql_bridge::text(&mut *shared.executor().await?, create, slot).await {
            // another instance was faster
            Err(e) if e.message().contains("already exists") => Ok(()),
            created => created.map(drop),
        }
    }

    async fn schema(&self, shared: &Shared) -> Result<String, Error> {
        match &self.config.schema {
            Some(schema) => Ok(schema.clone()),
            None => {
                sql_bridge::text(
                    &mut *shared.executor().await?,
                    "select current_schema()::text where $1::text is not null",
                    "",
                )
                .await
            }
        }
    }

    async fn read(&self, shared: &Shared) -> Result<Vec<String>, Error> {
        let json = sql_bridge::text(&mut *shared.executor().await?, READ, &self.config.slot).await?;
        serde_json::from_str(&json).map_err(|e| Error::new(e.to_string()))
    }

    /// Leaves out what could not be read. Postgres may never be able to decode
    /// it ("could not map filenumber"), and the slot holds back WAL until then.
    async fn skip(&self, shared: &Shared) {
        let skip = async { sql_bridge::text(&mut *shared.executor().await?, SKIP, &self.config.slot).await };
        if let Err(e) = skip.await {
            tracing::debug!(error = %e, "the change feed's slot stays where it is");
        }
    }

    /// The changes of decoded lines, for tables of known models.
    fn changes(&self, schema: &str, lines: &[String]) -> Vec<Change> {
        let lines = lines.iter().filter_map(|line| parse_line(line));
        merge(lines.flat_map(|line| {
            let tables = line.tables.iter().filter_map(|(s, table)| self.table(schema, s, table));
            tables.map(|table| table.change(&line)).collect::<Vec<_>>()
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

type Tuple<'a> = Vec<(&'a str, String)>;

/// The feed's error as the host sees it, among those of requests.
fn reported(message: impl std::fmt::Display) -> Error {
    Error::new(format!("change feed: {message}"))
}

/// What one line of `test_decoding` says.
struct Line<'a> {
    /// Schema and name; only a truncate has several.
    tables: Vec<(&'a str, &'a str)>,

    /// `None`: truncate.
    kind: Option<ChangeKind>,

    /// The rows' values: for deletes the old key, for updates of the key the
    /// old key and the new row.
    rows: Vec<Tuple<'a>>,
}

/// Reads `table public.posts: UPDATE: id[text]:'p1' title[text]:'x'`, or
/// `table public.posts, public.tags: TRUNCATE: (no-flags)`.
fn parse_line(line: &str) -> Option<Line<'_>> {
    let (names, rest) = line.strip_prefix("table ")?.split_once(": ")?;
    let tables = names
        .split(", ")
        .map(|name| name.rsplit_once('.').map(|(schema, table)| (schema.trim_matches('"'), table.trim_matches('"'))))
        .collect::<Option<_>>()?;

    let (op, tuple) = rest.split_once(':').unwrap_or((rest, ""));
    let kind = match op {
        "INSERT" => Some(ChangeKind::Insert),
        "UPDATE" => Some(ChangeKind::Update),
        "DELETE" => Some(ChangeKind::Delete),
        "TRUNCATE" => None,
        _ => return None,
    };

    // an update of the key prints `old-key: … new-tuple: …`: both rows changed
    let rows = match tuple.trim_start().strip_prefix("old-key:").and_then(|t| t.split_once("new-tuple:")) {
        Some((old, new)) => vec![parse_tuple(old), parse_tuple(new)],
        None => vec![parse_tuple(tuple)],
    };

    Some(Line { tables, kind, rows })
}

/// `id[text]:'p1' n[integer]:3 note[text]:null` as names and value texts.
fn parse_tuple(mut s: &str) -> Tuple<'_> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start();

        let Some(open) = s.find('[') else { return out };
        let name = s[..open].trim_matches('"');
        let Some(close) = s[open..].find("]:") else { return out };
        s = &s[open + close + 2..];

        let (value, rest) = match s.strip_prefix('\'') {
            Some(quoted) => parse_quoted(quoted),
            None => {
                let (raw, rest) = s.split_at(s.find(' ').unwrap_or(s.len()));
                ((raw != "null").then(|| raw.to_owned()), rest)
            }
        };

        out.extend(value.map(|value| (name, value)));
        s = rest;
    }
}

/// The text up to the closing quote, `''` being a quote in it, and the rest.
fn parse_quoted(quoted: &str) -> (Option<String>, &str) {
    let mut value = String::new();
    let mut rest = quoted;
    while let Some((text, after)) = rest.split_once('\'') {
        value.push_str(text);

        let Some(more) = after.strip_prefix('\'') else { return (Some(value), after) };
        value.push('\'');
        rest = more;
    }

    (Some(value + rest), "")
}

/// Follows the slot in the background.
pub(crate) fn start(shared: &Arc<Shared>, config: ChangeFeed, report: Option<ErrorReport>) {
    let feed = Feed::new(shared, config);
    let retry = Retry::new("change feed", report);
    shared.runtime.spawn(feed.run(Arc::downgrade(shared), shared.runtime.clone(), retry));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decoded_lines() {
        let line = parse_line(
            "table public.posts: UPDATE: id[text]:'it''s 1' title[character varying]:'a b' n[integer]:3 x[text]:null",
        )
        .unwrap();

        assert_eq!((line.tables, line.kind), (vec![("public", "posts")], Some(ChangeKind::Update)));
        assert_eq!(line.rows[0], [("id", "it's 1".to_string()), ("title", "a b".into()), ("n", "3".into())]);

        let line =
            parse_line("table public.posts: UPDATE: old-key: id[text]:'p1' new-tuple: id[text]:'p9' title[text]:'x'")
                .unwrap();

        assert_eq!(line.kind, Some(ChangeKind::Update));
        assert_eq!((line.rows[0][0].1.as_str(), line.rows[1][0].1.as_str()), ("p1", "p9"));
        assert!(parse_line("BEGIN").is_none());
    }

    #[test]
    fn a_truncate_names_every_table() {
        let line = parse_line("table public.posts, other.\"Tags\": TRUNCATE: (no-flags)").unwrap();
        assert_eq!((line.tables, line.kind), (vec![("public", "posts"), ("other", "Tags")], None));
    }

    #[test]
    fn reads_quotes_in_values() {
        let read = |text| parse_quoted(text);
        assert_eq!(read("a' b"), (Some("a".into()), " b"));
        assert_eq!(read("''a''''b'"), (Some("'a''b".into()), ""));
        assert_eq!(read("cut off"), (Some("cut off".into()), ""));
    }
}
