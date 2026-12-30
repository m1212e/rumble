//! What resolvers read and write with: `guarded.<table>` and transactions,
//! through the caller's abilities. `tools.ts` hands it to them by name.

mod options;

use std::borrow::Borrow;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Promise};
use rumble::engine::Error;
use rumble::engine::loader::{Delete, Insert, ListArgs, Matches, Row, Update};
use toasty_core::schema::app::ModelId;
use wasm_bindgen::prelude::*;

use crate::driver::sql_text::{Hole, TABLE_MARKER, cast_params, template};
use crate::errors::{err, rumble_err};
use crate::filters::Filter;
use crate::js;
use crate::setup::Shared;
use crate::transaction::{Slot, Transaction};
use crate::{driver, runtime};
use options::{Options, UpdateOptions};

/// A request, handed to custom resolvers to read and write through the
/// caller's abilities.
#[wasm_bindgen]
pub struct Session {
    pub(crate) session: Arc<rumble::engine::Session>,
    pub(crate) shared: Rc<Shared>,
}

fn model_id(s: &rumble::engine::Session, model: &str) -> Result<ModelId, JsValue> {
    Ok(s.meta().by_name(model).map_err(err)?.id)
}

#[wasm_bindgen]
impl Session {
    /// Whether an AI agent is calling: over MCP, or because `isAI` says so.
    #[wasm_bindgen(getter, js_name = isAI)]
    pub fn is_ai(&self) -> bool {
        self.session.is_ai()
    }

