//! The one pass over a client's document before a request runs: it bounds the
//! work the document can cause, and turns the operation into one without
//! fragments, directives and variables, where each response key occurs once
//! per level. async-graphql and the planner (see `plan`) only see that one.
//!
//! async-graphql 7 runs a field once per selection, reads a relation selected
//! twice by one of its selections only, and doesn't know variables without a
//! value. It still checks the document the client wrote ([`ValidateOnly`]).

use std::collections::HashMap;

use async_graphql::dynamic::Schema;
use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextExecute};
use async_graphql::indexmap::IndexMap;
use async_graphql::parser::types::{
    Directive, DocumentOperations, ExecutableDocument, Field, OperationDefinition, OperationType, Selection,
    SelectionSet,
};
use async_graphql::registry::{MetaInputValue, MetaType, Registry};
use async_graphql::{Name, Pos, Positioned, Request, Response, ServerError, Value, Variables};
use async_graphql_value::Value as Written;

use crate::Limits;

/// Brackets a document, or the value of a variable, may open inside of each
/// other. The parser and the checks behind it use the stack for every level,
/// so this holds with all limits lifted.
const MAX_NESTING: usize = 64;

/// Selections a document may have once its fragments are written out, unless
/// the complexity limit allows more. Holds with all limits lifted, too.
const MAX_SELECTIONS: usize = 10_000;

/// Bytes all arguments may have once fragments and variables are written out:
/// a short document can name a large variable thousands of times. Eight times
/// the variables are always fine.
const MAX_VALUES: usize = 64 * 1024 * 1024;

/// The alias of a field that stands in for a selection without fields, which
/// async-graphql can't run. [`Prepared::clean`] takes it out of the response.
const STAND_IN: &str = "__rumbleEmpty";

type Result<T, E = ServerError> = std::result::Result<T, E>;

/// An operation ready to run, any number of times.
#[derive(Clone)]
pub(crate) struct Prepared {
    query: String,
    document: ExecutableDocument,
    operation_name: Option<String>,
    variables: Variables,

    /// Some selections had no field left.
    has_stand_ins: bool,
}

impl Prepared {
    pub fn request(&self) -> Request {
        let mut request = Request::new(self.query.clone()).variables(self.variables.clone());
        request.operation_name = self.operation_name.clone();
        request.set_parsed_query(self.document.clone());

        request
    }

    /// Takes out of a response what stood in for selections without fields.
    pub fn clean(&self, response: &mut Response) {
        if self.has_stand_ins {
            remove_stand_ins(&mut response.data);
        }
    }

    /// The fields the operation asks for.
    pub fn root_fields(&self) -> impl Iterator<Item = &str> {
        let operations = self.document.operations.iter();
        operations.flat_map(|(_, operation)| &operation.node.selection_set.node.items).filter_map(|s| match &s.node {
            Selection::Field(field) => Some(field.node.name.node.as_str()),
            _ => None,
        })
    }
}

/// The operation of a document that a request runs.
#[derive(Clone)]
pub(crate) struct Operation {
    pub kind: OperationType,
    pub name: Option<String>,
}

impl Operation {
    /// The operation called `name`, or the only one.
    pub fn of(document: &ExecutableDocument, name: Option<&str>) -> Option<Self> {
        let (name, operation) = selected(document, name)?;
        Some(Self { kind: operation.node.ty, name: name.map(|n| n.to_string()) })
    }
}

/// Parses the document of `request`, unless it is too long or nested too deep.
/// `limits` are those for clients; `None` for a document rumble wrote itself.
pub(crate) fn read<'r>(request: &'r mut Request, limits: Option<&Limits>) -> Result<&'r ExecutableDocument> {
    if let Some(max) = limits.and_then(|limits| limits.max_document_bytes).filter(|max| request.query.len() > *max) {
        return Err(refusal(format!("the document is longer than {max} bytes")));
    }

    check_nesting(&request.query)?;

    request.parsed_query()
}

