//! The rumble engine for JavaScript hosts.
//!
//! Filters mirror Toasty's builder call for call: `path("posts",
//! ["ownerId"]).eq(1)` builds the same expression as
//! `Post::fields().owner_id().eq(1)` in Rust. Filters stay in Rust; JS holds
//! handles to them, so there is no wire format.

mod abilities;
mod columns;
mod config;
mod driver;
mod engine;
mod filters;
mod grants;
mod host;
mod options;
mod pubsub;
mod runtime;
mod setup;
mod tools;
mod tracing_js;
mod transport;
mod where_object;

pub use abilities::*;
pub use columns::*;
pub use engine::*;
pub use filters::*;
pub use options::*;
pub use setup::*;
pub use tools::*;
pub use transport::*;

use std::cell::{OnceCell, RefCell, RefMut};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::StreamExt;
use js_sys::{Array, Function, Promise, Reflect};
use rumble::filter::{self, Op, Target};
use rumble::meta::Meta;
use rumble::{
    BoxFuture, Builder, Catalog, CountConfig, CustomField, Grant, ObjectConfig, Outcome, Output, QueryConfig,
    ResolveParams, Rule,
};
use send_wrapper::SendWrapper;
use serde::Deserialize;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path};
use wasm_bindgen::prelude::*;

fn err(e: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

fn js_to_json(v: &JsValue) -> Result<serde_json::Value, JsValue> {
    if v.is_undefined() {
        return Ok(serde_json::Value::Null);
    }

    // the values of most filters: no detour over JSON text
    if let Some(text) = v.as_string() {
        return Ok(serde_json::Value::String(text));
    }

    if let Some(flag) = v.as_bool() {
        return Ok(serde_json::Value::Bool(flag));
    }

    if v.is_bigint() {
        let digits = host::js_text(v)?;
        return Ok(digits.parse::<i64>().map_or(serde_json::Value::String(digits), Into::into));
    }

    if let Ok(text) = js_sys::JSON::stringify(v) {
        return serde_json::from_str(&text.as_string().unwrap_or_else(|| "null".into())).map_err(err);
    }

    // bigints inside; whatever else JSON can't hold throws again
    stringify_bigints(v)?;
    match v.dyn_ref::<Array>() {
        Some(items) => items.iter().map(|item| js_to_json(&item)).collect(),
        None => {
            let fields = config::entries(v).into_iter().filter(|(_, v)| !v.is_undefined() && !v.is_function());
            fields.map(|(name, value)| Ok((name, js_to_json(&value)?))).collect()
        }
    }
}

/// `JSON.stringify`, which also takes bigints; `null` for what JSON leaves out.
fn js_to_text(v: &JsValue) -> Result<String, JsValue> {
    let text = js_sys::JSON::stringify(v).or_else(|_| stringify_bigints(v))?;
    Ok(text.as_string().unwrap_or_else(|| "null".into()))
}

/// `JSON.stringify` with bigints, which JSON doesn't have, as text.
fn stringify_bigints(v: &JsValue) -> Result<js_sys::JsString, JsValue> {
    let replacer = Closure::<dyn Fn(JsValue, JsValue) -> Result<JsValue, JsValue>>::new(|_, value: JsValue| {
        if value.is_bigint() { host::js_text(&value).map(Into::into) } else { Ok(value) }
    });

    js_sys::JSON::stringify_with_replacer(v, replacer.as_ref())
}

fn json_to_js(v: &serde_json::Value) -> Result<JsValue, JsValue> {
    js_sys::JSON::parse(&v.to_string())
}

thread_local! {
    static ERROR_CLASS: RefCell<Option<Function>> = const { RefCell::new(None) };
}

/// Sets the class of the errors meant for clients: `new RumbleError(message, { code })`.
#[wasm_bindgen(js_name = provideErrorClass)]
pub fn provide_error_class(class: Function) {
    ERROR_CLASS.set(Some(class));
}

/// A rumble error as a JS error: client-facing ones are `RumbleError`s, so
/// they stay unmasked when a resolver lets them through.
fn rumble_err(e: rumble::Error) -> JsValue {
    let class = ERROR_CLASS.with_borrow(Clone::clone).filter(|_| !e.is_internal());
    let client_error = class.and_then(|class| {
        let options = js_sys::Object::new();
        if let Some(code) = e.code() {
            Reflect::set(&options, &"code".into(), &code.name().into()).ok()?;
        }

        Reflect::construct(&class, &Array::of2(&e.message().into(), &options)).ok()
    });

    client_error.unwrap_or_else(|| err(e))
}

/// Whether `e` is a `RumbleError`: an instance of the class or of one that
/// extends it, or one of another copy of rumble, known by its name.
fn is_rumble_error(e: &JsValue) -> bool {
    let instance = ERROR_CLASS.with_borrow(|class| {
        let prototype = Reflect::get(class.as_ref()?, &"prototype".into()).ok()?;
        Some(prototype.dyn_ref::<js_sys::Object>()?.is_prototype_of(e))
    });

    instance == Some(true) || config::text(e, "name").ok().flatten().as_deref() == Some("RumbleError")
}

fn js_error(e: JsValue) -> rumble::Error {
    let text = |key| config::text(&e, key).ok().flatten();
    let msg = text("message").or_else(|| e.as_string()).unwrap_or_else(|| format!("{e:?}"));

    // a RumbleError is meant for the client, anything else is masked in production
    if !is_rumble_error(&e) {
        return rumble::Error::internal(msg);
    }

    match text("code").and_then(|code| rumble::ErrorCode::from_name(&code)) {
        Some(code) => rumble::Error::new(msg).with_code(code),
        None => rumble::Error::new(msg),
    }
}

type Ctx = SendWrapper<JsValue>;

fn ctx_js(ctx: &rumble::Ctx) -> JsValue {
    ctx.downcast_ref::<Ctx>().map(|c| (**c).clone()).unwrap_or(JsValue::UNDEFINED)
}

/// Calls a JS function and awaits its result if it is a promise, or an object
/// to `await` like one (a Drizzle query).
async fn call_js(f: &Function, args: &Array) -> Result<JsValue, JsValue> {
    let result = f.apply(&JsValue::UNDEFINED, args)?;
    if result.is_instance_of::<Promise>() {
        return runtime::await_js(result.unchecked_into()).await;
    }

    if result.is_object() && Reflect::get(&result, &JsValue::from_str("then"))?.is_function() {
        return runtime::await_js(Promise::resolve(&result)).await;
    }

    Ok(result)
}

fn boxed<T: 'static>(f: impl std::future::Future<Output = T> + 'static) -> BoxFuture<T> {
    Box::pin(SendWrapper::new(f))
}

