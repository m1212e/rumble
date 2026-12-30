//! The `AddressInput` type: addresses normalized and checked against Google's
//! Address Data Service rules (libaddressinput), offline.
//!
//! Address data derived from Google's Address Data Service
//! (<https://github.com/google/libaddressinput>), licensed under CC-BY 4.0
//! (<https://creativecommons.org/licenses/by/4.0/>). Changes: reduced to
//! required fields, postal code patterns and examples, and regions with their
//! names, with region codes upper-cased and ISO 3166-2 ids used where
//! available. Regenerate with `bun scripts/address-data.ts`.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::engine::Error;

#[derive(Deserialize)]
struct RegionRules {
    zip: Option<String>,
    zipex: Option<String>,
    #[serde(default)]
    names: Vec<String>,
}

#[derive(Deserialize)]
struct CountryRules {
    /// One-letter codes of the required fields.
    require: String,

    zip: Option<String>,
    zipex: Option<String>,
    regions: Option<HashMap<String, RegionRules>>,
}

struct Country {
    rules: CountryRules,

    /// Region codes by upper-cased code and name.
    lookup: HashMap<String, String>,
}

fn data() -> &'static HashMap<String, Country> {
    static DATA: OnceLock<HashMap<String, Country>> = OnceLock::new();

    DATA.get_or_init(|| {
        let raw: HashMap<String, CountryRules> =
            serde_json::from_str(include_str!("address_data.json")).expect("valid address data");

        raw.into_iter()
            .map(|(code, rules)| {
                let mut lookup = HashMap::new();
                for (region, r) in rules.regions.iter().flatten() {
                    for name in std::iter::once(region).chain(&r.names) {
                        lookup.insert(name.to_uppercase(), region.clone());
                    }
                }

                (code, Country { rules, lookup })
            })
            .collect()
    })
}

/// An address as it arrives.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", expecting = "an address object")]
struct AddressInput {
    street_address: Option<String>,
    locality: Option<String>,
    region: Option<String>,
    postal_code: Option<String>,
    country_code: Option<String>,
}

/// A checked address: trimmed, codes upper-cased, the region resolved to its
/// code where known.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct NormalizedAddress {
    #[cfg_attr(feature = "typescript", tsify(type = "string | null"))]
    pub street_address: Option<String>,
    #[cfg_attr(feature = "typescript", tsify(type = "string | null"))]
    pub locality: Option<String>,
    #[cfg_attr(feature = "typescript", tsify(type = "string | null"))]
    pub region: Option<String>,
    #[cfg_attr(feature = "typescript", tsify(type = "string | null"))]
    pub postal_code: Option<String>,
    pub country_code: String,
}

/// The text without space around its lines or empty ones; `None` if nothing is left.
fn trimmed(text: Option<String>) -> Option<String> {
    let text = text?.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
    (!text.is_empty()).then_some(text)
}

fn normalize(input: AddressInput) -> NormalizedAddress {
    let country_code = trimmed(input.country_code).unwrap_or_default().to_uppercase();
    let region_code = |region: &String| data().get(&country_code)?.lookup.get(&region.to_uppercase()).cloned();

    NormalizedAddress {
        street_address: trimmed(input.street_address),
        locality: trimmed(input.locality),
        region: trimmed(input.region).map(|region| region_code(&region).unwrap_or(region)),
        postal_code: trimmed(input.postal_code).map(|code| code.to_uppercase()),
        country_code,
    }
}

fn matches(pattern: &str, value: &str, whole: bool) -> bool {
    let anchored = if whole { format!("^(?:{pattern})$") } else { format!("^(?:{pattern})") };
    regex_lite::Regex::new(&anchored).map(|r| r.is_match(value)).unwrap_or(true)
}

fn with_example(message: String, example: &Option<String>) -> String {
    match example {
        Some(e) => format!("{message} Example: {e}"),
        None => message,
    }
}

/// Every issue with a normalized address, as `(field, message)`.
fn validate(a: &NormalizedAddress) -> Vec<(&'static str, String)> {
    if a.country_code.is_empty() {
        return vec![("countryCode", "countryCode is required.".into())];
    }

    let Some(country) = data().get(&a.country_code) else {
        return vec![("countryCode", format!("Unknown country code: {}", a.country_code))];
    };

    let rules = &country.rules;
    let cc = &a.country_code;
    let mut issues = Vec::new();
    for code in rules.require.chars() {
        let (path, value) = match code {
            'A' => ("streetAddress", &a.street_address),
            'C' => ("locality", &a.locality),
            'S' => ("region", &a.region),
            'Z' => ("postalCode", &a.postal_code),
            _ => continue,
        };

        if value.is_none() {
            issues.push((path, format!("{path} is required for country {cc}.")));
        }
    }

    if let (Some(region), Some(regions)) = (&a.region, &rules.regions)
        && !regions.contains_key(region)
    {
        issues.push(("region", format!("Invalid region for country {cc}.")));
    }

    if let (Some(postal), Some(zip)) = (&a.postal_code, &rules.zip) {
        if !matches(zip, postal, true) {
            issues.push(("postalCode", with_example(format!("Invalid postal code for country {cc}."), &rules.zipex)));
        } else if let Some(region) = &a.region {
            let region_rules = rules.regions.as_ref().and_then(|r| r.get(region));
            if let Some(r) = region_rules.filter(|r| r.zip.as_ref().is_some_and(|z| !matches(z, postal, false))) {
                issues.push((
                    "postalCode",
                    with_example(format!("Invalid postal code for region {region} in country {cc}."), &r.zipex),
                ));
            }
        }
    }

    issues
}

/// What `AddressInput` runs: normalizes the address and rejects it with
/// every issue on its field, e.g. "postalCode: postalCode is required for
/// country DE."
pub fn parse_address_input(value: &Json) -> Result<NormalizedAddress, Error> {
    let input = AddressInput::deserialize(value).map_err(|e| Error::new(e.to_string()))?;
    let address = normalize(input);
    let issues = validate(&address);
    if issues.is_empty() {
        return Ok(address);
    }

    Err(Error::new(issues.iter().map(|(p, m)| format!("{p}: {m}")).collect::<Vec<_>>().join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn addresses() {
        let ok = parse_address_input(&json!({
            "streetAddress": " 1600 Amphitheatre Pkwy ", "locality": "Mountain View",
            "region": "california", "postalCode": "94043", "countryCode": "us"
        }))
        .unwrap();

        assert_eq!(ok.region.as_deref(), Some("CA"));
        assert_eq!(ok.country_code, "US");

        let err = parse_address_input(&json!({ "streetAddress": "x", "countryCode": "DE" })).unwrap_err();
        assert!(err.message().contains("postalCode: postalCode is required for country DE."), "{}", err.message());

        let err = parse_address_input(&json!({
            "streetAddress": "x", "locality": "y", "region": "CA", "postalCode": "98101", "countryCode": "US"
        }))
        .unwrap_err();

        assert!(err.message().contains("Invalid postal code for region CA"), "{}", err.message());
    }
}