    /// Reads the matching rows the caller may read.
    #[wasm_bindgen(js_name = findMany)]
    pub fn find_many(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.find(table, options, None), Shared::rows)
    }

    /// Reads the first one; `undefined` when there is none.
    #[wasm_bindgen(js_name = findFirst)]
    pub fn find_first(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.find(table, options, Some(1)), Shared::first)
    }

    #[wasm_bindgen(js_name = findFirstOrThrow)]
    pub fn find_first_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        let name = table.to_owned();
        self.start(self.find(table, options, Some(1)), move |shared, rows| shared.first(some(rows, &name)?))
    }

    pub fn count(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.count_rows(table, options), |_, count| Ok(JsValue::from_f64(count as f64)))
    }

    /// Updates the matching rows the caller may update with `options.set`;
    /// resolves to them, or to their number with `returning: false`.
    pub fn update(&self, table: &str, options: &JsValue) -> Promise {
        if wants_count(options) {
            return self.start(self.count_updated(table, options), |_, count| Ok(JsValue::from_f64(count as f64)));
        }

        self.start(self.write_update(table, options, Matches::Any), Shared::rows)
    }

    /// Updates the one matching row; resolves to it. Fails when there is none or
    /// there are several.
    #[wasm_bindgen(js_name = updateOne)]
    pub fn update_one(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.write_update(table, options, Matches::One), Shared::first)
    }

    #[wasm_bindgen(js_name = updateOrThrow)]
    pub fn update_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.write_update(table, options, Matches::Some), Shared::rows)
    }

    /// Inserts a row or a list of rows; resolves to the same as the caller may
    /// read it.
    pub fn insert(&self, table: &str, values: &JsValue, options: &JsValue) -> Promise {
        let many = Array::is_array(values);
        let rows = if many { values.unchecked_ref::<Array>().clone() } else { Array::of1(values) };
        let finish = if many { Shared::rows } else { Shared::first };
        self.start(self.write_insert(table, &rows, options), finish)
    }

    /// Deletes the matching rows the caller may delete; resolves to them as
    /// they were, or to their number with `returning: false`.
    pub fn delete(&self, table: &str, options: &JsValue) -> Promise {
        if wants_count(options) {
            return self.start(self.count_deleted(table, options), |_, count| Ok(JsValue::from_f64(count as f64)));
        }

        self.start(self.write_delete(table, options, Matches::Any), Shared::rows)
    }

    /// Deletes the one matching row; resolves to it as it was. Fails when there
    /// is none or there are several.
    #[wasm_bindgen(js_name = deleteOne)]
    pub fn delete_one(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.write_delete(table, options, Matches::One), Shared::first)
    }

    #[wasm_bindgen(js_name = deleteOrThrow)]
    pub fn delete_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.write_delete(table, options, Matches::Some), Shared::rows)
    }

    /// The filter of the caller's ability on `model` for `action`.
    pub fn filter(&self, model: String, action: String) -> Promise {
        let s = self.session.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            s.keep_current().await.map_err(rumble_err)?;
            let ability = s.ability(id, &action).await.map_err(rumble_err)?;
            Ok(Filter::from(ability.filter.clone()).into())
        })
    }

    /// The caller's `action` ability on `model` as SQL for the host's own
    /// queries: the arguments of a template tag like Drizzle's `sql`. An
    /// `undefined` value stands for the host's table.
    #[wasm_bindgen(
        js_name = abilitySql,
        unchecked_return_type = "Promise<{ strings: string[]; values: unknown[] }>"
    )]
    pub fn ability_sql(&self, model: String, action: String) -> Promise {
        let s = self.session.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let (sql, params) = s.ability_sql(id, &action, TABLE_MARKER).await.map_err(rumble_err)?;
            let sql = format!("({})", cast_params(&sql, &params));
            let (strings, holes) = template(&sql);
            let strings: Array = strings.into_iter().map(JsValue::from).collect();
            let values = holes.into_iter().map(|hole| match hole {
                Hole::Table => Ok(JsValue::UNDEFINED),
                Hole::Param(index) => driver::param(&params[index].value),
            });

            let values: Array = values.collect::<Result<_, _>>().map_err(err)?;
            Ok(js::object(&[("strings", strings.into()), ("values", values.into())]).into())
        })
    }

    /// Room for one more transaction, to take before opening one to join and
    /// to free after its end.
    pub fn slot(&self) -> Promise {
        let s = self.session.clone();

        runtime::spawn(async move {
            s.keep_current().await.map_err(rumble_err)?;
            Ok(Slot::new(s.slot().await.map_err(rumble_err)?).into())
        })
    }

    /// Joins the transaction open on `client`, a node-postgres connection: the
    /// session's statements run there.
    pub fn join(&self, client: JsValue) -> Promise {
        let s = self.session.clone();
        let shared = self.shared.clone();
        let client = driver::Client::Connection(client.unchecked_into());

        runtime::spawn(async move {
            let tx = s.join(driver::JsDriver::new(client)).await.map_err(rumble_err)?;
            tx.limit_waits().await.map_err(rumble_err)?;
            Ok(Transaction::new(tx, shared).into())
        })
    }
}

/// Rows a read or write came back with.
struct Rows<R> {
    model: ModelId,
    rows: Vec<R>,
}

impl Shared {
    fn rows(&self, rows: Rows<impl Borrow<Row>>) -> Result<JsValue, JsValue> {
        self.tables.columns.rows(rows.model, rows.rows.iter().map(Borrow::borrow)).map(Into::into)
    }

    /// The first one, or `undefined`.
    fn first(&self, rows: Rows<impl Borrow<Row>>) -> Result<JsValue, JsValue> {
        Ok(self.tables.columns.rows(rows.model, rows.rows.first().map(Borrow::borrow))?.get(0))
    }
}

type Written = Rows<Arc<Row>>;

