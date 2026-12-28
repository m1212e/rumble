//! The routes, one per root field, and what each selects of the type it
//! returns. The MCP tools are made of them too.

use std::collections::{HashMap, HashSet};

use async_graphql::parser::types::OperationType;
use async_graphql::registry::{MetaField, MetaType, Registry};
use serde_json::{Map, Value as Json};

use crate::graphql::{CustomField, ObjectConfig};
use crate::meta::Meta;

/// The API as REST, MCP and webhooks see it, made once from the schema.
pub(crate) struct Api {
    pub(crate) routes: Vec<Route>,
    pub(crate) keys: Keys,
    pub(crate) scalars: ScalarSchemas,

    /// What generated selections leave out for AI callers.
    pub(crate) hidden_from_ai: Hide,
}

#[derive(Clone, Debug)]
pub(crate) struct Route {
    /// Subscriptions are not routes: they are served through webhooks.
    pub(crate) kind: OperationType,

    pub(crate) field: String,

    /// What the route is called where names count for queries and mutations
    /// together: as an MCP tool, and in the OpenAPI description.
    pub(crate) name: String,

    pub(crate) description: Option<String>,

    /// Path segments after the field name, by argument name.
    pub(crate) path_args: Vec<String>,

    pub(crate) args: Vec<(String, String)>,
    pub(crate) ty: String,

    /// The HTTP method of a mutation.
    pub(super) method: &'static str,

    /// A mutation offered as an MCP tool even when the others are not.
    pub(crate) mcp: bool,
}

impl Route {
    /// Whether the route answers `field` with these path arguments.
    pub(super) fn serves(&self, field: &str, path_args: &[String]) -> bool {
        self.field == field && self.path_args.len() == path_args.len()
    }

    /// The GraphQL type of an argument, `None` for one the route doesn't take.
    pub(crate) fn argument(&self, name: &str) -> Option<&str> {
        self.args.iter().find(|(known, _)| known == name).map(|(_, ty)| ty.as_str())
    }

    /// The path below the base path, with the path arguments as `{name}`.
    pub(super) fn template(&self) -> String {
        let args: String = self.path_args.iter().map(|name| format!("/{{{name}}}")).collect();
        format!("/{}{args}", self.field)
    }

    /// The HTTP methods the route answers.
    pub(super) fn methods(&self) -> &[&'static str] {
        match self.kind {
            OperationType::Mutation => std::slice::from_ref(&self.method),
            _ => &["QUERY", "GET"],
        }
    }

    /// The GraphQL operation for this route with the given variables.
    pub(crate) fn operation(&self, view: View<'_>, variables: &Map<String, Json>) -> String {
        // required arguments are always passed, so a missing one is reported
        let given: Vec<&(String, String)> =
            self.args.iter().filter(|(n, t)| variables.contains_key(n) || t.ends_with('!')).collect();

        let decls: Vec<String> = given.iter().map(|(n, t)| format!("${n}: {t}")).collect();
        let pass: Vec<String> = given.iter().map(|(n, _)| format!("{n}: ${n}")).collect();

        format!(
            "{} {}{} {{ {}{} {} }}",
            self.kind,
            // names the operation in spans and logs
            self.field,
            if decls.is_empty() { String::new() } else { format!("({})", decls.join(", ")) },
            self.field,
            if pass.is_empty() { String::new() } else { format!("({})", pass.join(", ")) },
            view.selection(&self.ty, view.top()),
        )
    }
}

/// Fields left out of generated selections and descriptions: those of hidden
/// types, and single fields by `(type, field)`. Used for AI callers.
#[derive(Default, Debug)]
pub(crate) struct Hide {
    pub(crate) types: HashSet<String>,
    pub(crate) fields: HashSet<(String, String)>,

    /// Count queries of hidden models.
    pub(crate) counts: HashSet<String>,
}

impl Hide {
    /// Whether to leave out a member of `parent` by its name.
    fn member(&self, parent: &str, name: &str) -> bool {
        self.fields.contains(&(parent.to_string(), name.to_string()))
    }
}

/// The named type of a type reference like `[User!]!`.
pub(crate) fn named(ty: &str) -> &str {
    ty.trim_matches(|c| c == '[' || c == ']' || c == '!')
}

/// The primary key fields per object type.
pub type Keys = HashMap<String, Vec<String>>;

/// The primary keys of the exposed models, by the names of their types.
pub(crate) fn keys(meta: &Meta, objects: &[ObjectConfig]) -> Keys {
    let key = |object: &ObjectConfig| {
        let model = meta.model(object.model);
        model.primary_key.iter().filter_map(|i| Some(model.column_by_index(*i)?.name.clone())).collect()
    };

    objects.iter().map(|object| (object.type_name.clone(), key(object))).collect()
}

/// The JSON Schema of each of the host's scalars that has one.
pub(crate) type ScalarSchemas = HashMap<String, Json>;

/// What routes show of the schema.
#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub(crate) registry: &'a Registry,
    pub(crate) scalars: &'a ScalarSchemas,
    pub(crate) keys: &'a Keys,

    /// Levels of relations shown in full before related rows are their keys.
    pub(crate) relation_depth: usize,

    /// What to leave out.
    pub(crate) hide: Option<&'a Hide>,
}

