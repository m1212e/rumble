//! The routes, one per root field. The MCP tools are made of them too.

use std::collections::HashSet;

use async_graphql::parser::types::OperationType;
use async_graphql::registry::{MetaType, Registry};
use async_graphql::{Request, Variables};
use serde_json::{Map, Value as Json};

use super::view::{Hide, Keys, ScalarSchemas, View};
use crate::engine::graphql::CustomField;
use crate::engine::types::TypedName;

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

    /// The root field it runs.
    pub(crate) field: String,

    /// What the route is called where names count for queries and mutations
    /// together: as an MCP tool, and in the OpenAPI description.
    pub(crate) name: String,

    pub(crate) description: Option<String>,

    /// Path segments after the field name, by argument name.
    pub(crate) path_args: Vec<String>,

    /// All arguments, those in the path included.
    pub(crate) args: Vec<TypedName>,

    /// The GraphQL type it returns, e.g. `[Post!]!`.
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
        self.args.iter().find(|argument| argument.name == name).map(|argument| argument.ty.as_str())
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

    /// The request that runs the root field with the given variables, as an
    /// operation of `kind`: a query can be subscribed to, too.
    pub(crate) fn request(&self, kind: OperationType, view: View<'_>, variables: Map<String, Json>) -> Request {
        // required arguments are always passed, so a missing one is reported
        let given = self.args.iter().filter(|a| variables.contains_key(&a.name) || a.ty.ends_with('!'));
        let (declared, passed): (Vec<_>, Vec<_>) =
            given.map(|TypedName { name, ty, .. }| (format!("${name}: {ty}"), format!("{name}: ${name}"))).unzip();

        let query = format!(
            "{kind} {field}{} {{ {field}{} {} }}",
            in_parentheses(&declared),
            in_parentheses(&passed),
            view.selection(&self.ty, view.top()),
            // names the operation in spans and logs, too
            field = self.field,
        );

        Request::new(query).variables(Variables::from_json(Json::Object(variables)))
    }
}

/// `(a, b)`, and nothing for none.
fn in_parentheses(items: &[String]) -> String {
    if items.is_empty() { String::new() } else { format!("({})", items.join(", ")) }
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
                args: f.args.values().map(|a| TypedName::new(&a.name, &a.ty)).collect(),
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
