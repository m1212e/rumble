//! Conditions on the rows of tables that Rust has no type for. They are written
//! like those of the models, or kept as JSON, which is the same to rumble.

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::json;

use crate::api::{Error, Json};

/// What compares a column. Conditions on the row that it leads to have names of
/// columns instead.
const OPERATORS: [&str; 17] = [
    "eq",
    "ne",
    "gt",
    "gte",
    "lt",
    "lte",
    "in",
    "notIn",
    "like",
    "ilike",
    "notLike",
    "notIlike",
    "isNull",
    "isNotNull",
    "arrayContains",
    "arrayContained",
    "arrayOverlaps",
];

/// Which rows of a table a [`TableGrant`](super::TableGrant) is about, by the names
/// in the database.
///
/// ```ignore
/// let own = field("site_id").to("terminal").eq("T1").or(field("guest_id").eq(me.id));
///
/// // as an app stores it where people manage the rights: it has the form of `where`
/// let text = serde_json::to_string(&own)?;
/// let own: Condition = serde_json::from_str(&text)?;
///
/// let same: Condition = json!({ "OR": [
///     { "site_id": { "terminal": { "eq": "T1" } } },
///     { "guest_id": { "eq": me.id } },
/// ] }).into();
/// ```
///
/// Reading one from JSON refuses what is no condition. Whether a table has what it
/// names is for [`check_grant`](crate::Rumble::check_grant) to say.
///
/// They see every column and row, also those the caller can't. So whoever writes
/// conditions can find out by them what they may not read.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Condition(Json);

impl Condition {
    pub fn and(self, other: impl Into<Condition>) -> Self {
        Self(json!({ "AND": [self, other.into()] }))
    }

    pub fn or(self, other: impl Into<Condition>) -> Self {
        Self(json!({ "OR": [self, other.into()] }))
    }

    #[allow(clippy::should_implement_trait, reason = "it is called like that of Toasty")]
    pub fn not(self) -> Self {
        Self(json!({ "NOT": self }))
    }

    pub(super) fn json(&self) -> &Json {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Condition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let json = Json::deserialize(deserializer)?;
        check(&json).map_err(|e| de::Error::custom(format!("the condition {}", e.message())))?;
        Ok(Self(json))
    }
}

/// Refuses what is no condition, or has a part that says nothing. Clients may leave
/// such parts in their `where`, but a rule that loses one grants more than it was
/// meant to.
pub(super) fn check(condition: &Json) -> Result<(), Error> {
    let says_nothing = || Err(Error::new(format!("says nothing: {condition}")));
    let fields = match condition {
        Json::Object(fields) if !fields.is_empty() => fields,
        Json::Object(_) | Json::Null => return says_nothing(),
        _ => return Err(Error::new(format!("compares nothing: {condition}, where an object like {{\"eq\": 1}} goes"))),
    };

    for (name, value) in fields {
        match (name.as_str(), value) {
            ("AND" | "OR", Json::Array(all)) if !all.is_empty() => all.iter().try_for_each(check)?,
            ("AND" | "OR", _) => return says_nothing(),
            (operator, Json::Null) if OPERATORS.contains(&operator) => return says_nothing(),
            (operator, _) if OPERATORS.contains(&operator) => {}
            (_, value) => check(value)?,
        }
    }

    Ok(())
}

/// Whether a condition is about a value, and not about a row that it leads to.
pub(super) fn compares(condition: &Json) -> bool {
    let Json::Object(fields) = condition else { return false };
    fields.iter().all(|(name, value)| match name.as_str() {
        "AND" | "OR" => value.as_array().is_some_and(|all| all.iter().all(compares)),
        "NOT" => compares(value),
        name => OPERATORS.contains(&name),
    })
}

impl From<Json> for Condition {
    fn from(json: Json) -> Self {
        Self(json)
    }
}

/// A column by its name in the database, to compare it in a [`Condition`].
pub fn field(name: impl Into<String>) -> ConditionField {
    ConditionField { path: vec![name.into()] }
}

