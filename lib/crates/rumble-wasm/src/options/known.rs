//! Refuses options rumble doesn't know: one that is ignored may have been
//! there to restrict something.

use std::collections::BTreeSet;

use serde::de::value::Error;
use serde::de::{Deserialize, Deserializer, Error as _, Visitor};
use serde::forward_to_deserialize_any;
use wasm_bindgen::prelude::*;

use crate::errors::setup_error;
use crate::js;

/// Refuses what `options` have besides the fields of `T` and `more`. `place`
/// is where they were written.
pub(crate) fn check<'de, T: Deserialize<'de>>(options: &JsValue, place: &str, more: &[&str]) -> Result<(), JsValue> {
    let known: Vec<&str> = fields_of::<T>().iter().chain(more).copied().collect();
    check_names(options, place, &known)
}

pub(crate) fn check_names(options: &JsValue, place: &str, known: &[&str]) -> Result<(), JsValue> {
    let unknown = js::entries(options).into_iter().find(|(name, value)| {
        // `undefined` is how one is left out
        !value.is_undefined() && !known.contains(&name.as_str())
    });

    if let Some((name, _)) = unknown {
        let known: BTreeSet<_> = known.iter().copied().collect();
        let known = known.into_iter().collect::<Vec<_>>().join("`, `");
        return Err(setup_error(format!("{place} has no option `{name}`, only `{known}`")));
    }

    // JSON would make it null, which lifts a limit
    match js::entries(options).into_iter().find(|(_, value)| value.as_f64().is_some_and(f64::is_nan)) {
        Some((name, _)) => Err(setup_error(format!("{place} has `NaN` for `{name}`"))),
        None => Ok(()),
    }
}

/// The names `T` reads its fields from.
pub(super) fn fields_of<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    let mut fields: &[&str] = &[];
    // fails once it saw them
    let _ = T::deserialize(Fields(&mut fields));
    fields
}

struct Fields<'a>(&'a mut &'static [&'static str]);

impl<'de> Deserializer<'de> for Fields<'_> {
    type Error = Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        *self.0 = fields;
        self.deserialize_any(visitor)
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Error> {
        Err(Error::custom("only the fields were asked for"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit unit_struct
        newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}
