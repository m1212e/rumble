//! A Toasty driver whose connection is a JavaScript object.
//!
//! The host passes `{ query(sql, params, returning) => Promise<unknown[][] | number> }`,
//! for example backed by `pg`, postgres.js, Bun SQL or a serverless driver.
//! Toasty plans and serializes the SQL; JS only runs it.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use js_sys::{Array, Function, Promise, Reflect};
use send_wrapper::SendWrapper;
use toasty_core::driver::operation::{Operation, RawSqlRet, Transaction, TypedValue};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::schema::{Schema, db};
use toasty_core::stmt::{self, Value, ValueRecord};
use toasty_sql as sql;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::runtime;

#[derive(Debug, Clone)]
pub struct JsDriver {
    target: SendWrapper<JsValue>,
}

impl JsDriver {
    pub fn new(target: JsValue) -> Self {
        Self {
            target: SendWrapper::new(target),
        }
    }
}

#[async_trait]
impl Driver for JsDriver {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed("js://")
    }

    fn capability(&self) -> &'static Capability {
        &Capability::POSTGRESQL
    }

    async fn connect(&self, _cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(JsConnection {
            target: self.target.clone(),
            pinned: None,
        }))
    }

    /// The JS driver's `maxConnections`: how many statements may run at
    /// once (a pool's size; 1 for a single connection).
    fn max_connections(&self) -> Option<usize> {
        let n = Reflect::get(&self.target, &"maxConnections".into()).ok().and_then(|n| n.as_f64());
        Some(n.map_or(10, |n| (n as usize).max(1)))
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature(
            "reset_db on the JS driver",
        ))
    }
}

#[derive(Debug)]
struct JsConnection {
    target: SendWrapper<JsValue>,
    /// The connection a transaction runs on, from the driver's `begin`
    /// (a pool hands every query to any of its connections).
    pinned: Option<SendWrapper<JsValue>>,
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
        .or_else(|| {
            Reflect::get(&e, &"message".into())
                .ok()
                .and_then(|m| m.as_string())
        })
        .unwrap_or_else(|| format!("{e:?}"));
    toasty_core::Error::driver_operation_failed(std::io::Error::other(msg))
}

pub(crate) fn param(value: &Value) -> JsValue {
    match value {
        Value::Null => JsValue::NULL,
        Value::Bool(b) => JsValue::from_bool(*b),
        Value::I8(n) => JsValue::from_f64(*n as f64),
        Value::I16(n) => JsValue::from_f64(*n as f64),
        Value::I32(n) => JsValue::from_f64(*n as f64),
        Value::U8(n) => JsValue::from_f64(*n as f64),
        Value::U16(n) => JsValue::from_f64(*n as f64),
        Value::U32(n) => JsValue::from_f64(*n as f64),
        Value::U64(n) => JsValue::from_str(&n.to_string()),
        Value::F32(n) => JsValue::from_f64(*n as f64),
        // as a string so 64-bit ids keep their precision; Postgres casts it
        Value::I64(n) => JsValue::from_str(&n.to_string()),
        Value::F64(n) => JsValue::from_f64(*n),
        Value::String(s) => JsValue::from_str(s),
        Value::List(items) => items.iter().map(param).collect::<Array>().into(),
        other => JsValue::from_str(&format!("{other:?}")),
    }
}

fn as_i64(value: &JsValue) -> Option<i64> {
    if let Some(s) = value.as_string() {
        return s.parse().ok();
    }
    if let Some(n) = value.as_f64() {
        return Some(n as i64);
    }
    if value.is_bigint() {
        return i64::try_from(js_sys::BigInt::from(value.clone())).ok();
    }
    None
}

fn as_f64(value: &JsValue) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_string().and_then(|s| s.parse().ok()))
}

