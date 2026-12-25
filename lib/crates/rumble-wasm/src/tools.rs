//! What resolvers read and write with: `guarded.<table>` and transactions,
//! through the caller's abilities. `tools.ts` hands it to them by name.

use std::borrow::Borrow;

use rumble::loader::{Assignments, Row};

use super::*;

/// A request, handed to custom resolvers to read and write through the
/// caller's abilities.
#[wasm_bindgen]
pub struct Session {
    pub(crate) inner: Arc<rumble::Session>,
    pub(crate) shared: Rc<Shared>,
}

fn model_id(s: &rumble::Session, model: &str) -> Result<ModelId, JsValue> {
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

#[wasm_bindgen]
impl Session {
    /// Reads the matching rows the caller may read.
    #[wasm_bindgen(js_name = findMany)]
    pub fn find_many(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.find(table, options, None)?;
            let shared = s.shared.clone();
            Ok(async move { shared.rows(rows.await?) })
        })
    }

    /// Reads the first one; `undefined` when there is none.
    #[wasm_bindgen(js_name = findFirst)]
    pub fn find_first(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.find(table, options, Some(1))?;
            let shared = s.shared.clone();
            Ok(async move { shared.first(rows.await?) })
        })
    }

    #[wasm_bindgen(js_name = findFirstOrThrow)]
    pub fn find_first_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.find(table, options, Some(1))?;
            let (shared, table) = (s.shared.clone(), table.to_owned());
            Ok(async move { shared.first(some(rows.await?, &table, "read")?) })
        })
    }

    pub fn count(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let Options { model, filter, .. } = s.options(table, options, "read")?;
            let session = s.inner.clone();

            Ok(async move {
                let n = session.count(model, filter, None).await.map_err(rumble_err)?;
                Ok(JsValue::from_f64(n as f64))
            })
        })
    }

    /// Updates the matching rows the caller may update with `options.set`;
    /// resolves to them.
    pub fn update(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.write_update(table, options)?;
            let shared = s.shared.clone();
            Ok(async move { shared.rows(rows.await?) })
        })
    }

    #[wasm_bindgen(js_name = updateOrThrow)]
    pub fn update_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.write_update(table, options)?;
            let (shared, table) = (s.shared.clone(), table.to_owned());
            Ok(async move { shared.rows(some(rows.await?, &table, "update")?) })
        })
    }

    /// Inserts a row or a list of rows; resolves to the same as the caller may
    /// read it.
    pub fn insert(&self, table: &str, values: &JsValue, options: &JsValue) -> Promise {
        self.start(|s| {
            let many = Array::is_array(values);
            let Options { model, action, .. } = s.options(table, options, "create")?;
            let rows = if many { values.unchecked_ref::<Array>().clone() } else { Array::of1(values) };
            let columns = &s.shared.tables.columns;
            let rows = rows.iter().map(|row| columns.assignments(model, table, &row)).collect::<Result<Vec<_>, _>>()?;
            let defaults = rows
                .iter()
                .map(|row| s.defaults(model, |c| c.on_insert.as_ref(), row))
                .collect::<Result<Vec<_>, _>>()?;

            let (session, shared) = (s.inner.clone(), s.shared.clone());

            Ok(async move {
                let rows = session.insert_records(model, rows, defaults, &action).await.map_err(rumble_err)?;
                let rows = Rows { model, rows };
                if many { shared.rows(rows) } else { shared.first(rows) }
            })
        })
    }

    /// Deletes the matching rows the caller may delete; resolves to them as
    /// they were.
    pub fn delete(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.write_delete(table, options)?;
            let shared = s.shared.clone();
            Ok(async move { shared.rows(rows.await?) })
        })
    }

    #[wasm_bindgen(js_name = deleteOrThrow)]
    pub fn delete_or_throw(&self, table: &str, options: &JsValue) -> Promise {
        self.start(|s| {
            let rows = s.write_delete(table, options)?;
            let (shared, table) = (s.shared.clone(), table.to_owned());
            Ok(async move { shared.rows(some(rows.await?, &table, "delete")?) })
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
            let sql = format!("({})", driver::cast_params(&sql, &params));
            let (strings, holes) = template(&sql);
            let strings: Array = strings.into_iter().map(JsValue::from).collect();
            let values: Array = holes
                .into_iter()
                .map(|hole| hole.map_or(JsValue::UNDEFINED, |n| driver::param(&params[n - 1].value)))
                .collect();

            let out = js_sys::Object::new();
            Reflect::set(&out, &"strings".into(), &strings)?;
            Reflect::set(&out, &"values".into(), &values)?;
            Ok(out.into())
        })
    }

    /// Joins the transaction open on `client`, a node-postgres connection: the
    /// session's statements run there.
    pub fn join(&self, client: JsValue) -> Promise {
        let s = self.inner.clone();
        let shared = self.shared.clone();
        let client = driver::Client::Connection(client.unchecked_into());

        runtime::spawn(async move {
            let tx = s.join(driver::JsDriver::new(client)).await.map_err(rumble_err)?;
            Ok(Transaction { inner: Some(tx), shared }.into())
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
    /// Runs what `prepare` returns. `prepare` itself runs right away: it reads
    /// the arguments, which the caller may change afterwards.
    fn start<F>(&self, prepare: impl FnOnce(&Self) -> Result<F, JsValue>) -> Promise
    where
        F: Future<Output = Result<JsValue, JsValue>> + 'static,
    {
        prepare(self).map_or_else(|e| Promise::reject(&e), runtime::spawn)
    }

    fn options(&self, table: &str, options: &JsValue, action: &str) -> Result<Options, JsValue> {
        let number = |name| {
            let value = config::get(options, name)?;
            if value.is_null() || value.is_undefined() {
                return Ok(None);
            }

            let number = value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64);
            number.map(Some).ok_or_else(|| {
                config::refused(format!("`{name}` on \"{table}\" is a number, got {}", config::json_text(&value)))
            })
        };

        Ok(Options {
            model: model_id(&self.inner, table)?,
            filter: self.shared.read_filter(table, config::get(options, "where")?)?.map(|f| f.expr),
            limit: number("limit")?,
            offset: number("offset")?,
            action: config::text(options, "action")?.unwrap_or_else(|| action.into()),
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
            let args = rumble::loader::ListArgs {
                filter: options.filter,
                limit: limit.or(options.limit),
                offset: options.offset,
                ..Default::default()
            };

            let rows = session.find_rows(options.model, args, &options.action).await.map_err(rumble_err)?;
            Ok(Rows { model: options.model, rows })
        })
    }

    fn write_update(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let set = config::get(options, "set")?;
        let options = self.options(table, options, "update")?;
        let model = options.model;
        let set = if set.is_null() || set.is_undefined() {
            vec![]
        } else {
            self.shared.tables.columns.assignments(model, table, &set)?
        };

        let filter = write_filter(options.filter, table, "update")?;
        let defaults = self.defaults(model, |c| c.on_update.as_ref(), &set)?;
        let session = self.inner.clone();

        Ok(async move {
            let rows = session.update_records(model, filter, set, defaults, &options.action).await;
            Ok(Rows { model, rows: rows.map_err(rumble_err)? })
        })
    }

    fn write_delete(
        &self,
        table: &str,
        options: &JsValue,
    ) -> Result<impl Future<Output = Result<Written, JsValue>> + use<>, JsValue> {
        let options = self.options(table, options, "delete")?;
        let filter = write_filter(options.filter, table, "delete")?;
        let session = self.inner.clone();

        Ok(async move {
            let rows = session.delete_rows(options.model, filter, &options.action).await.map_err(rumble_err)?;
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
            if config::get(&value, "getSQL")?.is_function() {
                return Err(config::refused(format!(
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

    let error = rumble::Error::new(format!("No matching `{table}` row to {what}."));
    Err(rumble_err(error.with_code(rumble::ErrorCode::NotFound)))
}

/// The filter of a write. It is required, so a forgotten one can't change
/// every row; `Filter.always()` opts into that.
fn write_filter(filter: Option<Expr>, table: &str, write: &str) -> Result<Expr, JsValue> {
    filter.ok_or_else(|| {
        rumble_err(rumble::Error::bad_request(format!(
            "{write} on `{table}` needs `where` (`where: Filter.always()` for every row the caller may {write})"
        )))
    })
}

/// Where [`Session::ability_sql`] leaves the table for the host.
const TABLE_MARKER: &str = "__rumble_table__";

/// Cuts `sql` at its parameters and table markers: the text around them, and
/// for each cut the number of the parameter, or nothing for the table.
fn template(sql: &str) -> (Vec<&str>, Vec<Option<usize>>) {
    let (mut strings, mut holes) = (vec![], vec![]);
    let (mut at, mut start, mut quote) = (0, 0, None);
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        let hole = if quote.is_some() {
            None
        } else if rest.starts_with(TABLE_MARKER) {
            Some((TABLE_MARKER.len(), None))
        } else {
            rest.strip_prefix('$').and_then(|n| {
                let digits = n.len() - n.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                Some((1 + digits, Some(n[..digits].parse().ok()?)))
            })
        };

        if let Some((length, value)) = hole {
            strings.push(&sql[start..at]);
            holes.push(value);
            at += length;
            start = at;
            continue;
        }

        // names and strings may contain what looks like a parameter
        if matches!(c, '"' | '\'') && quote.is_none_or(|q| q == c) {
            quote = if quote.is_none() { Some(c) } else { None };
        }

        at += c.len_utf8();
    }

    strings.push(&sql[start..]);
    (strings, holes)
}

/// A transaction the host opened, joined by the engine.
#[wasm_bindgen]
pub struct Transaction {
    inner: Option<rumble::Transaction>,
    shared: Rc<Shared>,
}

#[wasm_bindgen]
impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> Result<Session, JsValue> {
        let tx = self.inner.as_ref().ok_or_else(|| err("the transaction is over"))?;
        Ok(Session { inner: tx.session().clone(), shared: self.shared.clone() })
    }

    /// The host committed: announce the writes to query subscriptions.
    pub fn committed(&mut self) -> Promise {
        let tx = self.inner.take();

        runtime::spawn(async move {
            if let Some(tx) = tx {
                tx.commit().await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_is_cut_at_parameters_and_tables() {
        assert_eq!(
            template(r#"(__rumble_table__."a" = $1::int4 AND $12)"#),
            (vec!["(", r#"."a" = "#, "::int4 AND ", ")"], vec![None, Some(1), Some(12)])
        );

        assert_eq!(template("(FALSE)"), (vec!["(FALSE)"], vec![]));

        // inside quotes
        assert_eq!(
            template(r#"__rumble_table__."it's $1" = 'say "$2" ö' || $3"#),
            (vec!["", r#"."it's $1" = 'say "$2" ö' || "#, ""], vec![None, Some(3)])
        );
    }
}
