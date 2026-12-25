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

use serde::{Deserialize, Serialize};
use toasty_core::schema::mapping;
use toasty_core::stmt::{Type, Value};

use crate::Error;
use crate::pubsub::{Change, ChangeKind};
use crate::session::Inner;

pub(crate) type Report = Arc<dyn Fn(&Error) + Send + Sync>;

/// Where the feed reads from and how often.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
pub struct ChangeFeed {
    /// The replication slot, created when missing (default `rumble_changes`).
    pub slot: String,

    /// Milliseconds between reads (default 500).
    pub interval_ms: f64,

    /// The schema of the tables (default: the connection's current schema).
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub schema: Option<String>,
}

impl Default for ChangeFeed {
    fn default() -> Self {
        Self { slot: "rumble_changes".into(), interval_ms: 500.0, schema: None }
    }
}

/// A table's model and primary key columns.
struct Table {
    model: String,
    keys: Vec<String>,
}

pub(crate) struct Feed {
    config: ChangeFeed,

    /// By schema (none: the connection's) and table.
    tables: HashMap<(Option<String>, String), Table>,

    sleep: crate::webhook::Sleep,
    report: Option<Report>,
}

impl Feed {
    pub fn new(inner: &Inner, config: ChangeFeed, sleep: crate::webhook::Sleep, report: Option<Report>) -> Self {
        let schema = inner.db.schema();
        let tables = inner
            .meta
            .models()
            .map(|m| {
                let keys = m
                    .primary_key
                    .iter()
                    .filter_map(|i| match &schema.mapping_for(m.id).fields[*i] {
                        mapping::Field::Primitive(p) => Some(schema.db.column(p.column).name.clone()),
                        _ => None,
                    })
                    .collect();

                let (in_schema, table) = crate::sql_bridge::split_table_name(&schema.table_for(m.id).name);
                ((in_schema.map(str::to_string), table.to_string()), Table { model: m.name.clone(), keys })
            })
            .collect();

        Self { config, tables, sleep, report }
    }

    /// Reads the slot until the engine is gone.
    pub async fn run(self, inner: Weak<Inner>) {
        let report = |_: &Inner, e: Error| {
            tracing::error!(error = %e, "change feed failed");

            if let Some(report) = &self.report {
                report(&Error::new(format!("change feed: {}", e.message())));
            }
        };

        let interval = Duration::from_secs_f64(self.config.interval_ms.max(10.0) / 1000.0);
        let mut schema = None;
        loop {
            let Some(engine) = inner.upgrade() else { return };
            if schema.is_none() {
                match self.ensure_slot(&engine).await {
                    Ok(s) => schema = Some(s),
                    Err(e) => {
                        // e.g. wal_level is not logical: say so once and stop
                        report(&engine, e);
                        return;
                    }
                }
            }

            let span = crate::telemetry::span!(
                parent: None,
                "rumble.change_feed.read",
                rumble.instance = engine.instance.as_str(),
                rumble.change_feed.changes = tracing::field::Empty,
            );

            match tracing::Instrument::instrument(self.read(&engine), span.clone()).await {
                Ok(lines) => {
                    let changes = self.changes(schema.as_deref().unwrap_or_default(), &lines);
                    span.record("rumble.change_feed.changes", changes.len());

                    for change in changes {
                        engine.pubsub.publish(change);
                    }
                }
                // another instance reads the slot right now
                Err(e) if e.message().contains("is active for PID") => {}
                // dropped on purpose: don't hold back WAL with a new one
                Err(e) if e.message().contains("does not exist") => {
                    report(&engine, Error::new(format!("{}; stopped", e.message())));
                    return;
                }
                Err(e) => report(&engine, e),
            }

            drop(engine);
            (self.sleep)(interval).await;
        }
    }

    /// Creates the slot if missing; the schema to follow.
    async fn ensure_slot(&self, inner: &Inner) -> Result<String, Error> {
        let exists =
            text(inner, "select count(*)::text from pg_replication_slots where slot_name = $1", &self.config.slot)
                .await?;

        if exists == "0" {
            text(inner, "select pg_create_logical_replication_slot($1, 'test_decoding')::text", &self.config.slot)
                .await?;
        }

        match &self.config.schema {
            Some(schema) => Ok(schema.clone()),
            None => text(inner, "select current_schema()::text where $1::text is not null", "").await,
        }
    }

    async fn read(&self, inner: &Inner) -> Result<Vec<String>, Error> {
        let json = text(
            inner,
            "select coalesce(jsonb_agg(data), '[]')::text from pg_logical_slot_get_changes($1, null, null, 'skip-empty-xacts', '1', 'include-xids', '0')",
            &self.config.slot,
        )
        .await?;

        serde_json::from_str(&json).map_err(|e| Error::new(e.to_string()))
    }

