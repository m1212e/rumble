//! JavaScript values in general: reading and making objects.

use std::ops::Deref;

use js_sys::{Array, Function, Object, Proxy, Reflect};
use send_wrapper::SendWrapper;
use serde::{Deserialize, Deserializer};
use wasm_bindgen::prelude::*;

/// A JS value kept as it is, e.g. a callback. Doesn't work inside
/// `#[serde(flatten)]` or `#[serde(untagged)]`, which copy the value first.
#[derive(Clone)]
pub struct Js<T>(SendWrapper<T>);

impl<'de, T: JsCast> Deserialize<'de> for Js<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        serde_wasm_bindgen::preserve::deserialize(de).map(Js::new)
    }
}

impl<T> Js<T> {
    pub(crate) fn new(value: T) -> Self {
        Js(SendWrapper::new(value))
    }
}

impl<T> Deref for Js<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// A property; `undefined` for values that are no objects.
pub(crate) fn get(object: &JsValue, key: &str) -> Result<JsValue, JsValue> {
    if !object.is_object() {
        return Ok(JsValue::UNDEFINED);
    }

    Reflect::get(object, &JsValue::from_str(key))
}

/// Whether an object has a property, even one that is `undefined`.
pub(crate) fn has(object: &JsValue, key: &str) -> Result<bool, JsValue> {
    Reflect::has(object, &JsValue::from_str(key))
}

/// Whether `object` is one that only holds entries: no class made it, unlike
/// a promise or a `Map`, whose content is not in its entries.
pub(crate) fn is_plain(object: &JsValue) -> bool {
    let prototype = |of: &JsValue| JsValue::from(Object::get_prototype_of(of));
    let class = prototype(object);
    // `Object.prototype` is the end of the chain, whichever realm it is from
    class.is_null() || prototype(&class).is_null()
}

/// A property that is a string.
pub(crate) fn text(object: &JsValue, key: &str) -> Result<Option<String>, JsValue> {
    Ok(get(object, key)?.as_string())
}

/// A property that is a function. A getter that throws counts as none.
pub(crate) fn method(object: &JsValue, name: &str) -> Option<Function> {
    get(object, name).ok()?.dyn_into().ok()
}

/// The entries of a plain object; none for other values.
pub(crate) fn entries(object: &JsValue) -> Vec<(String, JsValue)> {
    if !object.is_object() {
        return vec![];
    }

    Object::entries(object.unchecked_ref())
        .iter()
        .map(|entry| {
            let entry: Array = entry.unchecked_into();
            (entry.get(0).as_string().unwrap_or_default(), entry.get(1))
        })
        .collect()
}

/// A plain object with these entries.
pub(crate) fn object<K: AsRef<str>>(entries: &[(K, JsValue)]) -> Object {
    let object = Object::new();
    for (name, value) in entries {
        set(&object, name.as_ref(), value);
    }

    object
}

/// Sets a property of an object we made, which can't fail.
pub(crate) fn set(object: &Object, name: &str, value: &JsValue) {
    let _ = Reflect::set(object, &name.into(), value);
}

/// A value for an error message.
pub(crate) fn json_text(value: &JsValue) -> String {
    js_sys::JSON::stringify(value).ok().and_then(|s| s.as_string()).unwrap_or_else(|| "undefined".into())
}

/// An environment variable, where the runtime has them.
pub(crate) fn env(name: &str) -> Option<String> {
    let process = get(&js_sys::global(), "process").ok()?;
    text(&get(&process, "env").ok()?, name).ok()?
}

/// An object that asks `get(target, name, object)` for the names it does not
/// have: its prototype is a proxy, so names it has cost nothing extra.
pub(crate) fn object_with_fallback(
    get: impl Fn(JsValue, JsValue, JsValue) -> Result<JsValue, JsValue> + 'static,
) -> JsValue {
    let get = Closure::<dyn Fn(JsValue, JsValue, JsValue) -> Result<JsValue, JsValue>>::new(get);
    let handler = object(&[("get", get.into_js_value())]);
    let prototype = Proxy::new(&Object::new(), &handler);
    Object::create(prototype.unchecked_ref::<Object>()).into()
}