/// Checks the `document` that [`read`] got from `request`, and rewrites its
/// operation. async-graphql checks the document as the client wrote it first
/// when the operation is another one afterwards.
pub(crate) async fn prepare(
    schema: &Schema,
    request: &Request,
    document: Result<ExecutableDocument>,
    limits: Option<&Limits>,
) -> Result<Prepared, Vec<ServerError>> {
    let refused = |e: ServerError| vec![e];
    let document = document.map_err(refused)?;
    check_size(&document, limits).map_err(refused)?;
    check_variable_types(&document, schema.registry()).map_err(refused)?;

    let rewritten = rewrite(request, &document, schema.registry());
    let unchanged = matches!(&rewritten, Some(Ok(rewritten)) if rewritten.unchanged);
    if !unchanged {
        check_original(schema, request, document).await?;
    }

    match rewritten {
        Some(rewritten) => Ok(rewritten.map_err(refused)?.prepared),
        None => Err(refused(refusal("the document has no operation to run"))),
    }
}

/// Lets async-graphql check the document as the client wrote it.
async fn check_original(
    schema: &Schema,
    request: &Request,
    document: ExecutableDocument,
) -> Result<(), Vec<ServerError>> {
    let mut check = Request::new(request.query.clone()).variables(request.variables.clone());
    check.operation_name = request.operation_name.clone();
    let used = variables_of_typenames(&document);
    check.set_parsed_query(document);

    let mut errors = schema.execute(check.data(ValidateOnly)).await.errors;
    errors.retain(|e| !is_used_after_all(e, &used));

    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

fn refusal(message: impl Into<String>) -> ServerError {
    ServerError::new(message, None)
}

/// Goes through the tokens of a document without using the stack.
fn check_nesting(text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth = depth.saturating_sub(1),
            _ => {}
        }

        if depth > MAX_NESTING {
            return Err(refusal(format!("the document is nested deeper than {MAX_NESTING} levels")));
        }

        at = match bytes[at] {
            b'#' => line_end(bytes, at),
            b'"' => string_end(bytes, at).ok_or_else(|| refusal("a block string is not closed"))?,
            _ => at + 1,
        };
    }

    Ok(())
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..].iter().position(|b| matches!(b, b'\n' | b'\r')).map_or(bytes.len(), |length| from + length)
}

/// The end of the string that starts at `from`. One that is not closed ends
/// with its line, and the parser refuses it. `None` for a block that is not
/// closed: the parser takes its quotes for empty strings and goes on.
fn string_end(bytes: &[u8], from: usize) -> Option<usize> {
    let block = bytes[from..].starts_with(b"\"\"\"");
    let mut at = from + if block { 3 } else { 1 };
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if !block => at += 2,
            b'\\' if bytes[at..].starts_with(b"\\\"\"\"") => at += 4,
            b'"' if !block => return Some(at + 1),
            b'"' if bytes[at..].starts_with(b"\"\"\"") => return Some(at + 3),
            b'\n' | b'\r' if !block => return Some(at),
            _ => at += 1,
        }
    }

    (!block).then_some(bytes.len())
}

/// Refuses variables of types the schema does not have: async-graphql panics
/// on lists of them.
fn check_variable_types(document: &ExecutableDocument, registry: &Registry) -> Result<()> {
    let variables = document.operations.iter().flat_map(|(_, operation)| &operation.node.variable_definitions);
    for variable in variables {
        let ty = variable.node.var_type.node.to_string();
        let name = ty.trim_matches(['[', ']', '!']);
        if !registry.types.contains_key(name) {
            return Err(ServerError::new(format!("Unknown type \"{name}\""), Some(variable.pos)));
        }
    }

    Ok(())
}

