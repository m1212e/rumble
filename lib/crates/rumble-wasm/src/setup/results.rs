//! What resolvers return, as the JSON the engine goes on with. `serialize` of
//! the app's scalars gets the value itself, which JSON may not have. Functions
//! in it are called once a client asks for their field.

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use async_graphql::registry::MetaTypeName;
use js_sys::{Array, Function, Object};
use rumble::engine::Resolved;
use rumble::engine::types::{ObjectType, TypedName, Types, nullable};
use send_wrapper::SendWrapper;
use serde_json::Value as Json;
use wasm_bindgen::prelude::*;

use super::held;
use super::scalars::Scalars;
use crate::call::{boxed, call_method};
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
                if object.fields.iter().any(|field| converted.contains(MetaTypeName::concrete_typename(&field.ty))) {
                    converted.insert(object.name.clone());
                }
            }

            if converted.len() == known {
                return Self { types: types.clone(), scalars, converted };
            }
        }
    }

    /// The result `value` of a field of the type `ty`.
    pub(crate) fn read(self: &Rc<Self>, ty: &str, value: &JsValue) -> Result<Resolved, JsValue> {
        self.read_at(ty, value, 0)
    }

    fn read_at(self: &Rc<Self>, ty: &str, value: &JsValue, depth: usize) -> Result<Resolved, JsValue> {
        if value.is_null_or_undefined() {
            return Ok(Json::Null.into());
        }

        // as one JSON text, which is much faster than field by field
        if !self.converted.contains(MetaTypeName::concrete_typename(ty)) {
            let json = js_to_json(value)?;
            if !self.has_function(ty, &json, value)? {
                return Ok(json.into());
            }
        }

        if depth > MAX_DEPTH {
            return Err(err("rumble: a resolver returned data that contains itself"));
        }

        match (nullable(ty), value.dyn_ref::<Array>()) {
            (MetaTypeName::List(item), Some(items)) => {
                let items = items.iter().map(|value| self.read_at(item, &value, depth + 1));
                items.collect::<Result<_, _>>().map(Resolved::List)
            }
            // the engine says what is wrong with it
            (MetaTypeName::List(_), None) => js_to_json(value).map(Into::into),
            (MetaTypeName::Named(name) | MetaTypeName::NonNull(name), _) => match self.types.objects.get(name) {
                Some(object) => self.read_object(object, value, depth),
                None => Ok(self.serialized(name, value).into()),
            },
        }
    }

    fn read_object(self: &Rc<Self>, ty: &ObjectType, object: &JsValue, depth: usize) -> Result<Resolved, JsValue> {
        let read = |field: &TypedName| match function_of(object, &field.name)? {
            Some(function) => Ok(self.later(&field.ty, function, object)),
            None => self.read_at(&field.ty, &js::get(object, &field.name)?, depth + 1),
        };

        let fields = ty.fields.iter().map(|field| Ok((field.name.clone(), read(field)?)));
        fields.collect::<Result<_, JsValue>>().map(Resolved::Object)
    }

    /// The value of a field for which `object` has a function.
    fn later(self: &Rc<Self>, ty: &str, function: Function, object: &JsValue) -> Resolved {
        let held = SendWrapper::new((self.clone(), ty.to_owned(), function, object.clone()));

        Resolved::Later(Arc::new(move || {
            let held = held.clone();

            boxed(async move {
                let (results, ty, function, object) = &*held;
                let value = call_method(function, object).await;
                value.and_then(|value| results.read(ty, &value)).map_err(js_error)
            })
        }))
    }

    /// Whether a function stands for a field somewhere in `value`. JSON leaves
    /// functions out, so only fields that `json` lacks are looked at.
    fn has_function(&self, ty: &str, json: &Json, value: &JsValue) -> Result<bool, JsValue> {
        let Some(object) = self.types.objects.get(MetaTypeName::concrete_typename(ty)) else { return Ok(false) };

        match (nullable(ty), json) {
            (MetaTypeName::List(item), Json::Array(items)) => {
                let Some(values) = value.dyn_ref::<Array>() else { return Ok(false) };
                any(items.iter().zip(values.iter()), |(json, value)| self.has_function(item, json, &value))
            }
            (MetaTypeName::Named(_) | MetaTypeName::NonNull(_), Json::Object(fields)) => {
                any(&object.fields, |TypedName { name, ty, .. }| match fields.get(name) {
                    None => Ok(function_of(value, name)?.is_some()),
                    Some(json) if json.is_object() || json.is_array() => {
                        self.has_function(ty, json, &js::get(value, name)?)
                    }
                    Some(_) => Ok(false),
                })
            }
            _ => Ok(false),
        }
    }

    /// A failure only counts where a client asked for the value.
    fn serialized(&self, scalar: &str, value: &JsValue) -> Json {
        let json = self.scalars.serialize(scalar, value).and_then(|value| js_to_json(&value));
        json.unwrap_or_else(|e| held::failed(&js_error(e)))
    }
}

/// `Iterator::any` for a check that can fail.
fn any<T>(items: impl IntoIterator<Item = T>, check: impl Fn(T) -> Result<bool, JsValue>) -> Result<bool, JsValue> {
    for item in items {
        if check(item)? {
            return Ok(true);
        }
    }

    Ok(false)
}

/// The function an object has for a field, not one that all objects have, like
/// `toString`.
fn function_of(object: &JsValue, field: &str) -> Result<Option<Function>, JsValue> {
    let value = js::get(object, field)?;
    let is_own = value.is_function() && value != js::get(&Object::new(), field)?;
    Ok(is_own.then(|| value.unchecked_into()))
}
