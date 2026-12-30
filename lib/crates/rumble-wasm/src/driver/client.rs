//! The database client statements run on: node-postgres, or a `Driver` of the
//! host.

use std::sync::Arc;

use js_sys::{Array, Function, Promise, Reflect};
use rumble::engine::RunApart;
use toasty_core::stmt::{Type, ValueRecord};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use super::pg_text::Oid;
use super::{js_err, values};
use crate::call::boxed;
use crate::errors::{err, js_error, setup_error};
use crate::js::{self, Js};
use crate::runtime;

#[wasm_bindgen(typescript_custom_section)]
const DRIVER: &str = r#"
/**
 * Sends rumble's SQL to the database. rumble builds one from your Drizzle
 * instance's client; implement it only to wrap or replace that.
 *
 * All methods run in the `AsyncLocalStorage` context of the request they are
 * for, so you can pick a database per tenant. Requests therefore never share
 * statements, nor equal subscriptions their runs, as they do on a `Pool`.
 *
 * rumble can't end a statement that takes longer than `limits.queryTimeoutMs`
 * here, as it does on a `Pool`: set a `statement_timeout` for your connections.
 */
export type Driver = {
    /**
     * Runs one statement. Resolve to the rows as arrays when `returning` is
     * set, else to the number of affected rows.
     *
     * Give timestamps as `Date` and bytes as `Uint8Array`: rumble can't tell
     * their text from other text.
     */
    query(
        sql: string,
        params: unknown[],
        returning: boolean,
    ): Promise<unknown[][] | number>;

    /**
     * Checks out one connection for a transaction. Guarded writes and
     * `transaction` need it. rumble calls `release` when done, with `failed`
     * set if the connection broke.
     */
    begin?(): Promise<Driver & { release(failed: boolean): void }>;

    /**
     * How many statements may run at once.
     *
     * @default 10
     */
    maxConnections?: number;
};
"#;

#[derive(Debug, Clone)]
pub(crate) enum Client {
    /// A `Driver` object.
    Host(HostDriver),

    /// A node-postgres pool: a transaction takes one of its connections.
    Pool(Pg),

    /// A single node-postgres connection.
    Connection(Pg),

    /// That of `drizzle.mock()`: the API can be built, e.g. to write its schema
    /// or client to files, but not asked.
    Mock,
}

