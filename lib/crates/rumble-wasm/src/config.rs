//! Reads the config objects of `r.queryField`, `r.inputType` and friends as
//! users write them. `place` names the config in the errors.

use js_sys::{Array, Function};
use rumble_core::types::TypedName;
use wasm_bindgen::prelude::*;

use crate::errors::setup_error;
use crate::js::{entries, get, json_text, text};
use crate::options::known::check_names;
use crate::setup::Scalars;

/// The GraphQL type of a type definition, `"Int"`, `["Int"]`, a scalar of the
/// app or `{ type, nullable }`: required unless `nullable`, list items too
/// (`["Int"]` is `[Int!]!`).
pub(crate) fn graphql_type(def: &JsValue, place: &str, scalars: &Scalars) -> Result<String, JsValue> {
    let (ty, nullable) = if def.is_object() && !Array::is_array(def) && scalars.read(def)?.is_none() {
        (get(def, "type")?, get(def, "nullable")?.is_truthy())
    } else {
        (def.clone(), false)
    };

    let base = if let Some(item) = list_item(&ty) {
        format!("[{}]", graphql_type(&item, place, scalars)?)
    } else if let Some(name) = scalars.read(&ty)? {
        name
    } else {
        ty.as_string().filter(|name| is_name(name)).ok_or_else(|| {
            setup_error(format!(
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

/// The arguments of a field, or the fields of a type.
pub(crate) fn typed_names(defs: &JsValue, place: &str, scalars: &Scalars) -> Result<Vec<TypedName>, JsValue> {
    entries(defs)
        .into_iter()
        .map(|(name, def)| {
            if def.is_object() && !Array::is_array(&def) && scalars.read(&def)?.is_none() {
                check_names(&def, &format!("{place} \"{name}\""), &["type", "nullable", "description"])?;
            }

            let ty = graphql_type(&def, &format!("{place} \"{name}\""), scalars)?;
            Ok(TypedName { description: text(&def, "description")?, name, ty })
        })
        .collect()
}

fn is_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// The function `key` of a config, which has to be there.
pub(crate) fn function(config: &JsValue, key: &str, place: &str) -> Result<Function, JsValue> {
    optional_function(config, key, place)?.ok_or_else(|| setup_error(format!("{place} needs a `{key}` function")))
}

pub(crate) fn optional_function(config: &JsValue, key: &str, place: &str) -> Result<Option<Function>, JsValue> {
    let value = get(config, key)?;
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }

    let wrong = |value| setup_error(format!("`{key}` of {place} has to be a function, got {}", json_text(&value)));
    value.dyn_into().map(Some).map_err(wrong)
}

/// The list of strings `key` of a config.
pub(crate) fn strings(config: &JsValue, key: &str, place: &str) -> Result<Vec<String>, JsValue> {
    let value = get(config, key)?;
    let texts = value.dyn_ref::<Array>().and_then(|items| items.iter().map(|item| item.as_string()).collect());
    texts.ok_or_else(|| setup_error(format!("{place} needs a list of strings as `{key}`, got {}", json_text(&value))))
}
