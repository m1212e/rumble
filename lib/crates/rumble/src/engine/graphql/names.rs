//! The names of the schema: every type and every field has one of its own,
//! which GraphQL can write. The schema would otherwise lose a type, or panic.

use std::collections::HashMap;

use async_graphql::dynamic::{Enum, InputObject, Object, Scalar, SchemaBuilder, Subscription, Type};

use super::inputs::THEN;
use super::queries::{count_name, query_names};
use super::{Names, ObjectConfig, SchemaConfig, is_internal};
use crate::engine::Error;
use crate::engine::errors_ext::SUBSCRIPTION;
use crate::engine::meta::{EnumMeta, Meta, ModelMeta, ScalarKind};
use crate::engine::types::{ScalarType, TypedName, Types};

/// Names of types every schema has, or that make a type a root.
const RESERVED: [&str; 8] = ["Int", "Float", "String", "Boolean", "ID", "Query", "Mutation", SUBSCRIPTION];

/// Names of types that a schema has as soon as something needs them.
#[cfg(feature = "runtime-schema")]
const ON_DEMAND: [&str; 6] = ["BigInt", "Decimal", "JSON", "DateTime", "Date", "SortingParameter"];

/// Whether a type of this name is one of rumble's own, in this schema or another.
#[cfg(feature = "runtime-schema")]
pub(crate) fn is_own_type(name: &str) -> bool {
    RESERVED.contains(&name)
        || ON_DEMAND.contains(&name)
        || ["InputArgument", "SearchFieldEnum"].iter().any(|suffix| name.ends_with(suffix))
}

/// How filters combine others.
const OPERATORS: [&str; 3] = ["AND", "OR", "NOT"];

/// Whether GraphQL can write `name`.
pub fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Whether GraphQL can write `value` as one of an enum.
fn is_enum_value(value: &str) -> bool {
    is_name(value) && !["true", "false", "null"].contains(&value)
}

/// Names and what has them.
#[derive(Default)]
struct Taken(HashMap<String, String>);

impl Taken {
    /// Gives `name` to `owner`. `what` it names is for the error, e.g. `types`.
    fn add(&mut self, what: &str, name: &str, owner: String) -> Result<(), Error> {
        if !is_name(name) {
            return Err(Error::new(format!(
                "{owner} is called `{name}`, which GraphQL can't write: names have letters, digits and `_` only"
            )));
        }

        match self.0.insert(name.to_owned(), owner.clone()) {
            None => Ok(()),
            Some(other) => Err(Error::new(format!(
                "two {what} are called `{name}` in GraphQL: {other} and {owner}; give one of them another name"
            ))),
        }
    }
}

/// A type of the schema that says its name.
pub(crate) trait Named: Into<Type> {
    fn name(&self) -> &str;
}

macro_rules! named {
    ($($ty:ty),*) => {
        $(impl Named for $ty {
            fn name(&self) -> &str {
                self.type_name()
            }
        })*
    };
}

named!(Enum, InputObject, Object, Scalar, Subscription);

/// The types of the schema so far.
pub(crate) struct SchemaTypes {
    builder: SchemaBuilder,
    taken: Taken,
}

impl SchemaTypes {
    pub(super) fn new(builder: SchemaBuilder) -> Self {
        let own = |name: &str| (name.to_owned(), "a type every schema has".to_owned());
        Self { builder, taken: Taken(RESERVED.iter().map(|name| own(name)).collect()) }
    }

    /// Adds the type of `owner`, e.g. "the type of `posts`".
    pub(crate) fn add(mut self, ty: impl Named, owner: impl Into<String>) -> Result<Self, Error> {
        self.taken.add("types", ty.name(), owner.into())?;
        self.builder = self.builder.register(ty);
        Ok(self)
    }

    /// The schema with its root types, whose names are reserved for them.
    pub(super) fn with_roots(self, query: Object, others: [Option<Type>; 2]) -> SchemaBuilder {
        others.into_iter().flatten().fold(self.builder.register(query), SchemaBuilder::register)
    }
}

/// Refuses names that two fields of one type have, or that GraphQL can't write.
pub(super) fn check(meta: &Meta, config: &SchemaConfig, names: &Names) -> Result<(), Error> {
    for object in &config.objects {
        check_object(meta.model(object.model), object, names)?;
        check_where(meta.model(object.model), names)?;
        check_order(meta.model(object.model))?;
    }

    check_roots(meta, config)?;
    check_types(&config.types)
}

/// The fields of an object type.
fn check_object(m: &ModelMeta, config: &ObjectConfig, names: &Names) -> Result<(), Error> {
    let mut taken = Taken::default();
    let what = format!("fields of `{}`", config.type_name);
    for field in &config.fields {
        taken.add(&what, &field.name, "a field of your own".into())?;
        check_args(&field.name, &field.args)?;
    }

    // a field of the app takes the place of a generated one
    let generated = |name: &str| super::is_generated(name, config);
    for column in m.columns.iter().filter(|c| generated(&c.name)) {
        taken.add(&what, &column.name, format!("a column of `{}`", m.name))?;
    }

    for relation in m.relations.iter().filter(|r| generated(&r.name) && names.ty(r.target).is_some()) {
        taken.add(&what, &relation.name, format!("a relation of `{}`", m.name))?;
    }

    Ok(())
}

