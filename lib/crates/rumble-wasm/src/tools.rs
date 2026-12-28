//! What resolvers read and write with: `guarded.<table>` and transactions,
//! through the caller's abilities. `tools.ts` hands it to them by name.

use std::borrow::Borrow;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function, Promise};
use rumble_core::loader::{Assignments, Delete, Insert, ListArgs, Matches, Row, Update};
use rumble_core::{Error, ErrorCode};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;
use wasm_bindgen::prelude::*;

use crate::columns::Column;
use crate::driver::sql_text::{Hole, TABLE_MARKER, cast_params, template};
use crate::errors::{err, rumble_err, setup_error};
use crate::filters::Filter;
use crate::js::{self, Js};
use crate::setup::Shared;
use crate::{driver, runtime};

/// A request, handed to custom resolvers to read and write through the
/// caller's abilities.
#[wasm_bindgen]
pub struct Session {
    pub(crate) inner: Arc<rumble_core::Session>,
    pub(crate) shared: Rc<Shared>,
}

fn model_id(s: &rumble_core::Session, model: &str) -> Result<ModelId, JsValue> {
    Ok(s.meta().by_name(model).map_err(err)?.id)
}

/// The options of a read or write: `{ where, limit, offset, action }`.
struct Options {
    model: ModelId,
    filter: Option<Expr>,
    limit: Option<i64>,
    offset: Option<i64>,
    action: String,
}

impl Options {
    /// The rows a write goes to. `where` is required, so a forgotten one can't
    /// change every row; `Filter.always()` opts into that.
    fn written(&self, table: &str, write: &str) -> Result<ListArgs, JsValue> {
        if self.filter.is_none() {
            return Err(rumble_err(Error::bad_request(format!(
                "{write} on `{table}` needs `where` (`where: Filter.always()` for every row the caller may {write})"
            ))));
        }

        Ok(ListArgs { filter: self.filter.clone(), limit: self.limit, offset: self.offset, ..Default::default() })
    }
}

#[wasm_bindgen]
impl Session {
    /// Whether an AI agent is calling: over MCP, or because `isAI` says so.
    #[wasm_bindgen(getter, js_name = isAI)]
    pub fn is_ai(&self) -> bool {
        self.inner.is_ai()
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
        self.start(self.find(table, options, Some(1)), move |shared, rows| shared.first(some(rows, &name, "read")?))
    }

    pub fn count(&self, table: &str, options: &JsValue) -> Promise {
        self.start(self.count_rows(table, options), |_, count| Ok(JsValue::from_f64(count as f64)))
    }

