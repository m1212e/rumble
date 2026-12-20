//! The rumble engine for JavaScript hosts.
//!
//! Filters mirror Toasty's builder call for call: `path("posts",
//! ["ownerId"]).eq(1)` builds the same expression as
//! `Post::fields().owner_id().eq(1)` in Rust. Filters stay in Rust; JS holds
//! handles to them, so there is no wire format.

mod driver;
mod runtime;
mod tracing_js;
mod builder;
mod engine;
mod filters;

pub use builder::*;
pub use engine::*;
pub use filters::*;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function, Promise, Reflect};
use rumble::filter::{self, Op, Target};
use rumble::{
    BoxFuture, Builder, Catalog, CountConfig, CustomField, Grant, ObjectConfig, Outcome, Output,
    QueryConfig, ResolveParams, Rule,
};
use futures_util::StreamExt;
use send_wrapper::SendWrapper;
use toasty_core::stmt::{Expr, Path};
use wasm_bindgen::convert::TryFromJsValue;
use wasm_bindgen::prelude::*;

fn err(e: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

fn js_to_json(v: &JsValue) -> Result<serde_json::Value, JsValue> {
    if v.is_undefined() {
        return Ok(serde_json::Value::Null);
    }
    let s = js_sys::JSON::stringify(v)?
        .as_string()
        .unwrap_or_else(|| "null".into());
    serde_json::from_str(&s).map_err(err)
}

fn json_to_js(v: &serde_json::Value) -> Result<JsValue, JsValue> {
    js_sys::JSON::parse(&v.to_string())
}

/// A rumble error as a JS error: client-facing ones are `RumbleError`s, so
/// they stay unmasked when a resolver lets them through.
fn rumble_err(e: rumble::Error) -> JsValue {
    let error = js_sys::Error::new(e.message());
    if !e.is_internal() {
        error.set_name("RumbleError");
    }
    if let Some(code) = e.code() {
        let _ = Reflect::set(&error, &JsValue::from_str("code"), &JsValue::from_str(code));
    }
    error.into()
}

fn js_error(e: JsValue) -> rumble::Error {
    let msg = Reflect::get(&e, &JsValue::from_str("message"))
        .ok()
        .and_then(|m| m.as_string())
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"));
    // a RumbleError is meant for the client, anything else is masked in production
    let safe = Reflect::get(&e, &JsValue::from_str("name")).ok().and_then(|n| n.as_string()).as_deref()
        == Some("RumbleError");
    if !safe {
        return rumble::Error::internal(msg);
    }
    // `new RumbleError(message, { code: "NOT_FOUND" })` picks the HTTP status over REST
    let code = Reflect::get(&e, &JsValue::from_str("code")).ok().and_then(|c| c.as_string());
    match code.as_deref().and_then(rumble::Error::known_code) {
        Some(code) => rumble::Error::new(msg).with_code(code),
        None => rumble::Error::new(msg),
    }
}

type Ctx = SendWrapper<JsValue>;

fn ctx_js(ctx: &rumble::Ctx) -> JsValue {
    ctx.downcast_ref::<Ctx>()
        .map(|c| (**c).clone())
        .unwrap_or(JsValue::UNDEFINED)
}

/// Calls a JS function and awaits its result if it is a promise.
async fn call_js(f: &Function, args: &Array) -> Result<JsValue, JsValue> {
    let result = f.apply(&JsValue::UNDEFINED, args)?;
    if result.is_instance_of::<Promise>() {
        runtime::await_js(result.unchecked_into()).await
    } else {
        Ok(result)
    }
}

fn boxed<T: 'static>(f: impl std::future::Future<Output = T> + 'static) -> BoxFuture<T> {
    Box::pin(SendWrapper::new(f))
}


fn scalar_err(e: rumble::Error) -> JsValue {
    err(e.message())
}

/// Packs change announcements into as few broker messages as fit:
/// `<instance>:<change>\n<change>…`, same model changes merged.
#[wasm_bindgen(js_name = packChanges)]
pub fn pack_changes(instance: &str, changes: Vec<String>) -> Vec<String> {
    rumble::pubsub::pack(instance, changes)
}

/// Validates an email address and lowercases it, as the `EmailAddress` scalar does.
#[wasm_bindgen(js_name = scalarEmailAddress)]
pub fn normalize_email_address(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_email_address(&js_to_json(&value)?).map_err(scalar_err)
}

/// Validates a phone number and returns its E.164 form, as the `PhoneNumber` scalar does.
#[wasm_bindgen(js_name = scalarPhoneNumber)]
pub fn normalize_phone_number(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_phone_number(&js_to_json(&value)?).map_err(scalar_err)
}

/// Normalizes and validates a person's name, as the `PersonName` scalar does.
#[wasm_bindgen(js_name = scalarPersonName)]
pub fn normalize_person_name(value: JsValue) -> Result<String, JsValue> {
    rumble::scalars::normalize_person_name(&js_to_json(&value)?).map_err(scalar_err)
}

/// Normalizes and validates an address, as the `AddressInput` type does.
#[wasm_bindgen(js_name = scalarAddressInput)]
pub fn parse_address_input(value: JsValue) -> Result<JsValue, JsValue> {
    let address = rumble::scalars::parse_address_input(&js_to_json(&value)?).map_err(scalar_err)?;
    json_to_js(&serde_json::to_value(address).map_err(err)?)
}

