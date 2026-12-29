//! The values of a document's arguments, with its variables written out.

use std::collections::HashMap;

use async_graphql::parser::types::OperationDefinition;
use async_graphql::registry::{MetaType, MetaTypeName, Registry};
use async_graphql::{ServerError, Value, Variables};
use async_graphql_value::Value as Written;

use super::Result;
use super::limits::MAX_NESTING;

/// Bytes all arguments may have once fragments and variables are written out:
/// a short document can name a large variable thousands of times. This many
/// keep the engine busy for a quarter of a second, less than a request body
/// of the largest size may.
const MAX_VALUES: usize = 8 * 1024 * 1024;

/// How often the variables may be written out whatever their size, e.g. for a
/// list and for its count.
const USES_OF_VARIABLES: usize = 2;

/// What a value takes besides its text, roughly.
const VALUE_BYTES: usize = 32;

/// Writes out variables, up to [`MAX_VALUES`].
pub(super) struct Values<'d> {
    /// The variables of the operation; `None` for one without a value.
    variables: HashMap<&'d str, Option<Variable>>,

    /// The bytes that may still be written out.
    left: usize,
}

struct Variable {
    value: Value,
    bytes: usize,
}

impl<'d> Values<'d> {
    /// The variables `operation` declares, with what the client sent.
    pub(super) fn read(operation: &'d OperationDefinition, sent: &Variables) -> Result<Self> {
        let mut variables = HashMap::new();
        let mut bytes = 0usize;
        for definition in &operation.variable_definitions {
            let name = definition.node.name.node.as_str();
            let ty = definition.node.var_type.to_string();
            let default = definition.node.default_value.as_ref().map(|value| &value.node);
            let value = sent.get(name).or(default).cloned();
            if ty.ends_with('!') && value.as_ref().is_none_or(|value| *value == Value::Null) {
                let message = format!("Variable \"${name}\" of required type \"{ty}\" was not provided.");
                return Err(ServerError::new(message, Some(definition.pos)));
            }

            if value.as_ref().is_some_and(|value| nesting(value) > MAX_NESTING) {
                let message = format!("the variable \"${name}\" is nested deeper than {MAX_NESTING} levels");
                return Err(ServerError::new(message, Some(definition.pos)));
            }

            let variable = value.map(|value| Variable { bytes: size(&value), value });
            bytes += variable.as_ref().map_or(0, |variable| variable.bytes);
            variables.insert(name, variable);
        }

        Ok(Self { variables, left: MAX_VALUES.max(bytes.saturating_mul(USES_OF_VARIABLES)) })
    }

    /// Whether the document writes out more than it may.
    pub(super) fn are_used_up(&self) -> bool {
        self.left == 0
    }

    /// The value of what the document says; `None` for a variable without one,
    /// and once `left` is used up.
    pub(super) fn resolve(&mut self, written: &'d Written) -> Option<Value> {
        let bytes = match written {
            Written::Variable(name) => self.variables.get(name.as_str())?.as_ref().map_or(0, |v| v.bytes),
            Written::String(text) => VALUE_BYTES + text.len(),
            _ => VALUE_BYTES,
        };

        self.left = self.left.saturating_sub(bytes);
        if self.left == 0 {
            return None;
        }

        Some(match written {
            Written::Variable(name) => {
                return self.variables.get(name.as_str())?.as_ref().map(|variable| variable.value.clone());
            }
            Written::Null => Value::Null,
            Written::Number(n) => Value::Number(n.clone()),
            Written::String(s) => Value::String(s.clone()),
            Written::Boolean(b) => Value::Boolean(*b),
            Written::Binary(b) => Value::Binary(b.clone()),
            Written::Enum(name) => Value::Enum(name.clone()),
            Written::List(items) => {
                Value::List(items.iter().map(|item| self.resolve(item).unwrap_or(Value::Null)).collect())
            }
            Written::Object(fields) => {
                Value::Object(fields.iter().filter_map(|(name, v)| Some((name.clone(), self.resolve(v)?))).collect())
            }
        })
    }
}

/// Checks that an `Int` has 32 bits, which async-graphql doesn't.
pub(super) fn check_ints(registry: &Registry, ty: &str, value: &Value) -> Result<(), String> {
    let name = MetaTypeName::concrete_typename(ty);
    match (value, registry.types.get(name)) {
        (Value::List(items), _) => items.iter().try_for_each(|value| check_ints(registry, ty, value)),
        (Value::Number(n), _) if name == "Int" && n.as_i64().is_none_or(|n| i32::try_from(n).is_err()) => {
            Err(format!("expected type \"Int\", got {n}"))
        }
        (Value::Object(sent), Some(MetaType::InputObject { input_fields, .. })) => sent
            .iter()
            .filter_map(|(name, value)| Some((input_fields.get(name.as_str())?, value)))
            .try_for_each(|(field, value)| check_ints(registry, &field.ty, value)),
        _ => Ok(()),
    }
}

/// The bytes of a value, roughly.
fn size(value: &Value) -> usize {
    VALUE_BYTES
        + match value {
            Value::String(text) => text.len(),
            Value::Binary(bytes) => bytes.len(),
            Value::List(items) => items.iter().map(size).sum(),
            Value::Object(fields) => fields.iter().map(|(name, value)| name.len() + size(value)).sum(),
            _ => 0,
        }
}

/// How many lists and objects are inside of each other, up to one more than
/// are allowed.
fn nesting(value: &Value) -> usize {
    let mut level: Vec<&Value> = vec![value];
    for depth in 0..=MAX_NESTING {
        level = level
            .into_iter()
            .flat_map(|value| -> Box<dyn Iterator<Item = &Value>> {
                match value {
                    Value::List(items) => Box::new(items.iter()),
                    Value::Object(fields) => Box::new(fields.values()),
                    _ => Box::new(std::iter::empty()),
                }
            })
            .collect();

        if level.is_empty() {
            return depth;
        }
    }

    MAX_NESTING + 1
}