/// Refuses a document that asks for too much. `limits` are those for clients;
/// `None` for a document rumble wrote itself.
fn check_size(document: &ExecutableDocument, limits: Option<&Limits>) -> Result<()> {
    if let Some(max) = limits.and_then(|limits| limits.max_aliases) {
        let sets = document.operations.iter().map(|(_, o)| &o.node.selection_set);
        let sets = sets.chain(document.fragments.values().map(|f| &f.node.selection_set));
        if sets.map(|set| aliases(&set.node)).sum::<usize>() > max {
            return Err(refusal(format!("the document has more than {max} aliases")));
        }
    }

    let max_complexity = limits.map_or(Some(usize::MAX), |limits| limits.max_complexity);
    let mut size = Size {
        document,
        max_directives: limits.and_then(|limits| limits.max_directives),
        max_selections: max_complexity.map_or(MAX_SELECTIONS, |max| max.saturating_mul(2).max(MAX_SELECTIONS)),
        selections: 0,
        fields: 0,
        depth: 0,
        spreading: vec![],
    };

    for (_, operation) in document.operations.iter() {
        size.visit(&operation.node.selection_set, 0, 0)?;
    }

    let (fields, depth) = (size.fields, size.depth);

    // unused ones are only refused later, by checks that follow them
    for fragment in document.fragments.values() {
        size.visit(&fragment.node.selection_set, 0, 0)?;
    }

    if max_complexity.is_some_and(|max| fields > max) {
        return Err(refusal("Query is too complex."));
    }

    if limits.and_then(|limits| limits.max_depth).is_some_and(|max| depth > max) {
        return Err(refusal("Query is nested too deep."));
    }

    Ok(())
}

fn aliases(set: &SelectionSet) -> usize {
    set.items
        .iter()
        .map(|s| match &s.node {
            Selection::Field(f) => usize::from(f.node.alias.is_some()) + aliases(&f.node.selection_set.node),
            Selection::InlineFragment(f) => aliases(&f.node.selection_set.node),
            Selection::FragmentSpread(_) => 0,
        })
        .sum()
}

/// Counts what a document asks for with its fragments written out, and stops
/// as soon as that is too much.
struct Size<'d> {
    document: &'d ExecutableDocument,
    max_directives: Option<usize>,
    max_selections: usize,
    selections: usize,
    fields: usize,

    /// Of the deepest field.
    depth: usize,

    /// The fragments around a selection.
    spreading: Vec<&'d str>,
}

impl<'d> Size<'d> {
    /// `depth` counts the fields around `set`, and `nesting` the fragments, too.
    fn visit(&mut self, set: &'d Positioned<SelectionSet>, depth: usize, nesting: usize) -> Result<()> {
        if nesting > MAX_NESTING {
            return Err(refusal(format!("the document is nested deeper than {MAX_NESTING} levels")));
        }

        for selection in &set.node.items {
            self.selections += 1;
            if self.selections > self.max_selections {
                return Err(refusal("Query is too complex."));
            }

            match &selection.node {
                Selection::Field(field) => {
                    self.check_directives(field)?;
                    self.fields += 1;
                    self.depth = self.depth.max(depth + 1);
                    self.visit(&field.node.selection_set, depth + 1, nesting + 1)?;
                }
                Selection::InlineFragment(fragment) => self.visit(&fragment.node.selection_set, depth, nesting + 1)?,
                Selection::FragmentSpread(spread) => {
                    let name = spread.node.fragment_name.node.as_str();
                    // an unknown one is refused by the checks
                    let Some(fragment) = self.document.fragments.get(name) else { continue };
                    if self.spreading.contains(&name) {
                        return Err(ServerError::new(format!("Cannot spread fragment \"{name}\""), Some(spread.pos)));
                    }

                    self.spreading.push(name);
                    self.visit(&fragment.node.selection_set, depth, nesting + 1)?;
                    self.spreading.pop();
                }
            }
        }

        Ok(())
    }

