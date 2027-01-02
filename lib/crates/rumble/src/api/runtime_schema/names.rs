//! The names in a request that can be those of tables and their fields, wherever
//! its protocol has them. What clients write into values never counts: a text they
//! search for may be called like a table. One name too many costs little, one that
//! is missing would make a table unknown.

use std::collections::HashSet;

use async_graphql_value::Value as Written;
use serde_json::{Map, Value as Json};

use super::lookup::SEARCH;
use crate::engine::Engine;
use crate::engine::async_graphql::parser::types::{ExecutableDocument, Field, Selection, SelectionSet};
use crate::engine::async_graphql::registry::MetaTypeName;
use crate::engine::async_graphql::{Request, Value as Gql, Variables};
#[cfg(feature = "tower")]
use crate::engine::http::{
    HttpRequest, document_request,
    url::{query_params, segments},
};
#[cfg(feature = "tower")]
use crate::engine::mcp::field_of_resource;
use crate::engine::rest::READ_DEPTH;

/// The field that describes the type with the name it is given.
const TYPE: &str = "__type";

/// How many count, those of the document first. The rule is asked for the tables
/// among them. Which are left out must not depend on what there is, or a caller
/// could find out by it whether a name exists.
const MOST: usize = 5000;

/// What a request gets besides what it names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) enum Extent {
    /// Nothing.
    #[default]
    Named,

    /// The fields of its rows, which rumble chooses, and those of related rows, so
    /// many relations away.
    Related(usize),

    /// All there is, as introspection shows it.
    Whole,
}

#[derive(Default)]
pub(crate) struct Names {
    pub all: HashSet<String>,

    /// Those among them that stand where a query does.
    pub roots: HashSet<String>,

    /// How many objects are in one another at most, in what it selects and in its
    /// values. So often can a relation lead on.
    pub depth: usize,
    pub extent: Extent,

    /// How often a document searches for tables.
    pub searches: usize,
}

impl Names {
    /// Of a request for some fields of `table`, which rumble chooses.
    pub fn of_read(table: &str, arguments: &Map<String, Json>) -> Self {
        let all = HashSet::from([table.to_owned()]);
        let mut names = Self { all, extent: Extent::Related(READ_DEPTH + 1), ..Self::default() };
        arguments.values().for_each(|value| names.add_json(value.clone()));
        names
    }

    /// A document names the fields it gets. Those that its caller may not read are
    /// empty, as they are for the app's models, unless it asks for the schema.
    fn of_document(document: &ExecutableDocument, variables: &Variables) -> Self {
        let mut names = Self::default();
        let operations = || document.operations.iter().map(|(_, operation)| &operation.node);
        for operation in operations() {
            names.add_selection(&operation.selection_set.node);
            names.add_roots(&operation.selection_set.node);
            names.depth = names.depth.max(depth::of_selection(&operation.selection_set.node));
        }

        for fragment in document.fragments.values() {
            let on = &fragment.node.type_condition.node.on.node;
            names.add(on);
            names.add_selection(&fragment.node.selection_set.node);
            // one may be used in the other
            names.depth += depth::of_selection(&fragment.node.selection_set.node);
            if on == "Query" {
                names.add_roots(&fragment.node.selection_set.node);
            }
        }

        let declared = || operations().flat_map(|operation| &operation.variable_definitions).map(|one| &one.node);
        declared().for_each(|one| names.add(MetaTypeName::concrete_typename(&one.var_type.node.to_string())));
        let defaults = declared().filter_map(|one| Some(&one.default_value.as_ref()?.node));
        let asks_for_type = names.all.contains(TYPE);
        names.depth += variables.values().chain(defaults.clone()).map(depth::of_value).max().unwrap_or_default();
        for value in variables.values().chain(defaults) {
            match value {
                Gql::String(name) if asks_for_type => names.add_root(name),
                value => names.add_keys(value),
            }
        }

        let most = operations().map(|operation| searches(&operation.selection_set.node)).max().unwrap_or_default();
        let in_fragments = document.fragments.values().map(|fragment| searches(&fragment.node.selection_set.node));
        names.searches = most + in_fragments.sum::<usize>();
        if asks_for_type || names.all.contains("__schema") {
            names.extent = Extent::Whole;
        }

        names
    }

    fn add(&mut self, name: &str) {
        if self.all.len() < MOST && !self.all.contains(name) {
            self.all.insert(name.to_owned());
        }
    }

    fn add_root(&mut self, name: &str) {
        self.add(name);
        if let Some(name) = self.all.get(name) {
            self.roots.insert(name.clone());
        }
    }