    /// Updates the matching rows the caller may update with `options.set`;
    /// resolves to them.
    pub fn update(&self, table: &str, options: &JsValue) -> Promise {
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
        let name = table.to_owned();
        self.start(self.write_update(table, options, Matches::Any), move |shared, rows| {
            shared.rows(some(rows, &name, "update")?)
        })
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
    /// they were.
    pub fn delete(&self, table: &str, options: &JsValue) -> Promise {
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
        let name = table.to_owned();
        self.start(self.write_delete(table, options, Matches::Any), move |shared, rows| {
            shared.rows(some(rows, &name, "delete")?)
        })
    }

    /// The filter of the caller's ability on `model` for `action`.
    pub fn filter(&self, model: String, action: String) -> Promise {
        let s = self.inner.clone();

        runtime::spawn(async move {
            let id = model_id(&s, &model)?;
            let ability = s.ability(id, &action).await.map_err(rumble_err)?;
            Ok(Filter { expr: ability.filter.clone() }.into())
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
        let s = self.inner.clone();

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
        let s = self.inner.clone();
        runtime::spawn(async move { Ok(Slot { _inner: s.slot().await.map_err(rumble_err)? }.into()) })
    }

    /// Joins the transaction open on `client`, a node-postgres connection: the
    /// session's statements run there.
    pub fn join(&self, client: JsValue) -> Promise {
        let s = self.inner.clone();
        let shared = self.shared.clone();
        let client = driver::Client::Connection(client.unchecked_into());

        runtime::spawn(async move {
            let tx = s.join(driver::JsDriver::new(client)).await.map_err(rumble_err)?;
            Ok(Transaction { inner: Some(Rc::new(tx)), shared }.into())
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

    fn options(&self, table: &str, options: &JsValue, action: &str) -> Result<Options, JsValue> {
        let number = |name| {
            let value = js::get(options, name)?;
            if value.is_null() || value.is_undefined() {
                return Ok(None);
            }

            let number = value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64);
            number.map(Some).ok_or_else(|| {
                setup_error(format!("`{name}` on \"{table}\" is a number, got {}", js::json_text(&value)))
            })
        };

        Ok(Options {
            model: model_id(&self.inner, table)?,
            filter: self.shared.read_filter(table, js::get(options, "where")?)?.map(|f| f.expr),
            limit: number("limit")?,
            offset: number("offset")?,
            action: js::text(options, "action")?.unwrap_or_else(|| action.into()),
        })
    }

    fn find(
        &self,
        table: &str,
        options: &JsValue,
        limit: Option<i64>,
    ) -> Result<impl Future<Output = Result<Rows<Row>, JsValue>> + use<>, JsValue> {
        let options = self.options(table, options, "read")?;
        let session = self.inner.clone();

        Ok(async move {
            let args = ListArgs {
                filter: options.filter,
                limit: limit.or(options.limit),
                offset: options.offset,
                ..Default::default()
            };

            let rows = session.find_rows(options.model, args, &options.action).await.map_err(rumble_err)?;
            Ok(Rows { model: options.model, rows })
        })
    }

    fn count_rows(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<u64, JsValue>> + use<>, JsValue> {
        let Options { model, filter, .. } = self.options(table, options, "read")?;
        let session = self.inner.clone();
        Ok(async move { session.count(model, filter, None).await.map_err(rumble_err) })
    }

    fn write_insert(
        &self,
        table: &str,
        rows: &Array,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let Options { model, action, .. } = self.options(table, options, "create")?;
        let columns = &self.shared.tables.columns;
        let rows = rows.iter().map(|row| columns.assignments(model, table, &row)).collect::<Result<Vec<_>, _>>()?;
        let defaults = rows
            .iter()
            .map(|row| self.defaults(model, |c| c.on_insert.as_ref(), row))
            .collect::<Result<Vec<_>, _>>()?;

        let session = self.inner.clone();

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
        let set = js::get(options, "set")?;
        let options = self.options(table, options, "update")?;
        let model = options.model;
        let set = if set.is_null() || set.is_undefined() {
            vec![]
        } else {
            self.shared.tables.columns.assignments(model, table, &set)?
        };

        let rows = options.written(table, "update")?;
        let defaults = self.defaults(model, |c| c.on_update.as_ref(), &set)?;
        let session = self.inner.clone();

        Ok(async move {
            let update = Update { rows, set, defaults, action: &options.action, matches, accept: None };
            let rows = session.update_rows(model, update).await.map_err(rumble_err)?;
            Ok(Rows { model, rows })
        })
    }

    fn write_delete(
        &self,
        table: &str,
        options: &JsValue,
        matches: Matches,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let options = self.options(table, options, "delete")?;
        let rows = options.written(table, "delete")?;
        let session = self.inner.clone();

        Ok(async move {
            let delete = Delete { rows, action: &options.action, matches, accept: None };
            let rows = session.delete_rows(options.model, delete).await.map_err(rumble_err)?;
            Ok(Rows { model: options.model, rows })
        })
    }

    /// What the app fills in for the columns `row` leaves out. The caller needs
    /// no right to set them.
    fn defaults(
        &self,
        model: ModelId,
        on_write: impl Fn(&Column) -> Option<&Js<Function>>,
        row: &Assignments,
    ) -> Result<Assignments, JsValue> {
        let mut out = vec![];

        for column in self.shared.tables.columns.of(model) {
            let given = || row.iter().any(|(index, _)| *index == column.meta.index);
            let Some(make) = on_write(column).filter(|_| !given()) else { continue };
            let value = make.call0(&JsValue::UNDEFINED)?;

            // Drizzle's SQL
            if js::get(&value, "getSQL")?.is_function() {
                return Err(setup_error(format!(
                    "the default of \"{}\" is SQL, which `guarded` can't write: return a value",
                    column.meta.name
                )));
            }

            if !value.is_undefined() {
                out.push((column.meta.index, Expr::Value(column.value(&value)?)));
            }
        }

        Ok(out)
    }
}

/// The rows, or a `NOT_FOUND` error when there are none.
fn some<R>(rows: Rows<R>, table: &str, what: &str) -> Result<Rows<R>, JsValue> {
    if !rows.rows.is_empty() {
        return Ok(rows);
    }

    let error = Error::new(format!("No matching `{table}` row to {what}."));
    Err(rumble_err(error.with_code(ErrorCode::NotFound)))
}

/// See `Session.slot`.
#[wasm_bindgen]
pub struct Slot {
    _inner: rumble_core::Slot,
}

/// See `Transaction.quiet`.
#[wasm_bindgen]
pub struct Quiet {
    _inner: rumble_core::QuietTransaction,
}

/// A transaction the host opened, joined by the engine.
#[wasm_bindgen]
pub struct Transaction {
    inner: Option<Rc<rumble_core::Transaction>>,
    shared: Rc<Shared>,
}

#[wasm_bindgen]
impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> Result<Session, JsValue> {
        let tx = self.inner.as_ref().ok_or_else(|| err("the transaction is over"))?;
        Ok(Session { inner: tx.session().clone(), shared: self.shared.clone() })
    }

    /// Resolves once no guarded write runs in the transaction. None starts
    /// until the answer is freed, so a statement of the host's own in between
    /// is not taken back with a write that is refused.
    pub fn quiet(&self) -> Result<Promise, JsValue> {
        let tx = self.inner.as_ref().ok_or_else(|| err("the transaction is over"))?;
        let quiet = tx.quiet();
        Ok(runtime::spawn(async move { Ok(Quiet { _inner: quiet.await }.into()) }))
    }

    /// Before the host commits (`keep`) or rolls back: waits for a write that
    /// runs, and refuses further reads and writes. Rejects when the
    /// transaction can't be committed.
    pub fn close(&self, keep: bool) -> Promise {
        let tx = self.inner.clone();

        runtime::spawn(async move {
            if let Some(tx) = tx {
                tx.close(keep).await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }

    /// The host committed: announce the writes to query subscriptions.
    pub fn committed(&mut self) -> Promise {
        let tx = self.inner.take();

        runtime::spawn(async move {
            // closed before, so nothing else holds it
            if let Some(tx) = tx.and_then(Rc::into_inner) {
                tx.commit().await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }
}