    fn check_directives(&self, field: &Positioned<Field>) -> Result<()> {
        match self.max_directives {
            Some(max) if field.node.directives.len() > max => {
                let name = &field.node.name.node;
                let message = format!("The number of directives on the field `{name}` cannot be greater than `{max}`");
                Err(ServerError::new(message, Some(field.pos)))
            }
            _ => Ok(()),
        }
    }
}

/// What [`rewrite`] made of an operation.
struct Rewritten {
    prepared: Prepared,

    /// The document already was as it should be.
    unchanged: bool,
}

/// The operation `request` runs, rewritten; `None` when the document has no
/// such operation. async-graphql has to check the original as well, unless it
/// is `unchanged`.
fn rewrite(request: &Request, document: &ExecutableDocument, registry: &Registry) -> Option<Result<Rewritten>> {
    let (_, operation) = selected(document, request.operation_name.as_deref())?;
    Some(rewrite_operation(request, document, operation, registry))
}

/// The operation called `name`, or the only one.
fn selected<'d>(
    document: &'d ExecutableDocument,
    name: Option<&str>,
) -> Option<(Option<&'d Name>, &'d Positioned<OperationDefinition>)> {
    let mut operations = document.operations.iter();
    match name {
        Some(name) => operations.find(|(found, _)| found.is_some_and(|found| found.as_str() == name)),
        None => operations.next().filter(|_| operations.next().is_none()),
    }
}

fn rewrite_operation(
    request: &Request,
    document: &ExecutableDocument,
    operation: &Positioned<OperationDefinition>,
    registry: &Registry,
) -> Result<Rewritten> {
    let root = match operation.node.ty {
        OperationType::Query => Some(registry.query_type.as_str()),
        OperationType::Mutation => registry.mutation_type.as_deref(),
        OperationType::Subscription => registry.subscription_type.as_deref(),
    };

    let mut rewriter = Rewriter {
        fragments: document,
        registry,
        variables: HashMap::new(),
        values_left: 0,
        unchanged: operation.node.variable_definitions.is_empty(),
        has_stand_ins: false,
    };

    rewriter.read_variables(&operation.node, &request.variables)?;
    let selection_set = rewriter.merge(vec![&operation.node.selection_set], root)?;
    let Rewriter { unchanged, has_stand_ins, .. } = rewriter;

    let prepared = if unchanged {
        Prepared {
            query: request.query.clone(),
            document: document.clone(),
            operation_name: request.operation_name.clone(),
            variables: request.variables.clone(),
            has_stand_ins,
        }
    } else {
        let rewritten = OperationDefinition {
            ty: operation.node.ty,
            variable_definitions: vec![],
            directives: vec![],
            selection_set,
        };

        Prepared {
            query: request.query.clone(),
            document: ExecutableDocument {
                operations: DocumentOperations::Single(Positioned::new(rewritten, operation.pos)),
                fragments: HashMap::new(),
            },
            operation_name: None,
            variables: Variables::default(),
            has_stand_ins,
        }
    };

    Ok(Rewritten { prepared, unchanged })
}

struct Rewriter<'d> {
    fragments: &'d ExecutableDocument,
    registry: &'d Registry,

    /// The variables of the operation; `None` for one without a value.
    variables: HashMap<&'d str, Option<Variable>>,

    /// See [`MAX_VALUES`].
    values_left: usize,

    unchanged: bool,
    has_stand_ins: bool,
}

struct Variable {
    value: Value,
    bytes: usize,
}

/// The selections of one response key.
struct Merged<'d> {
    first: &'d Positioned<Field>,
    arguments: Vec<(Positioned<Name>, Positioned<Written>)>,
    selection_sets: Vec<&'d Positioned<SelectionSet>>,
}

impl<'d> Rewriter<'d> {
    fn read_variables(&mut self, operation: &'d OperationDefinition, sent: &Variables) -> Result<()> {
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
            self.variables.insert(name, variable);
        }

        self.values_left = MAX_VALUES.max(bytes.saturating_mul(8));

