//! A Toasty driver whose connection is a JavaScript object.
//!
//! Toasty plans and serializes the SQL; JS only runs it (see [`client`]).

mod client;
pub(crate) mod pg_text;
pub(crate) mod sql_text;
mod values;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use js_sys::Array;
use rumble::engine::DatabaseError;
use send_wrapper::SendWrapper;
use toasty_core::driver::operation::{Operation, RawSqlRet, Transaction, TypedValue};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::stmt;
use toasty_sql as sql;
use wasm_bindgen::prelude::*;

use crate::errors::error_text;
use crate::js;
use crate::scope::Scope;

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
        // untyped (see [`sql_text`]): several rows go as `VALUES` instead
        static CAPABILITY: Capability = Capability { insert_values_unnest: false, ..Capability::POSTGRESQL };
        &CAPABILITY
    }

    async fn connect(&self, _cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        let scope = Scope::running().map(SendWrapper::new);
        Ok(Box::new(JsConnection { client: self.client.clone(), pinned: None, scope }))
    }

    fn max_connections(&self) -> Option<usize> {
        Some(self.client.max_connections())
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("reset_db on the JS driver"))
    }
}

struct JsConnection {
    client: SendWrapper<Client>,

    /// The connection a transaction runs on (a pool hands every query to any
    /// of its connections).
    pinned: Option<SendWrapper<Client>>,

    /// Of the request the statements are for.
    scope: Option<SendWrapper<Scope>>,
}

impl std::fmt::Debug for JsConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsConnection").field("client", &self.client).finish_non_exhaustive()
    }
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

/// What a client failed with.
#[derive(Debug)]
struct ClientError {
    message: String,
    database: Option<DatabaseError>,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClientError {}

fn js_err(e: JsValue) -> toasty_core::Error {
    // as node-postgres has them, or Postgres.js
    let text = |names: [&str; 2]| names.iter().find_map(|name| js::text(&e, name).ok().flatten());
    let database = text(["code", "errno"]).map(|code| DatabaseError {
        code,
        table: text(["table", "table_name"]),
        constraint: text(["constraint", "constraint_name"]),
        column: text(["column", "column_name"]),
    });

    toasty_core::Error::driver_operation_failed(ClientError { message: error_text(&e), database })
}

/// See [`rumble::engine::Builder::read_database_error`].
pub(crate) fn read_database_error(e: &(dyn std::error::Error + 'static)) -> Option<DatabaseError> {
    e.downcast_ref::<ClientError>()?.database.clone()
}

impl JsConnection {
    /// Calls the client in the scope of the request.
    fn call<T>(&self, f: impl FnOnce() -> T) -> T {
        match &self.scope {
            Some(scope) => scope.run(f),
            None => f(),
        }
    }

    /// Takes a connection of its own for a transaction, if the client has more
    /// than one.
    async fn pin(&mut self) -> toasty_core::Result<()> {
        let Some(begun) = self.call(|| self.client.begin()).map_err(js_err)? else {
            return Ok(());
        };

        let connection = SendWrapper::new(begun).await.map_err(js_err)?;
        self.pinned = Some(SendWrapper::new(self.client.connection(connection)));
        Ok(())
    }

    /// Hands the transaction's connection back (`failed`: it is broken).
    fn unpin(&mut self, failed: bool) {
        if let Some(pinned) = self.pinned.take() {
            self.call(|| pinned.release(failed));
            // kept for another request
            self.scope = None;
        }
    }

    async fn run(&self, sql: String, params: Vec<TypedValue>, ret: Ret) -> toasty_core::Result<ExecResponse> {
        let sql = sql_text::cast_params(&sql, &params);
        let params = params.iter().map(|p| param(&p.value)).collect::<toasty_core::Result<Array>>()?;
        let params = SendWrapper::new(params);
        let client = self.pinned.as_ref().unwrap_or(&self.client);
        let returning = !matches!(ret, Ret::Count);

        // `Send`, as the wasm build has one thread; `SendWrapper` checks it
        let answer = SendWrapper::new(self.call(|| client.query(&sql, &params, returning)).map_err(js_err)?);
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
        // a transaction's connection is used by the request itself
        if let Some(scope) = Scope::running() {
            self.scope = Some(SendWrapper::new(scope));
        }

        if let Operation::RawSql(raw) = &op
            && let Some(caller) = rumble::engine::marked_caller(&raw.sql)
        {
            self.scope = Scope::numbered(caller).map(SendWrapper::new);
            return Ok(ExecResponse::count(0));
        }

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
