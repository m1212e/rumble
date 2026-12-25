//! The routes, one per root field, and what each selects of the type it
//! returns. The MCP tools are made of them too.

use std::collections::{HashMap, HashSet};

use async_graphql::registry::{MetaField, MetaType, Registry};
use serde_json::{Map, Value as Json};

use crate::graphql::ObjectConfig;
use crate::meta::Meta;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Query,
    Mutation,

    /// Not a route: served through webhooks.
    Subscription,
}

#[derive(Clone, Debug)]
pub(crate) struct Route {
    pub(crate) kind: Kind,
    pub(crate) field: String,
    pub(crate) description: Option<String>,

    /// Path segments after the field name, by argument name.
    pub(crate) path_args: Vec<String>,

    pub(crate) args: Vec<(String, String)>,
    pub(crate) ty: String,

    /// The HTTP method of a mutation.
    pub(super) method: &'static str,
}

impl Route {
    /// The GraphQL operation for this route with the given variables.
    pub(crate) fn operation(
        &self,
        registry: &Registry,
        keys: &Keys,
        relation_depth: usize,
        variables: &Map<String, Json>,
    ) -> String {
        self.operation_hiding(registry, keys, relation_depth, variables, &Hide::default())
    }

    /// Whether the route answers `field` with these path arguments.
    pub(super) fn serves(&self, field: &str, path_args: &[String]) -> bool {
        self.field == field && self.path_args.len() == path_args.len()
    }

    /// The path below the base path, with the path arguments as `{name}`.
    pub(super) fn template(&self) -> String {
        let args: String = self.path_args.iter().map(|name| format!("/{{{name}}}")).collect();
        format!("/{}{args}", self.field)
    }

    /// The HTTP methods the route answers.
    pub(super) fn methods(&self) -> &[&'static str] {
        match self.kind {
            Kind::Mutation => std::slice::from_ref(&self.method),
            _ => &["QUERY", "GET"],
        }
    }

    /// The operation, leaving out what `hide` names.
    pub(crate) fn operation_hiding(
        &self,
        registry: &Registry,
        keys: &Keys,
        relation_depth: usize,
        variables: &Map<String, Json>,
        hide: &Hide,
    ) -> String {
        // required arguments are always passed, so a missing one is reported
        let given: Vec<&(String, String)> =
            self.args.iter().filter(|(n, t)| variables.contains_key(n) || t.ends_with('!')).collect();

        let decls: Vec<String> = given.iter().map(|(n, t)| format!("${n}: {t}")).collect();
        let pass: Vec<String> = given.iter().map(|(n, _)| format!("{n}: ${n}")).collect();

        format!(
            "{} {}{} {{ {}{} {} }}",
            match self.kind {
                Kind::Query => "query",
                Kind::Mutation => "mutation",
                Kind::Subscription => "subscription",
            },
            // names the operation in spans and logs
            self.field,
            if decls.is_empty() { String::new() } else { format!("({})", decls.join(", ")) },
            self.field,
            if pass.is_empty() { String::new() } else { format!("({})", pass.join(", ")) },
            selection(registry, keys, &self.ty, 0, relation_depth, hide),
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
    /// Whether to leave out the field `name` of the type `parent`.
    pub(crate) fn field(&self, parent: &str, name: &str, ty: &str) -> bool {
        self.types.contains(named(ty)) || self.member(parent, name)
    }

    /// Whether to leave out a member of `parent` by its name, e.g. an enum value.
    pub(super) fn member(&self, parent: &str, name: &str) -> bool {
        self.fields.contains(&(parent.to_string(), name.to_string()))
    }
}

/// The named type of a type reference like `[User!]!`.
pub(crate) fn named(ty: &str) -> &str {
    ty.trim_matches(|c| c == '[' || c == ']' || c == '!')
}

/// The primary key fields per object type.
pub(crate) type Keys = HashMap<String, Vec<String>>;

/// The primary keys of the exposed models, by the names of their types.
pub(crate) fn keys(meta: &Meta, objects: &[ObjectConfig]) -> Keys {
    let key = |object: &ObjectConfig| {
        let model = meta.model(object.model);
        model.primary_key.iter().filter_map(|i| Some(model.column_by_index(*i)?.name.clone())).collect()
    };

    objects.iter().map(|object| (object.type_name.clone(), key(object))).collect()
}

/// How a route shows a field of an object type.
pub(super) enum Shape<'a> {
    Leaf,

    /// An embedded object, or a relation still within the relation depth.
    Expand,

    /// A relation past the relation depth: the related rows' keys.
    Keys(&'a [String]),

    Skip,
}

pub(super) fn shape<'a>(
    registry: &Registry,
    keys: &'a Keys,
    f: &MetaField,
    depth: usize,
    relations: usize,
) -> Shape<'a> {
    if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
        return Shape::Skip;
    }

    match registry.types.get(named(&f.ty)) {
        Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => Shape::Leaf,
        Some(MetaType::Object { .. }) => match keys.get(named(&f.ty)) {
            Some(_) if relations > 0 => Shape::Expand,
            Some(key) => Shape::Keys(key),
            None if f.args.is_empty() && depth < 3 => Shape::Expand,
            None => Shape::Skip,
        },
        _ => Shape::Skip,
    }
}

/// What a route selects of a type (see the module docs).
fn selection(registry: &Registry, keys: &Keys, ty: &str, depth: usize, relations: usize, hide: &Hide) -> String {
    let Some(MetaType::Object { fields, .. }) = registry.types.get(named(ty)) else {
        return String::new();
    };

    let mut out = Vec::new();
    for f in fields.values().filter(|f| !hide.field(named(ty), &f.name, &f.ty)) {
        match shape(registry, keys, f, depth, relations) {
            Shape::Leaf => out.push(f.name.clone()),
            Shape::Keys(key) => out.push(format!("{} {{ {} }}", f.name, key.join(" "))),
            Shape::Expand => {
                let relations = if keys.contains_key(named(&f.ty)) { relations - 1 } else { relations };
                let inner = selection(registry, keys, &f.ty, depth + 1, relations, hide);
                if !inner.is_empty() {
                    out.push(format!("{} {inner}", f.name));
                }
            }
            Shape::Skip => {}
        }
    }

    if out.is_empty() { String::new() } else { format!("{{ {} }}", out.join(" ")) }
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

pub(crate) fn routes(registry: &Registry) -> Vec<Route> {
    let mut routes = Vec::new();
    let roots = [(registry.query_type.as_str(), Kind::Query)]
        .into_iter()
        .chain(registry.mutation_type.as_deref().map(|m| (m, Kind::Mutation)))
        .chain(registry.subscription_type.as_deref().map(|s| (s, Kind::Subscription)));

    for (root, kind) in roots {
        let mutation = kind == Kind::Mutation;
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
                description: f.description.clone(),
                path_args,
                args: f.args.values().map(|a| (a.name.clone(), a.ty.clone())).collect(),
                ty: f.ty.clone(),
                method,
            });
        }
    }

    routes
}