        Ok(())
    }

    /// One selection of all fields of `sets`, whose object has the type
    /// `parent`, if that is known.
    fn merge(
        &mut self,
        sets: Vec<&'d Positioned<SelectionSet>>,
        parent: Option<&str>,
    ) -> Result<Positioned<SelectionSet>> {
        let Some(first) = sets.first() else { return Ok(Positioned::new(SelectionSet::default(), Pos::default())) };
        let pos = first.pos;
        let had_selections = sets.iter().any(|set| !set.node.items.is_empty());
        let fields = parent.and_then(|parent| self.registry.types.get(parent)).and_then(MetaType::fields);

        let mut merged: IndexMap<&'d str, Merged<'d>> = IndexMap::new();
        for set in sets {
            self.collect(set, fields, &mut merged)?;
        }

        let mut items = Vec::with_capacity(merged.len());
        for Merged { first, arguments, selection_sets } in merged.into_values() {
            let ty = fields.and_then(|fields| fields.get(first.node.name.node.as_str())).map(|field| named(&field.ty));
            let field = Field {
                alias: first.node.alias.clone(),
                name: first.node.name.clone(),
                arguments,
                directives: vec![],
                selection_set: self.merge(selection_sets, ty)?,
            };

            items.push(Positioned::new(Selection::Field(Positioned::new(field, first.pos)), first.pos));
        }

        if items.is_empty() && had_selections {
            self.has_stand_ins = true;
            let name = |name| Positioned::new(Name::new(name), pos);
            let field = Field {
                alias: Some(name(STAND_IN)),
                name: name("__typename"),
                arguments: vec![],
                directives: vec![],
                selection_set: Positioned::default(),
            };

            items.push(Positioned::new(Selection::Field(Positioned::new(field, pos)), pos));
        }

        Ok(Positioned::new(SelectionSet { items }, pos))
    }

    fn collect(
        &mut self,
        set: &'d Positioned<SelectionSet>,
        fields: Option<&IndexMap<String, async_graphql::registry::MetaField>>,
        merged: &mut IndexMap<&'d str, Merged<'d>>,
    ) -> Result<()> {
        for selection in &set.node.items {
            match &selection.node {
                Selection::Field(field) => {
                    if !self.is_included(&field.node.directives)? {
                        continue;
                    }

                    let name = field.node.name.node.as_str();
                    let expected = fields.and_then(|fields| fields.get(name)).map(|field| &field.args);
                    let arguments = self.arguments(field, expected)?;
                    match merged.entry(field.node.response_key().node.as_str()) {
                        async_graphql::indexmap::map::Entry::Vacant(entry) => {
                            let selection_sets = vec![&field.node.selection_set];
                            entry.insert(Merged { first: field, arguments, selection_sets });
                        }
                        async_graphql::indexmap::map::Entry::Occupied(mut entry) => {
                            self.unchanged = false;
                            check_same(entry.key(), entry.get(), field, &arguments)?;
                            entry.get_mut().selection_sets.push(&field.node.selection_set);
                        }
                    }
                }
                // the checks made sure that the type is that of the object: there
                // are no interfaces and unions
                Selection::InlineFragment(fragment) => {
                    self.unchanged = false;
                    if self.is_included(&fragment.node.directives)? {
                        self.collect(&fragment.node.selection_set, fields, merged)?;
                    }
                }
                Selection::FragmentSpread(spread) => {
                    self.unchanged = false;
                    let fragments = self.fragments;
                    if self.is_included(&spread.node.directives)?
                        && let Some(fragment) = fragments.fragments.get(&spread.node.fragment_name.node)
                    {
                        self.collect(&fragment.node.selection_set, fields, merged)?;
                    }
                }
            }
        }

        Ok(())
    }

    /// What `@skip` and `@include` say.
    fn is_included(&mut self, directives: &'d [Positioned<Directive>]) -> Result<bool> {
        let mut included = true;
        for directive in directives {
            self.unchanged = false;
            let wanted = match directive.node.name.node.as_str() {
                "include" => true,
                "skip" => false,
                // the checks refuse it
                _ => continue,
            };

            let condition = directive.node.get_argument("if").and_then(|value| self.value(&value.node));
            let Some(Value::Boolean(condition)) = condition else {
                let message = format!("the condition of `@{}` has no value", directive.node.name.node);
                return Err(ServerError::new(message, Some(directive.pos)));
            };

            included &= condition == wanted;
        }

        Ok(included)
    }

    /// The arguments of a field that have a value, checked for what
    /// async-graphql doesn't.
    fn arguments(
        &mut self,
        field: &'d Positioned<Field>,
        expected: Option<&IndexMap<String, MetaInputValue>>,
    ) -> Result<Vec<(Positioned<Name>, Positioned<Written>)>> {
        let mut arguments = Vec::with_capacity(field.node.arguments.len());
        for (name, written) in &field.node.arguments {
            let value = self.value(&written.node);
            if self.values_left == 0 {
                return Err(refusal("Query is too complex."));
            }

            let Some(value) = value else { continue };
            if let Some(expected) = expected.and_then(|expected| expected.get(name.node.as_str())) {
                self.check(&expected.ty, &value).map_err(|problem| {
                    let message = format!("Invalid value for argument \"{}\", {problem}", name.node);
                    ServerError::new(message, Some(written.pos))
                })?;
            }

            arguments.push((name.clone(), Positioned::new(value.into_value(), written.pos)));
        }

        Ok(arguments)
    }

    /// The value of what the document says; `None` for a variable without one,
    /// and once `values_left` is used up.
    fn value(&mut self, written: &'d Written) -> Option<Value> {
        let bytes = match written {
            Written::Variable(name) => self.variables.get(name.as_str())?.as_ref().map_or(0, |v| v.bytes),
            Written::String(text) => VALUE_BYTES + text.len(),
            _ => VALUE_BYTES,
        };

        self.values_left = self.values_left.saturating_sub(bytes);
        if self.values_left == 0 {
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
                Value::List(items.iter().map(|item| self.value(item).unwrap_or(Value::Null)).collect())
            }
            Written::Object(fields) => {
                Value::Object(fields.iter().filter_map(|(name, v)| Some((name.clone(), self.value(v)?))).collect())
            }
        })
    }

    /// Checks that an `Int` has 32 bits, which async-graphql doesn't.
    fn check(&self, ty: &str, value: &Value) -> Result<(), String> {
        match (value, self.registry.types.get(named(ty))) {
            (Value::List(items), _) => items.iter().try_for_each(|value| self.check(ty, value)),
            (Value::Number(n), _) if named(ty) == "Int" && n.as_i64().is_none_or(|n| i32::try_from(n).is_err()) => {
                Err(format!("expected type \"Int\", got {n}"))
            }
            (Value::Object(sent), Some(MetaType::InputObject { input_fields, .. })) => sent
                .iter()
                .filter_map(|(name, value)| Some((input_fields.get(name.as_str())?, value)))
                .try_for_each(|(field, value)| self.check(&field.ty, value)),
            _ => Ok(()),
        }
    }
}

