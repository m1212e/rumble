//! The scalars and types every rumble schema has besides its models:
//! `BigInt`, `Decimal`, `EmailAddress`, `PhoneNumber`, `PersonName`, and `Address` with its
//! validated input `AddressInput`. The checks are exported for values that
//! do not arrive through GraphQL, e.g. OIDC claims.

mod address;
mod name;

use std::sync::{Arc, LazyLock};

use regex_lite::Regex;
use serde_json::{Value as Json, json};

pub use address::{NormalizedAddress, parse_address_input};
pub use name::normalize_person_name;

use crate::engine::Error;
use crate::engine::types::{Codec, InputType, ObjectType, ScalarType, TypedName, Types};
use crate::engine::value::decimal;

/// How messages show a value that has the wrong type.
fn shown(value: &Json) -> String {
    match value {
        Json::String(s) => s.clone(),
        Json::Object(_) => "[object Object]".into(),
        Json::Array(items) => items.iter().map(shown).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// The pattern of the HTML standard for a valid e-mail address.
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    let label = "[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?";
    let pattern = format!(r"^[a-zA-Z0-9.!#$%&'*+/=?^_`{{|}}~-]+@{label}(?:\.{label})*$");
    Regex::new(&pattern).expect("a valid pattern")
});

/// Validates an email address as the HTML standard defines it and lowercases
/// it, exactly as the `EmailAddress` scalar does.
pub fn normalize_email_address(value: &Json) -> Result<String, Error> {
    let Json::String(s) = value else {
        return Err(Error::new(format!("Email address is not a string: {}", shown(value))));
    };

    if !EMAIL.is_match(s) {
        return Err(Error::new(format!("Invalid email address: {s}")));
    }

    Ok(s.to_lowercase())
}

/// Validates a phone number with libphonenumber's rules (real per-country
/// rules, not just the E.164 shape) and returns its E.164 form, as the
/// `PhoneNumber` scalar does.
pub fn normalize_phone_number(value: &Json) -> Result<String, Error> {
    let Json::String(s) = value else {
        return Err(Error::new(format!("Phone number value is not a string: {}", shown(value))));
    };

    let invalid = || {
        Error::new(format!(
            "Invalid phone number: {s}. Please provide a valid phone number including its country calling code, e.g. +4915123456789."
        ))
    };

    let number = phonenumber::parse(None, s).map_err(|_| invalid())?;
    if !phonenumber::is_valid(&number) {
        return Err(invalid());
    }

    Ok(number.format().mode(phonenumber::Mode::E164).to_string())
}

/// Reads a 64 bit integer: a number, or text for clients whose numbers can't
/// hold it exactly, as the `BigInt` scalar does.
pub fn parse_big_int(value: &Json) -> Result<i64, Error> {
    let number = match value {
        Json::Number(n) => n.as_i64(),
        Json::String(s) => s.parse().ok(),
        _ => None,
    };

    number.ok_or_else(|| Error::new(format!("Not a 64 bit integer: {}", shown(value))))
}

/// A decimal number as text with all its digits, as the `Decimal` scalar has
/// it, from text or a number.
pub fn parse_decimal(value: &Json) -> Result<String, Error> {
    decimal::read(value)
}

const ADDRESS_FIELDS: [&str; 5] = ["streetAddress", "locality", "region", "postalCode", "countryCode"];