fn cell(value: JsValue, ty: Option<&stmt::Type>) -> toasty_core::Result<Value> {
    if value.is_null() || value.is_undefined() {
        return Ok(Value::Null);
    }
    let bad = |what: &'static str| toasty_core::Error::type_conversion(Value::Null, what);
    let int = || as_i64(&value).ok_or_else(|| bad("integer"));
    Ok(match ty {
        Some(stmt::Type::I8) => Value::I8(int()? as i8),
        Some(stmt::Type::I16) => Value::I16(int()? as i16),
        Some(stmt::Type::I32) => Value::I32(int()? as i32),
        Some(stmt::Type::I64) => Value::I64(int()?),
        Some(stmt::Type::U8) => Value::U8(int()? as u8),
        Some(stmt::Type::U16) => Value::U16(int()? as u16),
        Some(stmt::Type::U32) => Value::U32(int()? as u32),
        Some(stmt::Type::U64) => Value::U64(int()? as u64),
        Some(stmt::Type::F32) => Value::F32(as_f64(&value).ok_or_else(|| bad("f32"))? as f32),
        Some(stmt::Type::F64) => Value::F64(as_f64(&value).ok_or_else(|| bad("f64"))?),
        Some(stmt::Type::Bool) => Value::Bool(value.as_bool().ok_or_else(|| bad("bool"))?),
        // text, and columns the engine reads as text (dates, JSON, numeric...)
        Some(stmt::Type::String) | Some(stmt::Type::Uuid) => Value::String(match value.as_string() {
            Some(s) => s,
            None if value.is_object() => js_sys::JSON::stringify(&value)
                .ok()
                .and_then(|s| s.as_string())
                .ok_or_else(|| bad("string"))?,
            None => match (value.as_f64(), value.as_bool()) {
                (Some(n), _) => n.to_string(),
                (_, Some(b)) => b.to_string(),
                _ => return Err(bad("string")),
            },
        }),
        Some(stmt::Type::List(inner)) => {
            // arrays of types the JS client does not know (enums) arrive as text
            if let Some(text) = value.as_string() {
                return Ok(Value::List(
                    parse_array(&text)
                        .into_iter()
                        .map(|v| cell(v.map(JsValue::from).unwrap_or(JsValue::NULL), Some(inner)))
                        .collect::<Result<_, _>>()?,
                ));
            }
            let items: Array = value.dyn_into().map_err(|_| bad("array"))?;
            Value::List(items.iter().map(|v| cell(v, Some(inner))).collect::<Result<_, _>>()?)
        }
        Some(other) => {
            return Err(toasty_core::Error::unsupported_feature(format!(
                "{other:?} in the JS driver"
            )));
        }
        None => {
            if let Some(b) = value.as_bool() {
                Value::Bool(b)
            } else if let Some(n) = value.as_f64() {
                Value::F64(n)
            } else if let Some(s) = value.as_string() {
                Value::String(s)
            } else {
                Value::Null
            }
        }
    })
}

/// A one-dimensional Postgres array literal, e.g. `{a,"b c",NULL}`.
fn parse_array(text: &str) -> Vec<Option<String>> {
    let inner = text.trim().trim_start_matches('{').trim_end_matches('}');
    let mut out = Vec::new();
    if inner.is_empty() {
        return out;
    }
    let mut chars = inner.chars().peekable();
    loop {
        let mut item = String::new();
        let quoted = chars.peek() == Some(&'"');
        if quoted {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => item.extend(chars.next()),
                    '"' => break,
                    c => item.push(c),
                }
            }
        }
        while let Some(&c) = chars.peek() {
            if c == ',' {
                break;
            }
            item.push(c);
            chars.next();
        }
        out.push(if !quoted && item == "NULL" { None } else { Some(item) });
        if chars.next().is_none() {
            break;
        }
    }
    out
}