/// `T` of `[T!]!`.
fn named(ty: &str) -> &str {
    ty.trim_matches(|c| matches!(c, '[' | ']' | '!'))
}

/// Two selections of one response key have to ask for the same.
fn check_same(
    key: &str,
    merged: &Merged<'_>,
    field: &Positioned<Field>,
    arguments: &[(Positioned<Name>, Positioned<Written>)],
) -> Result<()> {
    const HINT: &str = "Use different aliases on the fields to fetch both if this was intentional.";

    let (one, other) = (&merged.first.node.name.node, &field.node.name.node);
    let message = if one != other {
        format!("Fields \"{key}\" conflict because \"{one}\" and \"{other}\" are different fields. {HINT}")
    } else if !same_arguments(&merged.arguments, arguments) {
        format!("Fields \"{key}\" conflict because they have differing arguments. {HINT}")
    } else {
        return Ok(());
    };

    let mut error = ServerError::new(message, Some(merged.first.pos));
    error.locations.push(field.pos);
    Err(error)
}

fn same_arguments(
    one: &[(Positioned<Name>, Positioned<Written>)],
    other: &[(Positioned<Name>, Positioned<Written>)],
) -> bool {
    let value = |name: &Name| other.iter().find(|(n, _)| n.node == *name).map(|(_, v)| &v.node);
    one.len() == other.len() && one.iter().all(|(name, v)| value(&name.node) == Some(&v.node))
}

