//! What resolvers return, as the JSON the engine goes on with. `serialize` of
//! the app's scalars gets the value itself, which JSON may not have.

use std::collections::HashSet;

use js_sys::Array;
use rumble_core::types::{Shape, Types, shape};
use serde_json::Value as Json;
use wasm_bindgen::prelude::*;

use super::held;
use super::scalars::Scalars;
use crate::convert::js_to_json;
use crate::errors::{err, js_error};
use crate::js;

/// Deeper data can only be one that contains itself.
const MAX_DEPTH: usize = 100;

pub(crate) struct Results {
    types: Types,
    scalars: Scalars,

    /// The types with a scalar somewhere in them that has a `serialize`.
    converted: HashSet<String>,
}

impl Results {
    pub(super) fn new(types: &Types, scalars: Scalars) -> Self {
        let mut converted = scalars.serialized();

        loop {
            let known = converted.len();
            for object in types.objects.values() {
                if object.fields.iter().any(|field| converted.contains(innermost(&field.ty))) {
                    converted.insert(object.name.clone());
                }
            }

            if converted.len() == known {
                return Self { types: types.clone(), scalars, converted };
            }
        }
    }

    /// The result `value` of a field of the type `ty`.
    pub(crate) fn read(&self, ty: &str, value: &JsValue) -> Result<Json, JsValue> {
        self.read_at(ty, value, 0)
    }

    fn read_at(&self, ty: &str, value: &JsValue, depth: usize) -> Result<Json, JsValue> {
        if value.is_null() || value.is_undefined() || !self.converted.contains(innermost(ty)) {
            return js_to_json(value);
        }

        if depth > MAX_DEPTH {
            return Err(err("rumble: a resolver returned data that contains itself"));
        }

        match (shape(ty), value.dyn_ref::<Array>()) {
            (Shape::List(item), Some(items)) => {
                items.iter().map(|value| self.read_at(item, &value, depth + 1)).collect()
            }
            // the engine says what is wrong with it
            (Shape::List(_), None) => js_to_json(value),
            (Shape::Named(name), _) => match self.types.objects.get(name) {
                Some(object) => {
                    let fields = object.fields.iter();
                    let read = |name: &str, ty: &str| self.read_at(ty, &js::get(value, name)?, depth + 1);
                    fields.map(|field| Ok((field.name.clone(), read(&field.name, &field.ty)?))).collect()
                }
                None => Ok(self.serialized(name, value)),
            },
        }
    }

    /// A failure only counts where a client asked for the value.
    fn serialized(&self, scalar: &str, value: &JsValue) -> Json {
        let json = self.scalars.serialize(scalar, value).and_then(|value| js_to_json(&value));
        json.unwrap_or_else(|e| held::failed(&js_error(e)))
    }
}

/// The name in a type: `Post` of `[Post!]!`.
fn innermost(ty: &str) -> &str {
    match shape(ty) {
        Shape::List(item) => innermost(item),
        Shape::Named(name) => name,
    }
}
