//! Loaded rows and their keys.

use std::collections::HashMap;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Value, ValueRecord};

use crate::engine::Error;
use crate::engine::filter;
use crate::engine::meta::{Meta, ModelMeta};

/// A loaded row with the relations its selection asked for.
#[derive(Debug, Clone)]
pub struct Row {
    pub model: ModelId,

    /// By Toasty field index; relation fields are `Null`.
    pub values: Vec<Value>,

    /// By field index: the caller may not see this column on this row.
    pub hidden: Option<Vec<bool>>,

    /// Loaded relations by response key (alias or field name).
    pub related: HashMap<String, Related>,
}

#[derive(Debug, Clone)]
pub enum Related {
    One(Option<Arc<Row>>),
    Many(Vec<Arc<Row>>),
}

impl Row {
    /// A row of `m` from the record Toasty returned for it.
    pub(super) fn from_record(m: &ModelMeta, record: Value) -> Result<Self, Error> {
        let Value::Record(record) = record else {
            return Err(Error::new(format!("expected a record, got {record:?}")));
        };

        let mut values: Vec<Value> = record.fields.into_iter().collect();
        values.resize(m.field_count, Value::Null);
        Ok(Self { model: m.id, values, hidden: None, related: HashMap::new() })
    }

    pub fn is_hidden(&self, index: usize) -> bool {
        self.hidden.as_ref().is_some_and(|h| h[index])
    }

    pub fn key(&self, fields: &[usize]) -> Vec<Value> {
        fields.iter().map(|f| self.values[*f].clone()).collect()
    }

    /// The key as a hashable string.
    pub fn hkey(&self, fields: &[usize]) -> String {
        hkey(&self.key(fields))
    }

    /// The row as a JSON object of its visible columns, the way the API shows
    /// them; hidden columns are left out.
    pub fn to_json(&self, meta: &Meta) -> Result<serde_json::Value, Error> {
        let m = meta.model(self.model);
        let mut out = serde_json::Map::new();
        for c in &m.columns {
            if self.is_hidden(c.index) {
                continue;
            }

            out.insert(c.name.clone(), c.to_json(meta, &self.values[c.index])?);
        }

        Ok(serde_json::Value::Object(out))
    }
}

/// A key as changes name it (see [`crate::engine::pubsub::key_text`]).
pub fn key_text(values: &[Value]) -> String {
    crate::engine::pubsub::key_text(&values.iter().map(crate::engine::value::key_to_json).collect::<Vec<_>>())
}

/// The key as a hashable string, as Toasty values are not `Hash`. Integers
/// are equal whatever their width: a relation may join an `integer` with a
/// `bigint` column. A newtype is equal to what is in it.
pub fn hkey(values: &[Value]) -> String {
    let texts = values.iter().map(|v| match (crate::engine::value::integer(v), v) {
        (Some(n), _) => n.to_string(),
        (None, Value::Record(newtype)) if newtype.fields.len() == 1 => hkey(&newtype.fields),
        (None, v) => format!("{v:?}"),
    });

    texts.collect::<Vec<_>>().join(",")
}

/// The values of a key that [`key_text`] wrote.
pub(crate) fn parse_key(meta: &Meta, m: &ModelMeta, key: &str) -> Option<Vec<Value>> {
    let parts: Vec<String> =
        if m.primary_key.len() == 1 { vec![key.to_owned()] } else { serde_json::from_str(key).ok()? };

    if parts.len() != m.primary_key.len() {
        return None;
    }

    m.key_columns()
        .zip(parts)
        .map(|(c, part)| {
            let text = serde_json::Value::String(part.clone());
            c.from_json(meta, &text).ok().or_else(|| c.from_json(meta, &serde_json::from_str(&part).ok()?).ok())
        })
        .collect()
}

/// A filter matching the rows whose `fields` equal one of `keys`.
pub fn key_filter(model: ModelId, fields: &[usize], keys: Vec<Vec<Value>>) -> Expr {
    if let [field] = fields {
        let path = keys.first().map_or(Path::field(model, *field), |key| key_path(model, *field, &key[0]));
        let values = keys.into_iter().map(|mut k| inside(k.remove(0))).collect();
        return filter::in_list(path, values);
    }

    let Some(first) = keys.first() else { return filter::never() };
    let columns = fields.iter().zip(first).map(|(f, v)| key_path(model, *f, v).into_stmt()).collect();
    let records =
        keys.into_iter().map(|key| Value::Record(ValueRecord::from_vec(key.into_iter().map(inside).collect())));
    Expr::in_list(Expr::record_from_vec(columns), Expr::Value(Value::List(records.collect())))
}

/// `keys` in parts that one statement of Toasty takes: a statement has at most
/// 65,535 parameters, and Toasty compares composite keys one by one.
pub(super) fn key_chunks(keys: Vec<Vec<Value>>) -> Vec<Vec<Vec<Value>>> {
    let size = if keys.first().is_some_and(|key| key.len() > 1) { 250 } else { 10_000 };
    keys.chunks(size).map(<[_]>::to_vec).collect()
}

/// The path to the value inside of the newtypes (`struct UserId(String)`)
/// around `key`, of which Toasty makes records of one field.
fn key_path(model: ModelId, field: usize, mut key: &Value) -> Path {
    let mut path = Path::field(model, field);
    while let Value::Record(record) = key {
        path.projection.push(0);
        key = &record.fields[0];
    }

    path
}

/// The value inside of the newtypes around `key`.
fn inside(key: Value) -> Value {
    match key {
        Value::Record(record) => record.fields.into_iter().next().map_or(Value::Null, inside),
        key => key,
    }
}