#[wasm_bindgen]
extern "C" {
    #[derive(Debug, Clone)]
    pub(crate) type HostDriver;

    #[wasm_bindgen(method, structural, catch)]
    fn query(this: &HostDriver, sql: &str, params: &Array, returning: bool) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn begin(this: &HostDriver) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn release(this: &HostDriver, failed: bool) -> Result<(), JsValue>;

    #[derive(Debug, Clone)]
    pub(crate) type Pg;

    #[wasm_bindgen(method, structural, catch)]
    fn query(this: &Pg, config: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn connect(this: &Pg) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn on(this: &Pg, event: &str, listener: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn off(this: &Pg, event: &str, listener: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn end(this: &Pg) -> Result<JsValue, JsValue>;

    /// `destroy` closes the connection.
    #[wasm_bindgen(method, structural, catch)]
    fn release(this: &Pg, destroy: bool) -> Result<(), JsValue>;

    type PgResult;

    #[wasm_bindgen(method, structural, getter)]
    fn rows(this: &PgResult) -> JsValue;

    #[wasm_bindgen(method, structural, getter, js_name = rowCount)]
    fn row_count(this: &PgResult) -> Option<f64>;

    #[wasm_bindgen(method, structural, getter)]
    fn fields(this: &PgResult) -> JsValue;

    type PgField;

    #[wasm_bindgen(method, structural, getter, js_name = dataTypeID)]
    fn oid(this: &PgField) -> Oid;
}

/// `query` options: rows as arrays, every value as the text Postgres sent.
/// `String` stands in for the parser of each type, so no value takes a trip
/// through wasm on its own.
fn pg_options() -> JsValue {
    thread_local! {
        static OPTIONS: JsValue = {
            let string = Reflect::get(&js_sys::global(), &"String".into()).unwrap_or_default();
            let parser = Closure::<dyn Fn() -> JsValue>::new(move || string.clone()).into_js_value();
            let types = js::object(&[("getTypeParser", parser)]);
            js::object(&[("rowMode", "array".into()), ("types", types.into())]).into()
        };
    }

    OPTIONS.with(Clone::clone)
}

/// Listens to a connection that breaks: Node ends the process when nobody
/// does. The statement under way fails with the same error.
fn ignore() -> JsValue {
    thread_local! {
        static IGNORE: JsValue = Closure::<dyn Fn()>::new(|| {}).into_js_value();
    }

    IGNORE.with(Clone::clone)
}

/// Logs every statement when the host sets `RUMBLE_LOG_SQL`.
fn log(sql: &str, params: &Array) {
    thread_local! {
        static ENABLED: bool = js::env("RUMBLE_LOG_SQL").is_some_and(|value| !value.is_empty());
    }

    if ENABLED.with(|on| *on) {
        web_sys::console::error_2(&sql.into(), params);
    }
}

impl Client {
    /// The client of a drizzle instance, a node-postgres pool or connection,
    /// or a `Driver`.
    pub fn new(db: JsValue) -> Result<Self, JsValue> {
        // the clients of pg have a `query` too, but they also emit events
        if js::method(&db, "query").is_some() && js::method(&db, "on").is_none() {
            return Ok(Self::Host(db.unchecked_into()));
        }

        let inner = js::get(&db, "$client")?;
        let client = if inner.is_null_or_undefined() { db } else { inner };
        if js::method(&client, "query").is_none() {
            // `mock()` puts an empty object there; the client of another driver
            // is more than that
            if client.is_object() && js::is_plain(&client) && js::entries(&client).is_empty() {
                return Ok(Self::Mock);
            }

            return Err(setup_error("pass a drizzle instance, a pg Pool/Client or a driver as `db`"));
        }

        let pool = js::get(&client, "totalCount")?.as_f64().is_some() && js::method(&client, "connect").is_some();
        let client = client.unchecked_into();
        Ok(if pool { Self::Pool(client) } else { Self::Connection(client) })
    }

    pub fn is_host(&self) -> bool {
        matches!(self, Self::Host(_))
    }

    /// Whether a transaction gets a connection of its own.
    pub fn has_transactions(&self) -> bool {
        match self {
            Self::Host(driver) => js::method(driver, "begin").is_some(),
            Self::Pool(_) | Self::Mock => true,
            Self::Connection(_) => false,
        }
    }

    /// Runs statements besides the pool, over a connection of their own. Only
    /// for a pool of node-postgres, which knows how to make one.
    pub fn run_apart(&self) -> Option<RunApart> {
        let Self::Pool(pool) = self else { return None };
        let class = js::get(pool, "Client").ok()?.dyn_into::<Function>().ok()?;
        let pool = Js::new(pool.clone());
        let class = Js::new(class);

        Some(Arc::new(move |sql| {
            let (pool, class) = (pool.clone(), class.clone());
            boxed(async move { run_once(&pool, &class, &sql).await.map_err(js_error) })
        }))
    }

    /// How many statements may run at once: 10 when not said, as in pg.
    pub fn max_connections(&self) -> usize {
        let (object, key) = match self {
            Self::Host(driver) => (driver.into(), "maxConnections"),
            Self::Pool(pool) => (js::get(pool, "options").unwrap_or_default(), "max"),
            Self::Connection(_) | Self::Mock => return 1,
        };

        let max = js::get(&object, key).ok().and_then(|n| n.as_f64()).filter(|n| !n.is_nan());
        // no database serves more; the pool can't count to `Infinity`
        max.unwrap_or(10.0).clamp(1.0, 1000.0) as usize
    }

    /// Asks for the connection of a transaction, see [`Self::connection`].
    pub fn begin(&self) -> Result<Option<JsFuture>, JsValue> {
        if !self.has_transactions() {
            return Ok(None);
        }

        let begun = match self {
            Self::Host(driver) => driver.begin()?,
            Self::Pool(pg) | Self::Connection(pg) => pg.connect()?,
            Self::Mock => return Err(no_database()),
        };

        Ok(Some(awaited(&begun)))
    }

    /// The client for what [`Self::begin`] resolved to.
    pub fn connection(&self, begun: JsValue) -> Self {
        match self {
            Self::Host(_) => Self::Host(begun.unchecked_into()),
            Self::Pool(_) | Self::Connection(_) => {
                let connection: Pg = begun.unchecked_into();
                let _ = connection.on("error", &ignore());
                Self::Connection(connection)
            }
            Self::Mock => Self::Mock,
        }
    }

    /// Hands a transaction's connection back (`failed`: it is broken).
    pub fn release(&self, failed: bool) {
        let _ = match self {
            Self::Host(driver) => driver.release(failed),
            Self::Pool(pg) | Self::Connection(pg) => {
                let released = pg.release(failed);
                let _ = pg.off("error", &ignore());
                released
            }
            Self::Mock => return,
        };
    }

    pub fn query(&self, sql: &str, params: &Array, returning: bool) -> Result<JsFuture, JsValue> {
        log(sql, params);

        let answer = match self {
            Self::Host(driver) => driver.query(sql, params, returning)?,
            Self::Pool(pg) | Self::Connection(pg) => {
                let query = js::object(&[("text", sql.into()), ("values", params.into())]);
                pg.query(&js_sys::Object::assign(&query, pg_options().unchecked_ref()))?
            }
            Self::Mock => return Err(no_database()),
        };

        Ok(awaited(&answer))
    }

    /// The number of rows a statement without results changed.
    pub fn count(&self, answer: &JsValue) -> u64 {
        let count = match self {
            Self::Host(_) | Self::Mock => answer.as_f64(),
            Self::Pool(_) | Self::Connection(_) => answer.unchecked_ref::<PgResult>().row_count(),
        };

        count.unwrap_or(0.0) as u64
    }

    /// The rows of an answer, with the type of each column where known.
    pub fn rows(&self, answer: &JsValue, types: &[Type]) -> toasty_core::Result<Vec<ValueRecord>> {
        let (rows, oids) = match self {
            Self::Host(_) | Self::Mock => (answer.clone(), vec![]),
            Self::Pool(_) | Self::Connection(_) => {
                let result: &PgResult = answer.unchecked_ref();
                let fields = list(result.fields())?;
                (result.rows(), fields.iter().map(|f| f.unchecked_into::<PgField>().oid()).collect())
            }
        };

        list(rows)?
            .iter()
            .map(|row| {
                let cell = |(i, value)| values::cell(value, types.get(i), oids.get(i).copied().unwrap_or_default());
                Ok(ValueRecord::from_vec(list(row)?.iter().enumerate().map(cell).collect::<Result<_, _>>()?))
            })
            .collect()
    }
}

fn no_database() -> JsValue {
    err("`db` is a `drizzle.mock()`, which has no database to ask")
}

/// Runs a statement over a new connection like those of `pool`.
async fn run_once(pool: &Pg, class: &Function, sql: &str) -> Result<(), JsValue> {
    let client: Pg = Reflect::construct(class, &Array::of1(&js::get(pool, "options")?))?.unchecked_into();
    client.on("error", &ignore())?;

    let ran = async {
        awaited(&client.connect()?).await?;
        awaited(&client.query(&sql.into())?).await
    };

    let ran = ran.await;
    runtime::ignore(Promise::resolve(&client.end()?));
    ran.map(drop)
}

/// Waits for what a client returned: a promise, or right away the answer.
fn awaited(answer: &JsValue) -> JsFuture {
    runtime::await_js(Promise::resolve(answer))
}

fn list(value: JsValue) -> toasty_core::Result<Array> {
    let wrong = |value| err(format!("the database client has to return rows as arrays, got {}", js::json_text(&value)));
    value.dyn_into().map_err(|value| js_err(wrong(value)))
}
