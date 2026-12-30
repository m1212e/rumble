//! The app's own scalars, which TypeScript makes with `scalar()`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Function, Reflect};
use rumble::engine::scalars::built_in;
use rumble::engine::types::{Codec, ScalarType};
use serde_json::{Value as Json, json};
use wasm_bindgen::prelude::*;

use super::codecs::{codec, holding};
use super::held;
use crate::config::optional_function;
use crate::convert::js_to_json;
use crate::errors::setup_error;
use crate::js;

/// The scalars by name, each with the object it was read from. One is added
/// where the app uses it: as the type of a column, an argument or a field.
#[derive(Clone, Default)]
pub(crate) struct Scalars(Rc<RefCell<HashMap<String, Known>>>);

struct Known {
    /// What `scalar()` returned.
    object: JsValue,

    parse: Function,
    serialize: Option<Function>,

    /// As columns use it, whose values are JSON.
    ty: ScalarType,
}

impl Scalars {
    /// The name of the scalar `ty`; `None` when it is something else.
    pub(crate) fn read(&self, ty: &JsValue) -> Result<Option<String>, JsValue> {
        if !ty.is_object() || !Reflect::has(ty, &"parse".into())? {
            return Ok(None);
        }

        let Some(name) = js::text(ty, "name")? else { return Ok(None) };
        let known = self.0.borrow().get(&name).map(|known| known.object == *ty);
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

        let serialize = optional_function(ty, "serialize", &place)?;
        let scalar = ScalarType {
            name: name.clone(),
            description: js::text(ty, "description")?,
            parse: Some(codec(parse.clone())),
            serialize: serialize.clone().map(codec),
            json_schema: json_schema(ty)?,
        };

        self.0.borrow_mut().insert(name.clone(), Known { object: ty.clone(), parse, serialize, ty: scalar });
        Ok(Some(name))
    }

    /// Clients get what a column of the type `sql` holds, unless the scalar
    /// converts it or says itself what its values look like.
    pub(crate) fn describe_by_column(&self, name: &str, sql: &str) {
        if let Some(Known { ty: scalar, .. }) = self.0.borrow_mut().get_mut(name)
            && scalar.serialize.is_none()
        {
            scalar.json_schema.get_or_insert_with(|| json!({ "type": json_type(sql) }));
        }
    }

    /// Those read so far, for columns.
    pub(crate) fn types(&self) -> HashMap<String, ScalarType> {
        self.0.borrow().iter().map(|(name, known)| (name.clone(), known.ty.clone())).collect()
    }

    /// The same for arguments and fields, whose values may be anything.
    /// Results are serialized before the engine gets them, see [`Results`](super::Results).
    pub(super) fn types_of_fields(&self) -> HashMap<String, ScalarType> {
        let of_field = |known: &Known| ScalarType {
            parse: Some(holding(known.parse.clone())),
            serialize: known.serialize.as_ref().map(|_| Arc::new(held::delivered) as Codec),
            ..known.ty.clone()
        };

        self.0.borrow().iter().map(|(name, known)| (name.clone(), of_field(known))).collect()
    }

    /// The names of those with a `serialize`.
    pub(super) fn serialized(&self) -> HashSet<String> {
        let scalars = self.0.borrow();
        scalars.iter().filter(|(_, known)| known.serialize.is_some()).map(|(name, _)| name.clone()).collect()
    }

    /// Calls the `serialize` of a scalar that has one.
    pub(super) fn serialize(&self, name: &str, value: &JsValue) -> Result<JsValue, JsValue> {
        let serialize = self.0.borrow().get(name).and_then(|known| known.serialize.clone());
        serialize.map_or_else(|| Ok(value.clone()), |serialize| serialize.call1(&JsValue::NULL, value))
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