    /// The fields that a selection of the root has.
    fn add_roots(&mut self, selection: &SelectionSet) {
        for item in &selection.items {
            match &item.node {
                Selection::Field(field) => self.add_root(&field.node.name.node),
                Selection::InlineFragment(fragment) => self.add_roots(&fragment.node.selection_set.node),
                Selection::FragmentSpread(_) => {}
            }
        }
    }

    fn add_selection(&mut self, selection: &SelectionSet) {
        for item in &selection.items {
            match &item.node {
                Selection::Field(field) => self.add_field(&field.node),
                Selection::InlineFragment(fragment) => {
                    fragment.node.type_condition.iter().for_each(|on| self.add(&on.node.on.node));
                    self.add_selection(&fragment.node.selection_set.node);
                }
                // all of them are read once, wherever they are used
                Selection::FragmentSpread(_) => {}
            }
        }
    }

    fn add_field(&mut self, field: &Field) {
        let name = &field.name.node;
        self.add(name);
        for (_, value) in &field.arguments {
            match &value.node {
                Written::String(of_type) if name == TYPE => self.add_root(of_type),
                value => self.add_written(value),
            }
        }

        self.add_selection(&field.selection_set.node);
    }

    /// The keys in an argument: conditions name fields and relations by them.
    fn add_written(&mut self, value: &Written) {
        match value {
            Written::List(items) => items.iter().for_each(|item| self.add_written(item)),
            Written::Object(fields) => fields.iter().for_each(|(name, value)| {
                self.add(name);
                self.add_written(value);
            }),
            _ => {}
        }
    }

    /// Like [`add_written`](Self::add_written), of a value outside of the document.
    fn add_keys(&mut self, value: &Gql) {
        match value {
            Gql::List(items) => items.iter().for_each(|item| self.add_keys(item)),
            Gql::Object(fields) => fields.iter().for_each(|(name, value)| {
                self.add(name);
                self.add_keys(value);
            }),
            _ => {}
        }
    }

    fn add_json(&mut self, value: Json) {
        let value = Gql::from_json(value).unwrap_or_default();
        self.add_keys(&value);
        self.depth = self.depth.max(1 + depth::of_value(&value));
    }
}

/// How many objects are in one another.
mod depth {
    use super::{Gql, Selection, SelectionSet, Written};

    /// The fields of a selection are one, in which are those below and the arguments.
    pub fn of_selection(selection: &SelectionSet) -> usize {
        let items = selection.items.iter().map(|item| match &item.node {
            Selection::Field(field) => {
                let values = field.node.arguments.iter().map(|(_, value)| 1 + of_written(&value.node));
                values.chain([1 + of_selection(&field.node.selection_set.node)]).max().unwrap_or_default()
            }
            Selection::InlineFragment(fragment) => of_selection(&fragment.node.selection_set.node),
            Selection::FragmentSpread(_) => 1,
        });

        items.max().unwrap_or_default()
    }

    fn of_written(value: &Written) -> usize {
        match value {
            Written::List(items) => items.iter().map(of_written).max().unwrap_or_default(),
            Written::Object(fields) => 1 + fields.values().map(of_written).max().unwrap_or_default(),
            _ => 0,
        }
    }

    pub fn of_value(value: &Gql) -> usize {
        match value {
            Gql::List(items) => items.iter().map(of_value).max().unwrap_or_default(),
            Gql::Object(fields) => 1 + fields.values().map(of_value).max().unwrap_or_default(),
            _ => 0,
        }
    }
}

/// How often the root fields search for tables, without those of fragments.
fn searches(selection: &SelectionSet) -> usize {
    let searches = selection.items.iter().map(|item| match &item.node {
        Selection::Field(field) => usize::from(field.node.name.node == SEARCH),
        Selection::InlineFragment(fragment) => searches(&fragment.node.selection_set.node),
        Selection::FragmentSpread(_) => 0,
    });

    searches.sum()
}

/// The names of an operation. One that can't be read has none: the engine without
/// the tables says what is wrong with it.
pub(crate) fn in_operation(base: &Engine, request: &mut Request) -> Names {
    let variables = std::mem::take(&mut request.variables);
    let names = base.document(request).map(|document| Names::of_document(document, &variables));
    request.variables = variables;
    names.unwrap_or_default()
}

/// The names of an HTTP request. Whether it is a document depends on the address
/// alone: REST and MCP choose the fields themselves, whatever a body says.
#[cfg(feature = "tower")]
pub(crate) fn in_http(base: &Engine, request: &HttpRequest) -> Names {
    let http = base.http_config();
    let mut names = if http.is_mcp(&request.url) {
        in_mcp(request, http.mcp.as_ref().map_or(0, |mcp| mcp.relation_depth))
    } else if let Some((rest, path)) = http.rest.as_ref().and_then(|rest| Some((rest, rest.path_below(&request.url)?)))
    {
        in_rest(path, request, rest.relation_depth)
    } else {
        document_request(request).map(|mut request| in_operation(base, &mut request)).unwrap_or_default()
    };

    // what a client wants to see in a schema
    let asked = query_params(&request.url).into_iter().filter(|(name, _)| name == "tables");
    asked.for_each(|(_, tables)| tables.split(',').for_each(|table| names.add_root(table.trim())));
    names
}

