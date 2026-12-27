//! The app's own scalars, which TypeScript makes with `scalar()`.

use std::cell::RefCell;
use std::collections::HashMap;

use js_sys::Reflect;
use rumble_core::scalars::built_in;
use rumble_core::types::ScalarType;
use serde_json::{Value as Json, json};
use wasm_bindgen::prelude::*;

use super::codecs::codec;
use crate::config::optional_function;
use crate::convert::js_to_json;
use crate::errors::setup_error;
use crate::js;

/// The scalars by name, each with the object it was read from. One is added
/// where the app uses it: as the type of a column, an argument or a field.
#[derive(Default)]
pub(crate) struct Scalars(RefCell<HashMap<String, (JsValue, ScalarType)>>);

impl Scalars {
    /// The name of the scalar `ty`; `None` when it is something else.
    pub(crate) fn read(&self, ty: &JsValue) -> Result<Option<String>, JsValue> {
        if !ty.is_object() || !Reflect::has(ty, &"parse".into())? {
            return Ok(None);
        }

        let Some(name) = js::text(ty, "name")? else { return Ok(None) };
        let known = self.0.borrow().get(&name).map(|(known, _)| known == ty);
        match known {
            Some(true) => return Ok(Some(name)),
            Some(false) => return Err(setup_error(format!("two scalars are called \"{name}\", rename one of them"))),
            None => {}
        }

        if built_in().any(|scalar| scalar.name == name) {
            return Err(setup_error(format!("\"{name}\" is a built-in scalar, name yours differently")));
        }

        let place = format!("scalar \"{name}\"");
        let parse = optional_function(ty, "parse", &place)?.ok_or_else(|| {
            setup_error(format!(
                "{place} needs a `parse` function: it checks input values and gives the scalar its type"
            ))
        })?;

        let scalar = ScalarType {
            name: name.clone(),
            description: js::text(ty, "description")?,
            parse: Some(codec(parse)),
            serialize: optional_function(ty, "serialize", &place)?.map(codec),
            json_schema: json_schema(ty)?,
        };

        self.0.borrow_mut().insert(name.clone(), (ty.clone(), scalar));
        Ok(Some(name))
    }

    /// Clients get what a column of the type `sql` holds, unless the scalar
    /// converts it or says itself what its values look like.
    pub(crate) fn describe_by_column(&self, name: &str, sql: &str) {
        if let Some((_, scalar)) = self.0.borrow_mut().get_mut(name)
            && scalar.serialize.is_none()
        {
            scalar.json_schema.get_or_insert_with(|| json!({ "type": json_type(sql) }));
        }
    }

    /// Those read so far.
    pub(crate) fn types(&self) -> HashMap<String, ScalarType> {
        self.0.borrow().iter().map(|(name, (_, scalar))| (name.clone(), scalar.clone())).collect()
    }
}

fn json_schema(scalar: &JsValue) -> Result<Option<Json>, JsValue> {
    let schema = js::get(scalar, "jsonSchema")?;
    if schema.is_undefined() { Ok(None) } else { js_to_json(&schema).map(Some) }
}

/// The JSON type of what a scalar's column holds, a text or a number.
fn json_type(sql: &str) -> &'static str {
    match sql.trim_end_matches("[]") {
        "smallint" | "integer" => "integer",
        "real" | "double precision" => "number",
        _ => "string",
    }
}
