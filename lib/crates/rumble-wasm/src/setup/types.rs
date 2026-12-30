//! The types an app adds to the schema: `inputType`, `objectType`, `enumType`.

use std::collections::HashMap;

use rumble::engine::types::{EnumType, InputType, ObjectType, TypedName};
use wasm_bindgen::prelude::*;

use super::{Setup, codecs};
use crate::errors::setup_error;
use crate::options::known;
use crate::{config, js};

#[wasm_bindgen]
impl Setup {
    /// An input object type; `validate(value)` returns the value to use.
    #[wasm_bindgen(js_name = inputType)]
    pub fn input_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("inputType(\"{name}\")"))?;
        known::check_names(config, &format!("inputType(\"{name}\")"), &["fields", "description", "validate"])?;
        let place = format!("input type \"{name}\"");
        let input = InputType {
            name: name.clone(),
            description: js::text(config, "description")?,
            fields: self.fields_in(config, &place)?,
            validate: config::optional_function(config, "validate", &place)?.map(codecs::holding),
        };

        define(&mut b.schema.types.inputs, &name, input)?;
        Ok(name)
    }

    /// An object type read from the JSON resolvers return.
    #[wasm_bindgen(js_name = objectType)]
    pub fn object_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("objectType(\"{name}\")"))?;
        known::check_names(config, &format!("objectType(\"{name}\")"), &["fields", "description"])?;
        let object = ObjectType {
            name: name.clone(),
            description: js::text(config, "description")?,
            fields: self.fields_in(config, &format!("object type \"{name}\""))?,
        };

        define(&mut b.schema.types.objects, &name, object)?;
        Ok(name)
    }

    /// An enum type; resolvers and arguments see its values as strings.
    #[wasm_bindgen(js_name = enumType)]
    pub fn enum_type(&self, name: String, config: &JsValue) -> Result<String, JsValue> {
        let mut b = self.open(|| format!("enumType(\"{name}\")"))?;
        known::check_names(config, &format!("enumType(\"{name}\")"), &["values", "description"])?;
        let e = EnumType {
            name: name.clone(),
            description: js::text(config, "description")?,
            values: config::strings(config, "values", &format!("enum \"{name}\""))?,
        };

        define(&mut b.schema.types.enums, &name, e)?;
        Ok(name)
    }
}

impl Setup {
    /// The `fields` of the type at `place`.
    fn fields_in(&self, config: &JsValue, place: &str) -> Result<Vec<TypedName>, JsValue> {
        config::typed_names(&js::get(config, "fields")?, &format!("{place} field"), &self.shared.scalars)
    }
}

fn define<T>(types: &mut HashMap<String, T>, name: &str, ty: T) -> Result<(), JsValue> {
    if types.contains_key(name) {
        return Err(setup_error(format!("two types are called \"{name}\", rename one of them")));
    }

    types.insert(name.into(), ty);
    Ok(())
}
