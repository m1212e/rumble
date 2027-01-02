//! Changes, and the messages that carry them between instances.

use serde_json::Value as Json;

/// What a write did to its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Insert,
    Update,
    Delete,
}

impl ChangeKind {
    const ALL: [Self; 3] = [Self::Insert, Self::Update, Self::Delete];

    /// `insert`, `update` or `delete`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// A change to rows of a model.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub model: String,

    /// The written rows' primary keys (see [`key_text`]); `None`: any row.
    pub rows: Option<(ChangeKind, Vec<String>)>,
}

/// Packs announcements into as few messages as fit the limit, for a
/// broker: `<instance>:<change>\n<change>…`. Changes of the same model and
/// kind merge their keys; a change without keys takes in every other change
/// of its model. [`crate::engine::Engine::notify`] takes a message's part after the
/// instance.
pub fn pack(instance: &str, changes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for change in merge(changes.into_iter().map(|c| Change::decode(&c))).iter().map(Change::encode) {
        match out.last_mut() {
            Some(last) if last.len() + 1 + change.len() <= MAX_MESSAGE => {
                last.push('\n');
                last.push_str(&change);
            }
            _ => out.push(format!("{}:{change}", sender(instance))),
        }
    }

    out
}

/// An instance's id as messages start with it: up to the first `:`, on one line.
pub(crate) fn sender(instance: &str) -> String {
    instance.replace('%', "%25").replace(':', "%3A").replace('\n', "%0A")
}

/// One change per model and kind, or one per model when its rows are unknown.
pub(crate) fn merge(changes: impl IntoIterator<Item = Change>) -> Vec<Change> {
    let mut merged = Vec::new();
    changes.into_iter().for_each(|change| merge_into(&mut merged, change));
    merged
}

fn merge_into(merged: &mut Vec<Change>, change: Change) {
    // too long a list would lose its ids
    if change.stopped_webhooks().is_some() {
        merged.push(change);
        return;
    }

    let same_model = |c: &Change| c.model == change.model;
    if merged.iter().any(|c| same_model(c) && c.rows.is_none()) {
        return;
    }

    let Some((kind, keys)) = change.rows else {
        merged.retain(|c| !same_model(c));
        merged.push(change);
        return;
    };

    match merged.iter_mut().find(|c| same_model(c) && c.rows.as_ref().is_some_and(|(k, _)| *k == kind)) {
        Some(Change { rows: Some((_, held)), .. }) => {
            for key in keys {
                if !held.contains(&key) {
                    held.push(key);
                }
            }
        }
        _ => merged.push(Change { model: change.model, rows: Some((kind, keys)) }),
    }
}

/// The changes of a message [`pack`] made, without its instance.
pub fn unpack(message: &str) -> impl Iterator<Item = Change> + '_ {
    message.split('\n').filter(|c| !c.is_empty()).map(Change::decode)
}

/// Stands for a table in the message that stops webhook subscriptions. No table
/// is called so, as names have no `:` here.
const WEBHOOKS: &str = "rumble:webhooks";

/// Stands for a table as well, in the message that tables made at runtime
/// changed.
const RUNTIME_TABLES: &str = "rumble:tables";

/// Longest message the backends carry (Postgres `NOTIFY` allows 8000
/// bytes); a change with more keys goes out without them.
const MAX_MESSAGE: usize = 7000;

impl Change {
    /// Any row of `model`.
    pub fn any(model: impl Into<String>) -> Self {
        Self { model: model.into(), rows: None }
    }

    /// Not a change of rows: tells every instance to stop a webhook
    /// subscription.
    pub(crate) fn stopped_webhook(id: &str) -> Self {
        Self { model: WEBHOOKS.into(), rows: Some((ChangeKind::Delete, vec![id.to_owned()])) }
    }

    /// The ids of a [`stopped_webhook`](Self::stopped_webhook).
    pub(crate) fn stopped_webhooks(&self) -> Option<&[String]> {
        (self.model == WEBHOOKS).then(|| self.rows.as_ref().map_or(&[][..], |(_, ids)| ids))
    }

    /// Not a change of rows either: tells every instance that these tables made at
    /// runtime are others now, or with `None` that any may be.
    pub(crate) fn runtime_tables(names: Option<Vec<String>>) -> Self {
        Self { model: RUNTIME_TABLES.into(), rows: names.map(|names| (ChangeKind::Update, names)) }
    }

    pub(crate) fn is_of_runtime_tables(&self) -> bool {
        self.model == RUNTIME_TABLES
    }

    /// The message carried between instances: `post`, or
    /// `post;update;["p1","p2"]`.
    pub fn encode(&self) -> String {
        let Some((kind, keys)) = &self.rows else { return self.model.clone() };
        let message = format!("{};{};{}", self.model, kind.name(), Json::from(keys.clone()));
        if message.len() > MAX_MESSAGE {
            return self.model.clone();
        }

        message
    }

    pub fn decode(message: &str) -> Self {
        let mut parts = message.splitn(3, ';');
        let model = parts.next().unwrap_or_default().to_owned();
        let Some(kind) = parts.next().and_then(ChangeKind::from_name) else { return Self::any(model) };

        match parts.next().and_then(|k| serde_json::from_str::<Vec<String>>(k).ok()) {
            Some(keys) => Self { model, rows: Some((kind, keys)) },
            None => Self::any(model),
        }
    }
}

/// A primary key as changes name it: the value's text (`"p1"`, `"42"`),
/// a JSON array of them for composite keys.
pub fn key_text(values: &[Json]) -> String {
    fn one(v: &Json) -> String {
        match v {
            Json::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    match values {
        [single] => one(single),
        many => Json::from(many.iter().map(one).collect::<Vec<_>>()).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(model: &str, kind: ChangeKind, keys: &[&str]) -> Change {
        Change { model: model.into(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
    }

    #[test]
    fn packs_changes() {
        let changes = [
            "posts;update;[\"p1\"]",
            "posts;update;[\"p2\",\"p1\"]",
            "users",
            "users;update;[\"u1\"]",
            "posts;delete;[\"p3\"]",
        ];

        let messages = pack("i", changes.map(String::from));
        assert_eq!(messages, ["i:posts;update;[\"p1\",\"p2\"]\nusers\nposts;delete;[\"p3\"]"]);

        let back: Vec<Change> = unpack(messages[0].split_once(':').unwrap().1).collect();
        assert_eq!(back.len(), 3);

        // large batches split at the message limit
        let many = (0..2000).map(|i| format!("m{i}"));
        let messages = pack("i", many);
        assert!(messages.len() > 1 && messages.iter().all(|m| m.len() <= 7000));
        assert_eq!(messages.iter().map(|m| unpack(m.split_once(':').unwrap().1).count()).sum::<usize>(), 2000);
    }

    #[test]
    fn change_messages() {
        let c = change("posts", ChangeKind::Update, &["p1", "[\"a\",\"1\"]"]);
        assert_eq!(Change::decode(&c.encode()), c);
        assert_eq!(Change::decode("posts"), Change::any("posts"));

        let many = Change { model: "posts".into(), rows: Some((ChangeKind::Delete, vec!["x".repeat(100); 100])) };
        assert_eq!(many.encode(), "posts", "too long for NOTIFY: any row");
    }
}
