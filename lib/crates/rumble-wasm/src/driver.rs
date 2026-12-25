//! A Toasty driver whose connection is a JavaScript object.
//!
//! Toasty plans and serializes the SQL; JS only runs it (see [`client`]).

mod client;
mod values;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use js_sys::{Array, Reflect};
use send_wrapper::SendWrapper;
use toasty_core::driver::operation::{Operation, RawSqlRet, Transaction, TypedValue};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::schema::{Schema, db};
use toasty_core::stmt::{self, Value};
use toasty_sql as sql;
use wasm_bindgen::prelude::*;

pub(crate) use client::Client;
pub(crate) use values::param;

#[derive(Debug, Clone)]
pub struct JsDriver {
    client: SendWrapper<Client>,
}

impl JsDriver {
    pub fn new(client: Client) -> Self {
        Self { client: SendWrapper::new(client) }
    }
}

#[async_trait]
impl Driver for JsDriver {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed("js://")
    }

    fn capability(&self) -> &'static Capability {
        // `unnest($1)` needs a typed parameter, but texts and enums are sent
        // untyped (see `pg_cast`): several rows go as `VALUES` instead
        static CAPABILITY: Capability = Capability { insert_values_unnest: false, ..Capability::POSTGRESQL };
        &CAPABILITY
    }

    async fn connect(&self, _cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(JsConnection { client: self.client.clone(), pinned: None }))
    }

    fn max_connections(&self) -> Option<usize> {
        Some(self.client.max_connections())
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("reset_db on the JS driver"))
    }
}

#[derive(Debug)]
struct JsConnection {
    client: SendWrapper<Client>,

    /// The connection a transaction runs on (a pool hands every query to any
    /// of its connections).
    pinned: Option<SendWrapper<Client>>,
}

/// A transaction's connection dropped before it ended (its request went
/// away): handed back as broken, which closes it and so rolls back.
impl Drop for JsConnection {
    fn drop(&mut self) {
        self.unpin(true);
    }
}

enum Ret {
    Count,
    Types(Vec<stmt::Type>),
    Infer,
}

fn js_err(e: JsValue) -> toasty_core::Error {
    let msg = e
        .as_string()
        .or_else(|| Reflect::get(&e, &"message".into()).ok().and_then(|m| m.as_string()))
        .unwrap_or_else(|| format!("{e:?}"));

    toasty_core::Error::driver_operation_failed(std::io::Error::other(msg))
}

/// Postgres name for a parameter's storage type, so `$1` can be sent as
/// `$1::int8`. JS clients send parameters untyped (unlike tokio-postgres,
/// which prepares with explicit OIDs), and Postgres would otherwise guess
/// `text` for them inside `VALUES` lists.
fn pg_cast(ty: &db::Type) -> Option<String> {
    if let db::Type::List(inner) = ty {
        return pg_cast(inner).map(|t| format!("{t}[]"));
    }

    Some(
        match ty {
            db::Type::Boolean => "bool",
            db::Type::Integer(2) => "int2",
            db::Type::Integer(4) => "int4",
            db::Type::Integer(8) => "int8",
            db::Type::Float(4) => "float4",
            db::Type::Float(8) => "float8",
            // untyped, so Postgres reads them as whatever the other side is
            // (an enum array compared with a list of strings, a uuid...)
            db::Type::Text | db::Type::VarChar(_) => return None,
            db::Type::Uuid => "uuid",
            db::Type::Numeric(_) => "numeric",
            db::Type::Document { binary: true } => "jsonb",
            db::Type::Document { binary: false } => "json",
            db::Type::Json => "json",
            db::Type::Jsonb => "jsonb",
            // a cast to `bit` alone means `bit(1)`
            db::Type::Custom(name) if name == "bit" => return None,
            db::Type::Custom(name) => name,
            _ => return None,
        }
        .to_string(),
    )
}