/// The field is the first part of the path, and the arguments are in the address or
/// the body. One for a webhook has the field in its body. Relations past the `depth`
/// still show the keys of their rows.
#[cfg(feature = "tower")]
fn in_rest(path: &str, request: &HttpRequest, depth: usize) -> Names {
    let segments = segments(path);
    let describes = matches!(&segments[..], [name] if name == "openapi.json");
    let extent = if describes { Extent::Whole } else { Extent::Related(depth + 1) };
    let mut names = Names { extent, ..Names::default() };
    segments.first().iter().for_each(|field| names.add_root(field));
    let values = query_params(&request.url).into_iter().filter_map(|(_, value)| serde_json::from_str(&value).ok());
    values.for_each(|value| names.add_json(value));

    let body: Json = request.json().unwrap_or_default();
    body["subscription"].as_str().iter().for_each(|field| names.add(field));
    names.add_json(body);
    names
}

/// A tool is called like its field, or `<field>Mutation`, and a resource has the field
/// in its address.
#[cfg(feature = "tower")]
fn in_mcp(request: &HttpRequest, depth: usize) -> Names {
    let mut body: Json = request.json().unwrap_or_default();
    let reads = matches!(body["method"].as_str(), Some("tools/call" | "resources/read"));
    let extent = if reads { Extent::Related(depth + 1) } else { Extent::Whole };
    let mut names = Names { extent, ..Names::default() };
    let params = &mut body["params"];
    let listened = params["notifications"]["resourceSubscriptions"].as_array().into_iter().flatten();
    let resources = listened.chain([&params["uri"]]).filter_map(Json::as_str).filter_map(field_of_resource);
    let tool = params["name"].as_str();
    let of_mutation = tool.and_then(|name| name.strip_suffix("Mutation"));
    resources.chain(tool).chain(of_mutation).for_each(|field| names.add_root(field));
    names.add_json(params["arguments"].take());
    names
}

#[cfg(test)]
pub(super) fn names_in(document: &str, variables: Json) -> Names {
    let document = crate::engine::async_graphql::parser::parse_query(document).unwrap();
    Names::of_document(&document, &Variables::from_json(variables))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sorted(names: Names) -> Vec<String> {
        let mut all: Vec<_> = names.all.into_iter().collect();
        all.sort();
        all
    }

    #[test]
    fn a_document_has_names_and_no_values() {
        let document = r#"query Sales($filter: [VisitsWhere!]! = [{ day: { eq: 1 } }]) {
            mine: visits(where: { OR: $filter, guest: { eq: "stock" } }) { site @include(if: true) { ...Place } }
        }
        fragment Place on Sites { terminal }"#;
        let variables = json!({ "filter": [{ "phone": { "like": "regions" } }] });
        let expected =
            ["OR", "Sites", "VisitsWhere", "day", "eq", "guest", "like", "phone", "site", "terminal", "visits"];
        let names = names_in(document, variables);
        assert_eq!(names.extent, Extent::Named);
        assert_eq!(sorted(names), expected);
    }

    #[test]
    fn a_question_for_a_type_names_it() {
        let by_variable = "query ($name: String!) { __type(name: $name) { name } }";
        for (document, variables) in [
            (r#"{ __type(name: "Visits") { name } }"#, json!({})),
            (by_variable, json!({ "name": "Visits" })),
            (&by_variable.replace("!)", "! = \"Visits\")"), json!({})),
        ] {
            let names = names_in(document, variables);
            assert!(names.extent == Extent::Whole && names.all.contains("Visits"), "{document}");
        }
    }

    #[test]
    fn counts_searches_of_one_operation() {
        let searches = |document: &str| names_in(document, json!({})).searches;
        assert_eq!(searches("query A { runtimeTables } query B { runtimeTables users { id } }"), 1);
        assert_eq!(searches("{ a: runtimeTables ... on Query { b: runtimeTables } }"), 2);
        assert_eq!(searches("{ a: runtimeTables ...B } fragment B on Query { b: runtimeTables }"), 2);
    }

    #[test]
    fn has_an_end() {
        let many: Map<String, Json> = (0..2 * MOST).map(|n| (format!("n{n}"), Json::Null)).collect();
        let names = names_in("query ($x: JSON) { visits(where: $x) { id } }", json!({ "x": many }));
        assert!(names.all.len() == MOST && names.all.contains("visits"));
    }
}