/// The built-in scalars that check what clients send. What they get is not
/// checked: one bad value in the database would fail a whole list.
pub fn built_in() -> impl Iterator<Item = ScalarType> {
    let normalized = |f: fn(&Json) -> Result<String, Error>| -> Codec { Arc::new(move |v| f(&v).map(Json::String)) };
    let text = json!({ "type": "string" });
    let scalars = [
        (
            "EmailAddress",
            "An email address as the HTML standard defines it (https://html.spec.whatwg.org/multipage/input.html#valid-e-mail-address). Lowercased.",
            text.clone(),
            normalized(normalize_email_address),
        ),
        (
            "PhoneNumber",
            "A phone number, validated with real per-country rules and sent as E.164 (https://en.wikipedia.org/wiki/E.164), e.g. +4915123456789. The country calling code is required.",
            text.clone(),
            normalized(normalize_phone_number),
        ),
        (
            "PersonName",
            "A person's name. Unicode letters from any script, with space, apostrophe, hyphen and period between name parts. NFC normalized, invisible characters stripped, whitespace collapsed, typographic apostrophes and dashes corrected.",
            text.clone(),
            normalized(normalize_person_name),
        ),
        (
            "BigInt",
            "A 64 bit integer: a number, or text beyond 2^53 where JavaScript would round it. Arguments take both.",
            json!({ "type": ["integer", "string"], "format": "int64" }),
            Arc::new(|v| parse_big_int(&v).map(Json::from)),
        ),
        (
            "Decimal",
            "A decimal number as text, e.g. \"19.99\", with every digit it has. Arguments also take numbers, which clients may have rounded.",
            json!({ "type": "string", "format": "decimal" }),
            normalized(parse_decimal),
        ),
    ];

    scalars.into_iter().map(|(name, description, json_schema, parse)| ScalarType {
        name: name.into(),
        description: Some(description.into()),
        parse: Some(parse),
        serialize: None,
        json_schema: Some(json_schema),
    })
}

/// Adds the built-in scalars and types.
pub(crate) fn register(types: &mut Types) {
    types.scalars.extend(built_in().map(|scalar| (scalar.name.clone(), scalar)));

    types.objects.insert(
        "Address".into(),
        ObjectType {
            name: "Address".into(),
            description: Some(
                "A postal address, modeled after the OIDC `address` claim and schema.org's PostalAddress.".into(),
            ),
            fields: ADDRESS_FIELDS.iter().map(|f| TypedName::new(*f, "String")).collect(),
        },
    );

    types.inputs.insert(
        "AddressInput".into(),
        InputType {
            name: "AddressInput".into(),
            description: Some(
                "Input counterpart of Address, validated and normalized with Google's libaddressinput metadata (offline). countryCode and streetAddress are required, the other fields depend on the country.".into(),
            ),
            fields: ADDRESS_FIELDS
                .iter()
                .map(|f| {
                    let required = *f == "countryCode" || *f == "streetAddress";
                    TypedName::new(*f, if required { "String!" } else { "String" })
                })
                .collect(),
            validate: Some(Arc::new(|v: Json| {
                parse_address_input(&v).and_then(|a| serde_json::to_value(a).map_err(|e| Error::new(e.to_string())))
            })),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails() {
        assert_eq!(normalize_email_address(&json!("Ada@Example.ORG")).unwrap(), "ada@example.org");

        for bad in ["a@", "@b.c", "a b@c.d", "a@-b.c", "a@b..c", "a@b.c\n", "a@b@c"] {
            assert!(normalize_email_address(&json!(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn big_ints() {
        for (value, number) in
            [(json!(12), 12), (json!("12"), 12), (json!("-9223372036854775808"), i64::MIN), (json!(i64::MAX), i64::MAX)]
        {
            assert_eq!(parse_big_int(&value).unwrap(), number);
        }

        for bad in [json!("hello"), json!(""), json!(1.5), json!(true), json!([1]), json!("9223372036854775808")] {
            assert!(parse_big_int(&bad).is_err(), "{bad}");
        }

        assert_eq!(parse_big_int(&json!("hello")).unwrap_err().message(), "Not a 64 bit integer: hello");
    }

    #[test]
    fn phones() {
        assert_eq!(normalize_phone_number(&json!("+49 (151) 234-56789")).unwrap(), "+4915123456789");

        for bad in [json!(12345), json!("015123456789"), json!("+491"), json!("not a phone")] {
            assert!(normalize_phone_number(&bad).is_err(), "{bad}");
        }
    }
}