/// Where an object sits below the one a route returns.
#[derive(Clone, Copy)]
pub(super) struct Nesting {
    depth: usize,

    /// Levels of relations still shown in full.
    relations: usize,
}

/// How a route shows a field of an object type.
pub(super) enum Shape<'a> {
    Leaf,

    /// An embedded object, or a relation still within the relation depth.
    Expand(Nesting),

    /// A relation past the relation depth: the related rows' keys.
    Keys(&'a [String]),

    Skip,
}

impl<'a> View<'a> {
    /// The object a route returns.
    pub(super) fn top(self) -> Nesting {
        Nesting { depth: 0, relations: self.relation_depth }
    }

    /// Whether to leave out the field `name` of the type `parent`.
    pub(super) fn hides_field(self, parent: &str, name: &str, ty: &str) -> bool {
        self.hide.is_some_and(|hide| hide.types.contains(named(ty)) || hide.member(parent, name))
    }

    /// Whether to leave out a value of an enum.
    pub(super) fn hides_value(self, type_name: &str, value: &str) -> bool {
        self.hide.is_some_and(|hide| hide.member(type_name, value))
    }

    /// How to show the field `f` of an object at `at`.
    pub(super) fn shape(self, f: &MetaField, at: Nesting) -> Shape<'a> {
        if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
            return Shape::Skip;
        }

        let depth = at.depth + 1;
        match self.registry.types.get(named(&f.ty)) {
            Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => Shape::Leaf,
            Some(MetaType::Object { .. }) => match self.keys.get(named(&f.ty)) {
                Some(_) if at.relations > 0 => Shape::Expand(Nesting { depth, relations: at.relations - 1 }),
                Some(key) => Shape::Keys(key),
                None if f.args.is_empty() && at.depth < 3 => Shape::Expand(Nesting { depth, ..at }),
                None => Shape::Skip,
            },
            _ => Shape::Skip,
        }
    }

    /// What a route selects of a type (see the module docs).
    fn selection(self, ty: &str, at: Nesting) -> String {
        let Some(MetaType::Object { fields, .. }) = self.registry.types.get(named(ty)) else {
            return String::new();
        };

        let mut out = Vec::new();
        for f in fields.values().filter(|f| !self.hides_field(named(ty), &f.name, &f.ty)) {
            match self.shape(f, at) {
                Shape::Leaf => out.push(f.name.clone()),
                Shape::Keys(key) => out.push(format!("{} {{ {} }}", f.name, key.join(" "))),
                Shape::Expand(below) => {
                    let inner = self.selection(&f.ty, below);
                    if !inner.is_empty() {
                        out.push(format!("{} {inner}", f.name));
                    }
                }
                Shape::Skip => {}
            }
        }

        if out.is_empty() { String::new() } else { format!("{{ {} }}", out.join(" ")) }
    }
}

/// The HTTP method a mutation's name asks for, `POST` otherwise.
fn mutation_method(name: &str) -> &'static str {
    for (prefix, method) in [("post", "POST"), ("put", "PUT"), ("patch", "PATCH"), ("delete", "DELETE")] {
        if let Some(rest) = name.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_uppercase() || c == '_'))
        {
            return method;
        }
    }

    "POST"
}

/// The routes of the schema. `mutations` are the fields the host configured.
pub(crate) fn routes(registry: &Registry, mutations: &[CustomField]) -> Vec<Route> {
    let mut routes = Vec::new();
    let roots = [(registry.query_type.as_str(), OperationType::Query)]
        .into_iter()
        .chain(registry.mutation_type.as_deref().map(|m| (m, OperationType::Mutation)))
        .chain(registry.subscription_type.as_deref().map(|s| (s, OperationType::Subscription)));

    for (root, kind) in roots {
        let mutation = kind == OperationType::Mutation;
        let Some(MetaType::Object { fields, .. }) = registry.types.get(root) else {
            continue;
        };

        for f in fields.values() {
            if f.name.starts_with("__") {
                continue;
            }

            let method = if mutation { mutation_method(&f.name) } else { "QUERY" };
            // required ids are path segments, except for POST (creating)
            let path_args = if method == "POST" {
                vec![]
            } else {
                f.args.values().filter(|a| a.ty == "ID!").map(|a| a.name.clone()).collect()
            };

            routes.push(Route {
                kind,
                field: f.name.clone(),
                name: f.name.clone(),
                description: f.description.clone(),
                path_args,
                args: f.args.values().map(|a| (a.name.clone(), a.ty.clone())).collect(),
                ty: f.ty.clone(),
                method,
                mcp: mutation && mutations.iter().any(|m| m.mcp && m.name == f.name),
            });
        }
    }

    name_apart(&mut routes);
    routes
}

/// A mutation may be called like a query. Its route then is named after both.
fn name_apart(routes: &mut [Route]) {
    let of = |kind| routes.iter().filter(move |r| r.kind == kind).map(|r| r.field.clone());
    let queries: HashSet<_> = of(OperationType::Query).collect();
    let mut taken: HashSet<_> = of(OperationType::Mutation).chain(queries.iter().cloned()).collect();
    for route in routes.iter_mut().filter(|r| r.kind == OperationType::Mutation && queries.contains(&r.field)) {
        while !taken.insert(route.name.clone()) {
            route.name.push_str("Mutation");
        }
    }
}