impl Session {
    /// Runs prepared `work` and hands its answer to JS through `finish`.
    /// Preparing it reads the arguments right away, as the caller may change
    /// them afterwards.
    fn start<T: 'static>(
        &self,
        work: Result<impl Future<Output = Result<T, JsValue>> + 'static, JsValue>,
        finish: impl FnOnce(&Shared, T) -> Result<JsValue, JsValue> + 'static,
    ) -> Promise {
        let shared = self.shared.clone();

        match work {
            Ok(work) => runtime::spawn(async move { finish(&shared, work.await?) }),
            Err(e) => Promise::reject(&e),
        }
    }

    fn find(
        &self,
        table: &str,
        options: &JsValue,
        limit: Option<i64>,
    ) -> Result<impl Future<Output = Result<Rows<Row>, JsValue>> + use<>, JsValue> {
        let options = self.read_options(table, options)?;
        let session = self.session.clone();

        Ok(async move {
            let args = ListArgs { limit: limit.or(options.limit), ..options.rows() };
            let rows = session.find_rows(options.model, args, &options.action).await.map_err(rumble_err)?;
            Ok(Rows { model: options.model, rows })
        })
    }

    fn count_rows(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<u64, JsValue>> + use<>, JsValue> {
        let options = self.read_options(table, options)?;
        let session = self.session.clone();
        Ok(async move { session.count_rows(options.model, options.rows(), &options.action).await.map_err(rumble_err) })
    }

    fn write_insert(
        &self,
        table: &str,
        rows: &Array,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let Options { model, action, .. } = self.insert_options(table, options)?;
        let columns = &self.shared.tables.columns;
        let rows = rows.iter().map(|row| columns.assignments(model, table, &row)).collect::<Result<Vec<_>, _>>()?;
        let defaults = rows
            .iter()
            .map(|row| self.defaults(model, |c| c.on_insert.as_ref(), row))
            .collect::<Result<Vec<_>, _>>()?;

        let session = self.session.clone();

        Ok(async move {
            let rows = session
                .insert_rows(model, Insert { rows, defaults, accept: None }, &action)
                .await
                .map_err(rumble_err)?;
            Ok(Rows { model, rows })
        })
    }

    fn write_update(
        &self,
        table: &str,
        options: &JsValue,
        matches: Matches,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let UpdateOptions { model, action, rows, set, defaults } = self.update_options(table, options)?;
        let session = self.session.clone();

        Ok(async move {
            let update = Update { rows, set, defaults, action: &action, matches, accept: None };
            let rows = session.update_rows(model, update).await.map_err(rumble_err)?;
            Ok(Rows { model, rows })
        })
    }

    fn count_updated(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<u64, JsValue>> + use<>, JsValue> {
        let UpdateOptions { model, action, rows, set, defaults } = self.update_options(table, options)?;
        let session = self.session.clone();

        Ok(async move {
            let update = Update { rows, set, defaults, action: &action, matches: Matches::Any, accept: None };
            session.update_count(model, update).await.map_err(rumble_err)
        })
    }

    fn write_delete(
        &self,
        table: &str,
        options: &JsValue,
        matches: Matches,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let options = self.write_options(table, options, "delete")?;
        let rows = options.written(table, "delete")?;
        let session = self.session.clone();

        Ok(async move {
            let delete = Delete { rows, action: &options.action, matches, accept: None };
            let rows = session.delete_rows(options.model, delete).await.map_err(rumble_err)?;
            Ok(Rows { model: options.model, rows })
        })
    }

    fn count_deleted(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<u64, JsValue>> + use<>, JsValue> {
        let options = self.write_options(table, options, "delete")?;
        let rows = options.written(table, "delete")?;
        let session = self.session.clone();

        Ok(async move {
            let delete = Delete { rows, action: &options.action, matches: Matches::Any, accept: None };
            session.delete_count(options.model, delete).await.map_err(rumble_err)
        })
    }
}

/// Whether a write is asked for `returning: false`.
fn wants_count(options: &JsValue) -> bool {
    js::get(options, "returning").is_ok_and(|returning| returning == JsValue::FALSE)
}

/// The rows read, or a `NOT_FOUND` error when there are none.
fn some<R>(rows: Rows<R>, table: &str) -> Result<Rows<R>, JsValue> {
    if !rows.rows.is_empty() {
        return Ok(rows);
    }

    Err(rumble_err(Error::no_row(table, "read")))
}
