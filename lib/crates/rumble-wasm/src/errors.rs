//! Errors on their way between JavaScript and the engine.
//!
//! What a client may see is a `RumbleError` in JS and a plain
//! [`rumble::engine::Error`] in Rust. Anything else is internal: the engine
//! reports it and answers "Unexpected error.".

use std::cell::RefCell;
use std::fmt::Display;

use js_sys::{Array, Function, Object, Reflect};
use rumble::engine::{Error, ErrorCode};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;

use crate::js;

thread_local! {
    static ERROR_CLASS: RefCell<Option<Function>> = const { RefCell::new(None) };
}

/// Sets the class of the errors meant for clients: `new RumbleError(message, { code })`.
#[wasm_bindgen(js_name = provideErrorClass)]
pub fn provide_error_class(class: Function) {
    ERROR_CLASS.set(Some(class));
}

/// A plain JS `Error`, which clients don't get to see.
pub(crate) fn err(e: impl Display) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

/// A mistake in the setup, as a `RumbleError`.
pub(crate) fn setup_error(message: impl Display) -> JsValue {
    rumble_err(Error::new(format!("rumble: {message}")))
}

/// A rumble error as a JS error: client-facing ones are `RumbleError`s, so
/// they stay unmasked when a resolver lets them through.
pub(crate) fn rumble_err(e: Error) -> JsValue {
    let class = ERROR_CLASS.with_borrow(Clone::clone).filter(|_| !e.is_internal());
    let client_error = class.and_then(|class| {
        let options = Object::new();
        if let Some(code) = e.code() {
            js::set(&options, "code", &code.name().into());
        }

        if !e.columns().is_empty() {
            js::set(&options, "columns", &e.columns().iter().map(JsValue::from).collect::<Array>());
        }

        if let Some(cause) = std::error::Error::source(&e) {
            js::set(&options, "cause", &err(cause));
        }

        Reflect::construct(&class, &Array::of2(&e.message().into(), &options)).ok()
    });

    client_error.unwrap_or_else(|| err(e))
}

/// What the app's code threw, kept for the log.
#[derive(Debug)]
struct Thrown(SendWrapper<JsValue>);

impl Display for Thrown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&error_text(&self.0))
    }
}

impl std::error::Error for Thrown {}

/// What the app's code threw to cause `e`, with its stack.
pub(crate) fn thrown(e: &Error) -> Option<JsValue> {
    Some((*std::error::Error::source(e)?.downcast_ref::<Thrown>()?.0).clone())
}

/// What JS threw as a rumble error, see the [module docs](self).
pub(crate) fn js_error(e: JsValue) -> Error {
    let message = error_text(&e);
    if !is_rumble_error(&e) {
        return Error::internal(message).with_cause(Thrown(SendWrapper::new(e)));
    }

    let code = js::text(&e, "code").ok().flatten().and_then(|code| ErrorCode::from_name(&code));
    let columns = js::get(&e, "columns").ok().filter(Array::is_array);
    let columns = columns.map(|columns| Array::from(&columns).iter().filter_map(|c| c.as_string()).collect());
    let error = Error::new(message).with_columns(columns.unwrap_or_default());
    match code {
        Some(code) => error.with_code(code),
        None => error,
    }
}

/// The message of what JS threw, which may be any value.
pub(crate) fn error_text(e: &JsValue) -> String {
    let message = js::text(e, "message").ok().flatten();
    message.or_else(|| e.as_string()).unwrap_or_else(|| format!("{e:?}"))
}

/// Whether `e` is a `RumbleError`: an instance of the class or of one that
/// extends it, or one of another copy of rumble, known by its name.
fn is_rumble_error(e: &JsValue) -> bool {
    let instance = ERROR_CLASS.with_borrow(|class| {
        let prototype = Reflect::get(class.as_ref()?, &"prototype".into()).ok()?;
        Some(prototype.dyn_ref::<Object>()?.is_prototype_of(e))
    });

    instance == Some(true) || js::text(e, "name").ok().flatten().as_deref() == Some("RumbleError")
}