/// A column, see [`field`].
#[derive(Debug, Clone)]
pub struct ConditionField {
    /// The references that lead to it, and the column.
    path: Vec<String>,
}

impl ConditionField {
    /// A column of the row that this one references: `field("site_id").to("terminal")`.
    pub fn to(mut self, column: impl Into<String>) -> Self {
        self.path.push(column.into());
        self
    }

    /// Whether the referenced row matches. By the name of a table whose rows
    /// reference this one, whether one of these does: `field("visits").any(..)`.
    pub fn any(self, condition: impl Into<Condition>) -> Condition {
        let there = condition.into();
        Condition(self.path.into_iter().rev().fold(there.0, |there, name| json!({ name: there })))
    }

    pub fn eq(self, value: impl Serialize) -> Condition {
        self.compare("eq", value)
    }

    pub fn ne(self, value: impl Serialize) -> Condition {
        self.compare("ne", value)
    }

    pub fn gt(self, value: impl Serialize) -> Condition {
        self.compare("gt", value)
    }

    pub fn ge(self, value: impl Serialize) -> Condition {
        self.compare("gte", value)
    }

    pub fn lt(self, value: impl Serialize) -> Condition {
        self.compare("lt", value)
    }

    pub fn le(self, value: impl Serialize) -> Condition {
        self.compare("lte", value)
    }

    pub fn in_list(self, values: impl Serialize) -> Condition {
        self.compare("in", values)
    }

    pub fn like(self, pattern: impl Into<String>) -> Condition {
        self.compare("like", pattern.into())
    }

    pub fn ilike(self, pattern: impl Into<String>) -> Condition {
        self.compare("ilike", pattern.into())
    }

    /// Whether the array in this column has the value.
    pub fn contains(self, value: impl Serialize) -> Condition {
        self.compare("arrayContains", [value])
    }

    pub fn is_none(self) -> Condition {
        self.compare("isNull", true)
    }

    pub fn is_some(self) -> Condition {
        self.compare("isNotNull", true)
    }

    /// One whose value is none of JSON says nothing, and grants nothing for that.
    fn compare(self, operator: &str, value: impl Serialize) -> Condition {
        let value = serde_json::to_value(value).unwrap_or_default();
        self.any(json!({ operator: value }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_the_form_of_where() {
        let of_site = field("site_id").to("region_id").to("name");
        let all = of_site.in_list(["north", "south"]).and(field("phone").is_none().not()).or(field("day").ge(3));
        let json = json!({ "OR": [
            { "AND": [
                { "site_id": { "region_id": { "name": { "in": ["north", "south"] } } } },
                { "NOT": { "phone": { "isNull": true } } },
            ] },
            { "day": { "gte": 3 } },
        ] });
        assert_eq!(all, Condition::from(json.clone()));
        assert_eq!(serde_json::from_str::<Condition>(&serde_json::to_string(&all).unwrap()).unwrap().json(), &json);

        for (wrong, problem) in [
            (json!({}), "says nothing"),
            (json!({ "guest": null }), "says nothing"),
            (json!({ "day": { "gte": 1, "lte": null } }), "says nothing"),
            (json!({ "guest": { "OR": [{ "eq": "Cleo" }, {}] } }), "says nothing"),
            (json!({ "OR": [] }), "says nothing"),
            (json!({ "guest": "Cleo" }), "compares nothing"),
            (json!({ "guest": { "equals": "Cleo" } }), "compares nothing"),
            (json!(["guest"]), "compares nothing"),
        ] {
            let message = serde_json::from_value::<Condition>(wrong.clone()).unwrap_err().to_string();
            assert!(message.contains(problem), "{wrong}: {message}");
        }

        let back = field("visits").any(field("guest").eq("Cleo").and(field("day").lt(3)));
        assert_eq!(
            back.json(),
            &json!({ "visits": { "AND": [{ "guest": { "eq": "Cleo" } }, { "day": { "lt": 3 } }] } })
        );
    }
}
