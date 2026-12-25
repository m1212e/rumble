//! The database client statements run on: node-postgres, or a `Driver` of the
//! host.

use js_sys::{Array, Function, Promise, Reflect};
use toasty_core::stmt::{Type, ValueRecord};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use super::values::{self, Oid};
use crate::{config, runtime};

#[wasm_bindgen(typescript_custom_section)]
const DRIVER: &str = r#"
/**
 * Sends rumble's SQL to the database. rumble builds one from your Drizzle
 * instance's client; implement it only to wrap or replace that.
 */
export type Driver = {
    /**
     * Runs one statement. Resolve to the rows as arrays when `returning` is
     * set, else to the number of affected rows.
     */
    query(
        sql: string,
        params: unknown[],
        returning: boolean,
    ): Promise<unknown[][] | number>;

    /**
     * Checks out one connection for a transaction. Implement it when `query`
     * runs on a pool. rumble calls `release` when done, with `failed` set if
     * the connection broke.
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
}

#[wasm_bindgen]
extern "C" {
    #[derive(Debug, Clone)]
    pub(crate) type HostDriver;

    #[wasm_bindgen(method, structural, catch)]
    fn query(this: &HostDriver, sql: &str, params: &Array, returning: bool) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn begin(this: &HostDriver) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn release(this: &HostDriver, failed: bool) -> Result<(), JsValue>;

    #[derive(Debug, Clone)]
    pub(crate) type Pg;

    #[wasm_bindgen(method, structural, catch)]
    fn query(this: &Pg, config: &JsValue) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, structural, catch)]
    fn connect(this: &Pg) -> Result<Promise, JsValue>;

    /// `destroy` closes the connection.
    #[wasm_bindgen(method, structural, catch)]
    fn release(this: &Pg, destroy: bool) -> Result<(), JsValue>;

    type PgResult;

    #[wasm_bindgen(method, structural, getter)]
    fn rows(this: &PgResult) -> Array;

    #[wasm_bindgen(method, structural, getter, js_name = rowCount)]
    fn row_count(this: &PgResult) -> Option<f64>;

    #[wasm_bindgen(method, structural, getter)]
    fn fields(this: &PgResult) -> Array;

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
            let types = js_sys::Object::new();
            let _ = Reflect::set(&types, &"getTypeParser".into(), &parser);

            let options = js_sys::Object::new();
            let _ = Reflect::set(&options, &"rowMode".into(), &"array".into());
            let _ = Reflect::set(&options, &"types".into(), &types);
            options.into()
        };
    }

    OPTIONS.with(Clone::clone)
}

/// Logs every statement when the host sets `RUMBLE_LOG_SQL`.
fn log(sql: &str, params: &Array) {
    thread_local! {
        static ENABLED: bool = config::get(&js_sys::global(), "process")
            .and_then(|process| config::get(&process, "env"))
            .and_then(|env| config::text(&env, "RUMBLE_LOG_SQL"))
            .is_ok_and(|value| value.is_some_and(|v| !v.is_empty()));
    }

    if ENABLED.with(|on| *on) {
        web_sys::console::error_2(&sql.into(), params);
    }
}

fn method(object: &JsValue, name: &str) -> Option<Function> {
    config::get(object, name).ok()?.dyn_into().ok()
}

impl Client {
    /// The client of a drizzle instance, a node-postgres pool or connection,
    /// or a `Driver`.
    pub fn new(db: JsValue) -> Result<Self, JsValue> {
        // pg's `query` takes three parameters too, but its clients emit events
        if method(&db, "query").is_some_and(|query| query.length() >= 3) && method(&db, "on").is_none() {
            return Ok(Self::Host(db.unchecked_into()));
        }

        let inner = config::get(&db, "$client")?;
        let client = if inner.is_null() || inner.is_undefined() { db } else { inner };
        if method(&client, "query").is_none() {
            return Err(config::refused("pass a drizzle instance, a pg Pool/Client or a driver as `db`"));
        }

        let pool = config::get(&client, "totalCount")?.as_f64().is_some() && method(&client, "connect").is_some();
        let client = client.unchecked_into();
        Ok(if pool { Self::Pool(client) } else { Self::Connection(client) })
    }

    /// Whether a transaction gets a connection of its own.
    pub fn has_transactions(&self) -> bool {
        match self {
            Self::Host(driver) => method(driver, "begin").is_some(),
            Self::Pool(_) => true,
            Self::Connection(_) => false,
        }
    }

    /// How many statements may run at once.
    pub fn max_connections(&self) -> usize {
        let (object, key) = match self {
            Self::Host(driver) => (driver.into(), "maxConnections"),
            Self::Pool(pool) => (config::get(pool, "options").unwrap_or_default(), "max"),
            Self::Connection(_) => return 1,
        };

        let max = config::get(&object, key).ok().and_then(|n| n.as_f64());
        max.map_or(10, |n| (n as usize).max(1))
    }

    /// Asks for the connection of a transaction, see [`Self::connection`].
    pub fn begin(&self) -> Result<Option<JsFuture>, JsValue> {
        if !self.has_transactions() {
            return Ok(None);
        }

        let begun = match self {
            Self::Host(driver) => driver.begin()?,
            Self::Pool(pg) | Self::Connection(pg) => pg.connect()?,
        };

        Ok(Some(runtime::await_js(begun)))
    }

    /// The client for what [`Self::begin`] resolved to.
    pub fn connection(&self, begun: JsValue) -> Self {
        match self {
            Self::Host(_) => Self::Host(begun.unchecked_into()),
            Self::Pool(_) | Self::Connection(_) => Self::Connection(begun.unchecked_into()),
        }
    }

    /// Hands a transaction's connection back (`failed`: it is broken).
    pub fn release(&self, failed: bool) {
        let _ = match self {
            Self::Host(driver) => driver.release(failed),
            Self::Pool(pg) | Self::Connection(pg) => pg.release(failed),
        };
    }

    pub fn query(&self, sql: &str, params: &Array, returning: bool) -> Result<JsFuture, JsValue> {
        log(sql, params);

        let answer = match self {
            Self::Host(driver) => driver.query(sql, params, returning)?,
            Self::Pool(pg) | Self::Connection(pg) => {
                let query = js_sys::Object::assign(&js_sys::Object::new(), pg_options().unchecked_ref());
                Reflect::set(&query, &"text".into(), &sql.into())?;
                Reflect::set(&query, &"values".into(), params)?;
                pg.query(&query)?
            }
        };

        Ok(runtime::await_js(answer))
    }

    /// The number of rows a statement without results changed.
    pub fn count(&self, answer: &JsValue) -> u64 {
        let count = match self {
            Self::Host(_) => answer.as_f64(),
            Self::Pool(_) | Self::Connection(_) => answer.unchecked_ref::<PgResult>().row_count(),
        };

        count.unwrap_or(0.0) as u64
    }

    /// The rows of an answer, with the type of each column where known.
    pub fn rows(&self, answer: &JsValue, types: &[Type]) -> toasty_core::Result<Vec<ValueRecord>> {
        let (rows, oids) = match self {
            Self::Host(_) => (answer.clone().dyn_into().map_err(super::js_err)?, vec![]),
            Self::Pool(_) | Self::Connection(_) => {
                let result: &PgResult = answer.unchecked_ref();
                let oids = result.fields().iter().map(|f| f.unchecked_into::<PgField>().oid()).collect();
                (result.rows(), oids)
            }
        };

        rows.iter()
            .map(|row| {
                let row: Array = row.dyn_into().map_err(super::js_err)?;
                let cell = |(i, value)| values::cell(value, types.get(i), oids.get(i).copied().unwrap_or_default());
                Ok(ValueRecord::from_vec(row.iter().enumerate().map(cell).collect::<Result<_, _>>()?))
            })
            .collect()
    }
}
