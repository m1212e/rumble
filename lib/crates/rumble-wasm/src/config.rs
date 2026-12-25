//! Reads the config objects of `r.queryField`, `r.inputType` and friends as
//! users write them.

use super::*;

/// A property; `undefined` for values that are no objects.
pub(crate) fn get(config: &JsValue, key: &str) -> Result<JsValue, JsValue> {
    if !config.is_object() {
        return Ok(JsValue::UNDEFINED);
    }

    Reflect::get(config, &JsValue::from_str(key))
}

pub(crate) fn text(config: &JsValue, key: &str) -> Result<Option<String>, JsValue> {
    Ok(get(config, key)?.as_string())
}

/// The entries of a plain object; none for other values.
pub(crate) fn entries(object: &JsValue) -> Vec<(String, JsValue)> {
    if !object.is_object() {
        return vec![];
    }

    js_sys::Object::entries(object.unchecked_ref())
        .iter()
        .map(|entry| {
            let entry: Array = entry.unchecked_into();
            (entry.get(0).as_string().unwrap_or_default(), entry.get(1))
        })
        .collect()
}

/// The GraphQL type of a type definition, `"Int"`, `["Int"]` or
/// `{ type, nullable }`: required unless `nullable`, list items too
/// (`["Int"]` is `[Int!]!`). `place` names it in the error.
pub(crate) fn graphql_type(def: &JsValue, place: &str) -> Result<String, JsValue> {
    let (ty, nullable) = if def.is_object() && !Array::is_array(def) {
        (get(def, "type")?, get(def, "nullable")?.is_truthy())
    } else {
        (def.clone(), false)
    };

    let base = if let Some(item) = list_item(&ty) {
        format!("[{}]", graphql_type(&item, place)?)
    } else {
        ty.as_string().filter(|name| is_name(name)).ok_or_else(|| {
            refused(format!(
                "{place} has an invalid type {}: use a scalar name like \"String\", a type rumble returned, or [type] for a list",
                json_text(&ty)
            ))
        })?
    };

    Ok(if nullable { base } else { base + "!" })
}

/// The `T` of `[T]`.
pub(crate) fn list_item(ty: &JsValue) -> Option<JsValue> {
    ty.dyn_ref::<Array>().filter(|list| list.length() == 1).map(|list| list.get(0))
}

/// The names and GraphQL types of arguments or fields.
pub(crate) fn typed_names(defs: &JsValue, place: &str) -> Result<Vec<(String, String)>, JsValue> {
    entries(defs)
        .into_iter()
        .map(|(name, def)| {
            let ty = graphql_type(&def, &format!("{place} \"{name}\""))?;
            Ok((name, ty))
        })
        .collect()
}

fn is_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// A value for an error message.
pub(crate) fn json_text(value: &JsValue) -> String {
    js_sys::JSON::stringify(value).ok().and_then(|s| s.as_string()).unwrap_or_else(|| "undefined".into())
}

/// A mistake in the setup, as a `RumbleError`.
pub(crate) fn refused(message: impl std::fmt::Display) -> JsValue {
    rumble_err(rumble::Error::new(format!("rumble: {message}")))
}

/// An object that asks `get(target, name, object)` for the names it does not
/// have: its prototype is a proxy, so names it has cost nothing extra.
pub(crate) fn object_with_fallback(
    get: impl Fn(JsValue, JsValue, JsValue) -> Result<JsValue, JsValue> + 'static,
) -> JsValue {
    let get = Closure::<dyn Fn(JsValue, JsValue, JsValue) -> Result<JsValue, JsValue>>::new(get);
    let handler = js_sys::Object::new();
    let _ = Reflect::set(&handler, &"get".into(), &get.into_js_value());
    let prototype = js_sys::Proxy::new(&js_sys::Object::new(), &handler);
    js_sys::Object::create(prototype.unchecked_ref::<js_sys::Object>()).into()
}
