//! The checks of the built-in scalars, for values that don't come in through
//! the API.

use rumble::engine::scalars;
use wasm_bindgen::prelude::*;

use crate::convert::{js_to_json, to_js};
use crate::errors::rumble_err;

/// Normalizes an email address the way the `EmailAddress` scalar does. Use it
/// for values that don't come in through the API, like OIDC claims. Throws a
/// `RumbleError` when the address is invalid.
///
/// @example
/// ```ts
/// const email = normalizeEmailAddress(claims.email);
/// ```
#[wasm_bindgen(js_name = normalizeEmailAddress)]
pub fn normalize_email_address(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    scalars::normalize_email_address(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a phone number the way the `PhoneNumber` scalar does. Throws a
/// `RumbleError` when the number is invalid.
#[wasm_bindgen(js_name = normalizePhoneNumber)]
pub fn normalize_phone_number(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    scalars::normalize_phone_number(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a person's name the way the `PersonName` scalar does. Throws a
/// `RumbleError` when the name is invalid.
#[wasm_bindgen(js_name = normalizePersonName)]
pub fn normalize_person_name(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<String, JsValue> {
    scalars::normalize_person_name(&js_to_json(&value)?).map_err(rumble_err)
}

/// Normalizes a postal address the way the `AddressInput` type does. Throws a
/// `RumbleError` naming every invalid field.
#[wasm_bindgen(js_name = parseAddressInput, unchecked_return_type = "NormalizedAddress")]
pub fn parse_address_input(
    #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
) -> Result<JsValue, JsValue> {
    to_js(&scalars::parse_address_input(&js_to_json(&value)?).map_err(rumble_err)?)
}