/// Normalizes an email address the way the `EmailAddress` scalar does. Use it
/// for values that don't come in through the API, like OIDC claims. Throws a
/// `RumbleError` when the address is invalid.
///
/// @example
/// ```ts
/// const email = normalizeEmailAddress(claims.email);
/// ```
#[wasm_bindgen(js_name = normalizeEmailAddress)]
pub fn normalize_email_address(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    rumble::scalars::normalize_email_address(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a phone number the way the `PhoneNumber` scalar does. Throws a
/// `RumbleError` when the number is invalid.
#[wasm_bindgen(js_name = normalizePhoneNumber)]
pub fn normalize_phone_number(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    rumble::scalars::normalize_phone_number(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a person's name the way the `PersonName` scalar does. Throws a
/// `RumbleError` when the name is invalid.
#[wasm_bindgen(js_name = normalizePersonName)]
pub fn normalize_person_name(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    rumble::scalars::normalize_person_name(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a postal address the way the `AddressInput` type does. Throws a
/// `RumbleError` naming every invalid field.
#[wasm_bindgen(js_name = parseAddressInput, unchecked_return_type = "NormalizedAddress")]
pub fn parse_address_input(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<JsValue, JsValue> {
    let address = rumble::scalars::parse_address_input(&js_to_json(&value)?).map_err(rumble_err)?;
    json_to_js(&serde_json::to_value(address).map_err(err)?)
}