pub(crate) fn cast_params(sql: &str, params: &[TypedValue]) -> String {
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let bytes = sql.as_bytes();
    let (mut i, mut last, mut in_string) = (0, 0, false);
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => in_string = !in_string,
            b'$' if !in_string && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let mut end = i + 1;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }

                let n: usize = sql[i + 1..end].parse().unwrap_or(0);
                out.push_str(&sql[last..end]);

                if let Some(cast) = n.checked_sub(1).and_then(|k| params.get(k)).and_then(|p| pg_cast(&p.ty)) {
                    out.push_str("::");
                    out.push_str(&cast);

                    // Toasty types a list compared with an array column by its element
                    let list = matches!(params[n - 1].value, Value::List(_));
                    if list && !cast.ends_with("[]") {
                        out.push_str("[]");
                    }
                }

                last = end;
                i = end;
                continue;
            }
            _ => {}
        }

        i += 1;
    }

    out.push_str(&sql[last..]);
    out
}

impl JsConnection {
    /// Takes a connection of its own for a transaction, if the client has more
    /// than one.
    async fn pin(&mut self) -> toasty_core::Result<()> {
        let Some(begun) = self.client.begin().map_err(js_err)? else {
            return Ok(());
        };

        let connection = SendWrapper::new(begun).await.map_err(js_err)?;
        self.pinned = Some(SendWrapper::new(self.client.connection(connection)));
        Ok(())
    }

    /// Hands the transaction's connection back (`failed`: it is broken).
    fn unpin(&mut self, failed: bool) {
        if let Some(pinned) = self.pinned.take() {
            pinned.release(failed);
        }
    }

    async fn run(&self, sql: String, params: Vec<TypedValue>, ret: Ret) -> toasty_core::Result<ExecResponse> {
        let sql = cast_params(&sql, &params);
        let params: SendWrapper<Array> = SendWrapper::new(params.iter().map(|p| param(&p.value)).collect());
        let client = self.pinned.as_ref().unwrap_or(&self.client);
        let returning = !matches!(ret, Ret::Count);

        // `Send`, as the wasm build has one thread; `SendWrapper` checks it
        let answer = SendWrapper::new(client.query(&sql, &params, returning).map_err(js_err)?);
        let answer = SendWrapper::new(answer.await.map_err(js_err)?);
        let types = match ret {
            Ret::Count => return Ok(ExecResponse::count(client.count(&answer))),
            Ret::Types(types) => types,
            Ret::Infer => vec![],
        };

        let rows = client.rows(&answer, &types)?;
        Ok(ExecResponse::value_stream(stmt::ValueStream::from_iter(rows.into_iter().map(Ok))))
    }
}

#[async_trait]
impl Connection for JsConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let serializer = sql::Serializer::postgresql(&schema.db);
        let (statement, params, ret_tys) = match op {
            Operation::Transaction(t) => {
                let text = serializer.serialize_transaction(&t);
                if matches!(t, Transaction::Start { .. }) {
                    self.pin().await?;
                }

                let result = self.run(text, vec![], Ret::Count).await;
                if matches!(t, Transaction::Commit | Transaction::Rollback)
                    || result.is_err() && matches!(t, Transaction::Start { .. })
                {
                    self.unpin(result.is_err());
                }

                return result;
            }
            Operation::Insert(op) => (sql::Statement::from(op.stmt), op.params, op.ret),
            Operation::QuerySql(q) => (sql::Statement::from(q.stmt), q.params, q.ret),
            Operation::RawSql(op) => {
                let ret = match op.ret {
                    RawSqlRet::None => Ret::Count,
                    RawSqlRet::Infer => Ret::Infer,
                    RawSqlRet::Types(t) => Ret::Types(t),
                };

                return self.run(op.sql, op.params, ret).await;
            }
            other => {
                return Err(toasty_core::Error::unsupported_feature(format!(
                    "operation {} on the JS driver",
                    other.name()
                )));
            }
        };

        let text = serializer.serialize(&statement);
        let ret =
            if statement.returning_len().is_some() { Ret::Types(ret_tys.unwrap_or_default()) } else { Ret::Count };

        self.run(text, params, ret).await
    }

    async fn push_schema(&mut self, _schema: &Schema) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("push_schema on the JS driver"))
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        Ok(vec![])
    }

    async fn apply_migration(&mut self, _id: u64, _name: &str, _m: &Migration) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("migrations on the JS driver"))
    }
}
