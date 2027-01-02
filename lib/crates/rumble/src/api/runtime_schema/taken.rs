//! The names in the API that tables made at runtime can't have, as the app has
//! them already.

use std::collections::HashSet;

use crate::api::Error;
use crate::engine::async_graphql::parser::{parse_schema, types::TypeKind, types::TypeSystemDefinition};
use crate::engine::graphql::{input_names, is_own_type, search_name, upper_first};
use crate::engine::{Engine, catalog::FixedModel};

/// What comes after the name of a table in its other fields: the row by its key,
/// and the count.
pub(super) const SUFFIXES: [&str; 2] = ["ByKey", "Count"];

#[derive(Default)]
pub(super) struct Taken {
    /// Of queries, mutations, subscriptions and models.
    fields: HashSet<String>,
    types: HashSet<String>,

    /// The tables of the app's models, as `public.users`.
    tables: HashSet<String>,
}

impl Taken {
    /// What is known before the API is set up.
    pub fn by_models(fixed: &[FixedModel]) -> Self {
        Self { tables: fixed.iter().map(|model| model.name.clone()).collect(), ..Default::default() }
    }

    /// Reads them from the API without tables made at runtime.
    pub fn of(engine: &Engine, fixed: &[FixedModel]) -> Result<Self, Error> {
        let mut taken = Self::by_models(fixed);
        taken.fields.extend(engine.meta().models().map(|model| model.name.clone()));

        let schema = parse_schema(engine.sdl()).map_err(|e| Error::internal(e.to_string()))?;
        for definition in schema.definitions {
            let TypeSystemDefinition::Type(ty) = definition else { continue };
            let name = ty.node.name.node.to_string();
            if let TypeKind::Object(object) = &ty.node.kind
                && ["Query", "Mutation", "Subscription"].contains(&&*name)
            {
                taken.fields.extend(object.fields.iter().map(|field| field.node.name.node.to_string()));
            }

            taken.types.insert(name);
        }

        Ok(taken)
    }

    /// Whether the app has a model of this table.
    pub fn has_table(&self, schema: &str, table: &str) -> bool {
        self.tables.contains(&format!("{schema}.{table}"))
    }

    /// Who has one of the names that a table called `name` needs: rumble, the app, or
    /// the `other` table with a name.
    pub fn by<'a>(&self, name: &str, other: impl Fn(&str) -> Option<&'a String>) -> Option<String> {
        let names = || SUFFIXES.iter().map(|suffix| format!("{name}{suffix}")).chain([name.to_owned()]);
        let type_name = upper_first(name);
        if is_own_type(&type_name) {
            return Some(format!("rumble, for the type `{type_name}`"));
        }

        let types = input_names(&type_name).into_iter().chain([search_name(&type_name), type_name]);
        if names().any(|name| self.fields.contains(&name)) || types.into_iter().any(|ty| self.types.contains(&ty)) {
            return Some("the app".into());
        }

        // `sales_count` and the count of `sales`, whichever was first
        let stems = SUFFIXES.iter().filter_map(|suffix| name.strip_suffix(suffix));
        let table = names().find_map(|name| other(&name)).or_else(|| stems.into_iter().find_map(other));
        table.map(|table| format!("\"{table}\""))
    }
}