/// What a value takes besides its text, roughly.
const VALUE_BYTES: usize = 32;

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

fn remove_stand_ins(data: &mut Value) {
    match data {
        Value::List(items) => items.iter_mut().for_each(remove_stand_ins),
        Value::Object(fields) => {
            fields.shift_remove(STAND_IN);
            fields.values_mut().for_each(remove_stand_ins);
        }
        _ => {}
    }
}

/// Data of a request that is only to be checked.
struct ValidateOnly;

/// The variables in directives of `__typename`, which async-graphql overlooks.
/// Those in selections that are skipped count, too.
fn variables_of_typenames(document: &ExecutableDocument) -> Vec<String> {
    let operations = document.operations.iter().map(|(_, operation)| &operation.node.selection_set.node);
    let fragments = document.fragments.values().map(|fragment| &fragment.node.selection_set.node);
    let mut sets: Vec<&SelectionSet> = operations.chain(fragments).collect();

    let mut found = Vec::new();
    while let Some(set) = sets.pop() {
        for selection in &set.items {
            match &selection.node {
                Selection::Field(field) if field.node.name.node == "__typename" => {
                    let arguments = field.node.directives.iter().flat_map(|directive| &directive.node.arguments);
                    found.extend(arguments.filter_map(|(_, value)| match &value.node {
                        Written::Variable(name) => Some(name.to_string()),
                        _ => None,
                    }));
                }
                Selection::Field(field) => sets.push(&field.node.selection_set.node),
                Selection::InlineFragment(fragment) => sets.push(&fragment.node.selection_set.node),
                Selection::FragmentSpread(_) => {}
            }
        }
    }

    found
}

/// Whether `error` is about a variable that is `used` after all.
fn is_used_after_all(error: &ServerError, used: &[String]) -> bool {
    let unused = error.message.strip_prefix("Variable \"$").filter(|_| error.message.contains("not used"));
    unused.and_then(|rest| rest.split('"').next()).is_some_and(|name| used.iter().any(|used| used == name))
}

/// Splits checking a document from running the one made of it.
pub(crate) struct Phases;

impl ExtensionFactory for Phases {
    fn create(&self) -> std::sync::Arc<dyn Extension> {
        std::sync::Arc::new(Self)
    }
}

#[async_trait::async_trait]
impl Extension for Phases {
    async fn execute(
        &self,
        ctx: &ExtensionContext<'_>,
        operation_name: Option<&str>,
        next: NextExecute<'_>,
    ) -> Response {
        if ctx.data_opt::<ValidateOnly>().is_some() {
            return Response::default();
        }

        next.run(ctx, operation_name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_brackets_outside_of_texts() {
        let deep = "[".repeat(MAX_NESTING + 1);
        assert!(check_nesting(&format!("{{ a(b: {deep}")).is_err());
        assert!(check_nesting(&format!("{{ a(b: \"{deep}\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\\\"{deep}\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\"\"\n\" \\\"\"\" {deep}\n\"\"\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a # {deep}\n b }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\") c(d: {deep}")).is_err());
        assert!(check_nesting(&"{ a(b: [1]) } ".repeat(200)).is_ok());
    }
}
