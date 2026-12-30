//! Reads and writes of rows as JSON, which is easy to write down and compare.

#![allow(dead_code)]

use rumble::engine::loader::{Assignments, Delete, Insert, ListArgs, Matches, Row, Update};
use rumble::engine::{Error, Session};
use serde_json::{Map, Value as Json};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

type JsonRow = Map<String, Json>;

pub trait JsonRows {
    async fn find(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<Json>, Error>;
    async fn insert(&self, model: ModelId, rows: &[JsonRow], action: &str) -> Result<Vec<Json>, Error>;
    async fn update(&self, model: ModelId, filter: Expr, set: &JsonRow, action: &str) -> Result<Vec<Json>, Error>;
    async fn delete(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<Json>, Error>;
}

impl JsonRows for Session {
    async fn find(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<Json>, Error> {
        to_json(self, &self.find_rows(model, args, action).await?)
    }

    async fn insert(&self, model: ModelId, rows: &[JsonRow], action: &str) -> Result<Vec<Json>, Error> {
        let rows = rows.iter().map(|row| assignments(self, model, row)).collect::<Result<_, _>>()?;
        to_json(self, &self.insert_rows(model, Insert { rows, ..Default::default() }, action).await?)
    }

    async fn update(&self, model: ModelId, filter: Expr, set: &JsonRow, action: &str) -> Result<Vec<Json>, Error> {
        let rows = ListArgs { filter: Some(filter), ..Default::default() };
        let set = assignments(self, model, set)?;
        let update = Update { rows, set, defaults: vec![], action, matches: Matches::Any, accept: None };
        to_json(self, &self.update_rows(model, update).await?)
    }

    async fn delete(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<Json>, Error> {
        let rows = ListArgs { filter: Some(filter), ..Default::default() };
        to_json(self, &self.delete_rows(model, Delete { rows, action, matches: Matches::Any, accept: None }).await?)
    }
}

fn to_json(session: &Session, rows: &[impl std::borrow::Borrow<Row>]) -> Result<Vec<Json>, Error> {
    rows.iter().map(|row| row.borrow().to_json(session.meta())).collect()
}

/// The fields a JSON row sets, by field index.
fn assignments(session: &Session, model: ModelId, row: &JsonRow) -> Result<Assignments, Error> {
    let m = session.meta().model(model);

    row.iter()
        .map(|(name, value)| {
            let c = m.column(name).ok_or_else(|| Error::new(format!("unknown column `{name}` on `{}`", m.name)))?;
            Ok((c.index, Expr::Value(c.from_json(session.meta(), value)?)))
        })
        .collect()
}