/// Postgres name for a parameter's storage type, so `$1` can be sent as
/// `$1::int8`. JS clients send parameters untyped (unlike tokio-postgres,
/// which prepares with explicit OIDs), and Postgres would otherwise guess
/// `text` for them inside `VALUES` lists.
fn pg_cast(ty: &db::Type) -> Option<String> {
    if let db::Type::List(inner) = ty {
        return pg_cast(inner).map(|t| format!("{t}[]"));
    }
    Some(match ty {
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
        db::Type::Custom(name) => name,
        _ => return None,
    }
    .to_string())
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
                if let Some(cast) = n
                    .checked_sub(1)
                    .and_then(|k| params.get(k))
                    .and_then(|p| pg_cast(&p.ty))
                {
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
    /// Takes a connection of its own from the driver's `begin`, if it has one.
    async fn pin(&mut self) -> toasty_core::Result<()> {
        let fut = {
            let Some(begin) = Reflect::get(&self.target, &"begin".into()).ok().and_then(|b| b.dyn_into::<Function>().ok())
            else {
                return Ok(());
            };
            let promise: Promise = begin.call0(&self.target).map_err(js_err)?.dyn_into().map_err(js_err)?;
            SendWrapper::new(runtime::await_js(promise))
        };
        let pinned = fut.await.map_err(js_err)?;
        self.pinned = Some(SendWrapper::new(pinned));
        Ok(())
    }

    /// Hands the transaction's connection back (`failed`: it is broken).
    fn unpin(&mut self, failed: bool) {
        if let Some(pinned) = self.pinned.take() {
            if let Ok(release) = Reflect::get(&pinned, &"release".into()).and_then(|r| r.dyn_into::<Function>().map_err(Into::into)) {
                let _ = release.call1(&pinned, &JsValue::from_bool(failed));
            }
        }
    }

    /// Calls `query` on the JS object. The returned future is `Send` because the
    /// wasm build is single-threaded; `SendWrapper` checks that at runtime.
    fn call(
        &self,
        sql: &str,
        params: &[TypedValue],
        returning: bool,
    ) -> toasty_core::Result<SendWrapper<JsFuture>> {
        let target = self.pinned.as_ref().unwrap_or(&self.target);
        let query: Function = Reflect::get(target, &"query".into())
            .map_err(js_err)?
            .dyn_into()
            .map_err(js_err)?;
        let args = Array::new();
        for p in params {
            args.push(&param(&p.value));
        }
        let promise: Promise = query
            .call3(
                target,
                &JsValue::from_str(sql),
                &args,
                &JsValue::from_bool(returning),
            )
            .map_err(js_err)?
            .dyn_into()
            .map_err(js_err)?;
        Ok(SendWrapper::new(runtime::await_js(promise)))
    }

    async fn run(
        &self,
        sql: String,
        params: Vec<TypedValue>,
        ret: Ret,
    ) -> toasty_core::Result<ExecResponse> {
        let returning = !matches!(ret, Ret::Count);
        let sql = cast_params(&sql, &params);
        let fut = self.call(&sql, &params, returning)?;
        let result = fut.await;
        let rows = match result {
            Ok(v) => SendWrapper::new(v),
            Err(e) => return Err(js_err(e)),
        };
        if let Ret::Count = ret {
            return Ok(ExecResponse::count(rows.as_f64().unwrap_or(0.0) as u64));
        }
        let rows: Array = rows.take().dyn_into().map_err(js_err)?;
        let mut out = Vec::with_capacity(rows.length() as usize);
        for row in rows.iter() {
            let row: Array = row.dyn_into().map_err(js_err)?;
            let mut values = Vec::with_capacity(row.length() as usize);
            for (i, v) in row.iter().enumerate() {
                let ty = match &ret {
                    Ret::Types(tys) => tys.get(i),
                    _ => None,
                };
                values.push(cell(v, ty)?);
            }
            out.push(Ok(ValueRecord::from_vec(values)));
        }
        Ok(ExecResponse::value_stream(stmt::ValueStream::from_iter(
            out.into_iter(),
        )))
    }
}

#[async_trait]
impl Connection for JsConnection {
    async fn exec(
        &mut self,
        schema: &Arc<Schema>,
        op: Operation,
    ) -> toasty_core::Result<ExecResponse> {
        let serializer = sql::Serializer::postgresql(&schema.db);
        let (statement, params, ret_tys) = match op {
            Operation::Transaction(t) => {
                let text = serializer.serialize_transaction(&t);
                if matches!(t, Transaction::Start { .. }) {
                    self.pin().await?;
                }
                let result = self.run(text, vec![], Ret::Count).await;
                if matches!(t, Transaction::Commit | Transaction::Rollback) || result.is_err() && matches!(t, Transaction::Start { .. }) {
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
        let ret = if statement.returning_len().is_some() {
            Ret::Types(ret_tys.unwrap_or_default())
        } else {
            Ret::Count
        };
        self.run(text, params, ret).await
    }

    async fn push_schema(&mut self, _schema: &Schema) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature(
            "push_schema on the JS driver",
        ))
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        Ok(vec![])
    }

    async fn apply_migration(
        &mut self,
        _id: u64,
        _name: &str,
        _m: &Migration,
    ) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature(
            "migrations on the JS driver",
        ))
    }
}