/// The fields of a filter, which has the operators, too.
fn check_where(m: &ModelMeta, names: &Names) -> Result<(), Error> {
    let mut taken = Taken::default();
    let what = format!("filters of `{}`", m.name);
    for operator in OPERATORS {
        taken.add(&what, operator, "the operator that combines filters".into())?;
    }

    for column in m.columns.iter().filter(|c| !is_internal(&c.name)) {
        taken.add(&what, &column.name, format!("a column of `{}`", m.name))?;
    }

    for relation in m.relations.iter().filter(|r| !is_internal(&r.name) && names.ty(r.target).is_some()) {
        taken.add(&what, &relation.name, format!("a relation of `{}`", m.name))?;
    }

    Ok(())
}

/// The fields of an order, which has [`THEN`], too.
fn check_order(m: &ModelMeta) -> Result<(), Error> {
    match m.column(THEN) {
        Some(_) => Err(Error::new(format!(
            "a column of `{}` is called `{THEN}` like the field of `orderBy` that says what to sort by next; give it another name",
            m.name
        ))),
        None => Ok(()),
    }
}

/// The queries, mutations and subscriptions.
fn check_roots(meta: &Meta, config: &SchemaConfig) -> Result<(), Error> {
    let (mut queries, mut mutations, mut subscriptions) = (Taken::default(), Taken::default(), Taken::default());
    for query in &config.queries {
        let table = &meta.model(query.model).name;
        let (list, single) = query_names(meta, query)?;
        for (name, what) in [(list, "list"), (single, "single")] {
            queries.add("queries", &name, format!("the {what} query of `{table}`"))?;
            subscriptions.add("subscriptions", &name, format!("the {what} subscription of `{table}`"))?;
        }
    }

    for count in &config.counts {
        let owner = format!("the count query of `{}`", meta.model(count.model).name);
        queries.add("queries", &count_name(meta, count), owner)?;
    }

    for (taken, what, fields) in
        [(&mut queries, "queries", &config.query_fields), (&mut mutations, "mutations", &config.mutation_fields)]
    {
        for field in fields {
            taken.add(what, &field.name, "a field of your own".into())?;
            check_args(&field.name, &field.args)?;
        }
    }

    for field in &config.subscription_fields {
        subscriptions.add("subscriptions", &field.name, "a field of your own".into())?;
        check_args(&field.name, &field.args)?;
    }

    Ok(())
}

/// The fields and values of the host's own types.
fn check_types(types: &Types) -> Result<(), Error> {
    let inputs = types.inputs.values().map(|t| (&t.name, &t.fields));
    let objects = types.objects.values().map(|t| (&t.name, &t.fields));
    for (name, fields) in inputs.chain(objects) {
        check_typed(&format!("fields of `{name}`"), &format!("a field of `{name}`"), fields)?;
    }

    for e in types.enums.values() {
        if let Some(value) = e.values.iter().find(|value| !is_enum_value(value)) {
            return Err(Error::new(format!(
                "the enum `{}` has the value `{value}`, which GraphQL can't write",
                e.name
            )));
        }
    }

    Ok(())
}

fn check_args(field: &str, args: &[TypedName]) -> Result<(), Error> {
    check_typed(&format!("arguments of `{field}`"), &format!("an argument of `{field}`"), args)
}

fn check_typed(what: &str, owner: &str, names: &[TypedName]) -> Result<(), Error> {
    let mut taken = Taken::default();
    names.iter().try_for_each(|n| taken.add(what, &n.name, owner.to_owned()))
}

/// The database enums with values that GraphQL can't write, like `in-progress`:
/// scalars, so their values stay as they are.
pub(crate) fn enum_scalars(meta: &Meta) -> impl Iterator<Item = ScalarType> {
    shown_enums(meta).filter(|e| !is_graphql_enum(e)).map(|e| {
        let known = e.clone();
        ScalarType {
            name: e.name.clone(),
            description: Some(format!("One of {}", quoted(&e.values))),
            parse: Some(std::sync::Arc::new(move |json| known.check(&json).map(|()| json))),
            serialize: None,
            json_schema: Some(serde_json::json!({ "type": "string", "enum": e.values })),
        }
    })
}

/// The enums of the database, without those that only internal columns have.
pub(super) fn shown_enums(meta: &Meta) -> impl Iterator<Item = &EnumMeta> {
    let is_hidden = |index: usize| {
        let columns = meta.models().flat_map(|m| &m.columns).filter(|column| column.kind == ScalarKind::Enum(index));
        let mut names = columns.map(|column| &column.name).peekable();
        names.peek().is_some() && names.all(|name| is_internal(name))
    };

    let of_database = meta.enums.iter().enumerate().filter(|(_, e)| e.stored.is_empty());
    of_database.filter(move |(index, _)| !is_hidden(*index)).map(|(_, e)| e)
}

fn quoted(values: &[String]) -> String {
    values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join(", ")
}

pub(super) fn is_graphql_enum(e: &EnumMeta) -> bool {
    e.values.iter().all(|value| is_enum_value(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_what_graphql_can_write() {
        for name in ["a", "_", "__typename", "Name2", "true"] {
            assert!(is_name(name), "{name}");
        }

        for name in ["", "2a", "a-b", "a b", "ä", "näme", "a\n"] {
            assert!(!is_name(name), "{name:?}");
        }

        assert!(is_enum_value("in_progress"));
        assert!(!["in-progress", "true", "false", "null"].into_iter().any(is_enum_value));
    }
}