    /// The changes of decoded lines, for tables of known models.
    fn changes(&self, schema: &str, lines: &[String]) -> Vec<Change> {
        let changes = lines.iter().filter_map(|line| {
            let ((s, table), kind, tuples) = parse_line(line)?;
            // tables without a schema are in the connection's
            let t = match self.tables.get(&(Some(s.to_string()), table.to_string())) {
                Some(t) => t,
                None if s == schema => self.tables.get(&(None, table.to_string()))?,
                None => return None,
            };

            let Some(kind) = kind else { return Some(Change::any(t.model.clone())) };
            let key = |tuple: Vec<(&str, String)>| -> Option<String> {
                let values: HashMap<&str, String> = tuple.into_iter().collect();
                let key: Option<Vec<serde_json::Value>> =
                    t.keys.iter().map(|k| values.get(k.as_str()).cloned().map(Into::into)).collect();

                key.map(|k| crate::pubsub::key_text(&k))
            };

            Some(match tuples.into_iter().map(key).collect::<Option<Vec<_>>>() {
                Some(keys) => Change { model: t.model.clone(), rows: Some((kind, keys)) },
                None => Change::any(t.model.clone()),
            })
        });

        // one change per model and kind
        let packed = crate::pubsub::pack("", changes.map(|c| c.encode()));
        packed.iter().flat_map(|m| crate::pubsub::unpack(&m[1..]).collect::<Vec<_>>()).collect()
    }
}

async fn text(inner: &Inner, sql: &str, param: &str) -> Result<String, Error> {
    let query = toasty::sql::query(sql.to_owned())
        .column_types([Type::String])
        .bind_typed(Value::String(param.to_owned()), toasty_core::schema::db::Type::Text);

    let mut db = inner.db.clone();
    let rows = query.exec(&mut db).await?;
    match rows.into_iter().next() {
        Some(Value::Record(r)) => match r.fields.into_iter().next() {
            Some(Value::String(s)) => Ok(s),
            other => Err(Error::new(format!("unexpected result {other:?}"))),
        },
        other => Err(Error::new(format!("unexpected result {other:?}"))),
    }
}

type Tuple<'a> = Vec<(&'a str, String)>;

/// `table public.posts: UPDATE: id[text]:'p1' title[text]:'x'` as the table,
/// the kind (`None`: truncate) and the rows' values (for deletes the old
/// key; for updates of the key the old key and the new row).
fn parse_line(line: &str) -> Option<((&str, &str), Option<ChangeKind>, Vec<Tuple<'_>>)> {
    let rest = line.strip_prefix("table ")?;
    let (name, rest) = rest.split_once(": ")?;
    let (schema, table) = name.rsplit_once('.')?;
    let table = (schema.trim_matches('"'), table.trim_matches('"'));
    let (op, tuple) = rest.split_once(':').unwrap_or((rest, ""));
    let kind = match op {
        "INSERT" => Some(ChangeKind::Insert),
        "UPDATE" => Some(ChangeKind::Update),
        "DELETE" => Some(ChangeKind::Delete),
        "TRUNCATE" => None,
        _ => return None,
    };

    // an update of the key prints `old-key: … new-tuple: …`: both rows changed
    let tuples = match tuple.trim_start().strip_prefix("old-key:").and_then(|t| t.split_once("new-tuple:")) {
        Some((old, new)) => vec![parse_tuple(old), parse_tuple(new)],
        None => vec![parse_tuple(tuple)],
    };

    Some((table, kind, tuples))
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
            Some(quoted) => {
                let mut value = String::new();
                let mut chars = quoted.char_indices().peekable();
                let mut end = quoted.len();
                while let Some((i, c)) = chars.next() {
                    if c == '\'' {
                        if chars.peek().map(|(_, c)| *c) == Some('\'') {
                            chars.next();
                            value.push('\'');
                            continue;
                        }

                        end = i + 1;
                        break;
                    }

                    value.push(c);
                }

                (Some(value), &quoted[end..])
            }
            None => {
                let end = s.find(' ').unwrap_or(s.len());
                let raw = &s[..end];
                (if raw == "null" { None } else { Some(raw.to_owned()) }, &s[end..])
            }
        };

        if let Some(value) = value {
            out.push((name, value));
        }

        s = rest;
    }
}

pub(crate) fn start(
    inner: &Arc<Inner>,
    config: ChangeFeed,
    spawn: &crate::webhook::Spawn,
    sleep: crate::webhook::Sleep,
    report: Option<Report>,
) {
    let feed = Feed::new(inner, config, sleep, report);
    spawn(Box::pin(feed.run(Arc::downgrade(inner))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decoded_lines() {
        let (table, kind, tuples) = parse_line(
            "table public.posts: UPDATE: id[text]:'it''s 1' title[character varying]:'a b' n[integer]:3 x[text]:null",
        )
        .unwrap();

        assert_eq!((table, kind), (("public", "posts"), Some(ChangeKind::Update)));
        assert_eq!(tuples[0], [("id", "it's 1".to_string()), ("title", "a b".into()), ("n", "3".into())]);

        let (_, kind, tuples) =
            parse_line("table public.posts: UPDATE: old-key: id[text]:'p1' new-tuple: id[text]:'p9' title[text]:'x'")
                .unwrap();

        assert_eq!(kind, Some(ChangeKind::Update));
        assert_eq!((tuples[0][0].1.as_str(), tuples[1][0].1.as_str()), ("p1", "p9"));

        let (_, kind, _) = parse_line("table public.posts: TRUNCATE: (no-flags)").unwrap();
        assert_eq!(kind, None);
        assert!(parse_line("BEGIN").is_none());
    }
}
