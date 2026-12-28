//! The one pass over a client's document before a request runs: it bounds the
//! work the document can cause, and turns the operation into one without
//! fragments, directives and variables, where each response key occurs once
//! per level. async-graphql and the planner (see `plan`) only see that one.
//!
//! async-graphql 7 runs a field once per selection, reads a relation selected
//! twice by one of its selections only, and doesn't know variables without a
//! value. It still checks the document the client wrote ([`ValidateOnly`]).

use std::collections::HashMap;

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextExecute, NextValidation};
use async_graphql::indexmap::IndexMap;
use async_graphql::parser::types::{
    Directive, DocumentOperations, ExecutableDocument, Field, OperationDefinition, Selection, SelectionSet,
};
use async_graphql::registry::{MetaInputValue, MetaType, Registry};
use async_graphql::{
    CacheControl, Name, Pos, Positioned, Request, Response, ServerError, ValidationResult, Value, Variables,
};
use async_graphql_value::Value as Written;

use crate::Limits;

/// Brackets a document, or the value of a variable, may open inside of each
/// other. The parser and the checks behind it use the stack for every level,
/// so this holds with all limits lifted.
const MAX_NESTING: usize = 64;

/// Selections a document may have once its fragments are written out, unless
/// the complexity limit allows more. Holds with all limits lifted, too.
const MAX_SELECTIONS: usize = 10_000;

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

    /// async-graphql checked the document this one was made from.
    checked: bool,

    /// Some selections had no field left.
    has_stand_ins: bool,
}

impl Prepared {
    pub fn request(&self) -> Request {
        let mut request = Request::new(self.query.clone()).variables(self.variables.clone());
        request.operation_name = self.operation_name.clone();
        request.set_parsed_query(self.document.clone());

        if self.checked { request.data(Checked) } else { request }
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

/// Parses the document of `request`, unless it is too long or nested too deep.
pub(crate) fn read(request: &mut Request, max_bytes: Option<usize>) -> Result<&ExecutableDocument> {
    if let Some(max) = max_bytes.filter(|max| request.query.len() > *max) {
        return Err(refusal(format!("the document is longer than {max} bytes")));
    }

    let gaps = scan(&request.query)?;
    if !gaps.is_empty() {
        close_gaps(&mut request.query, &gaps);
    }

    request.parsed_query()
}

fn refusal(message: impl Into<String>) -> ServerError {
    ServerError::new(message, None)
}

/// White space between a type and its `!`, which async-graphql can't parse:
/// where the type ends, and where the `!` is.
type Gap = (usize, usize);

/// Goes through the tokens of a document without using the stack.
fn scan(text: &str) -> Result<Vec<Gap>> {
    let bytes = text.as_bytes();
    let mut gaps = Vec::new();
    let mut depth = 0usize;
    let mut token_end = 0;
    let mut at = 0;
    while at < bytes.len() {
        let end = match bytes[at] {
            b'#' => {
                at = line_end(bytes, at);
                continue;
            }
            b' ' | b',' | b'\t' | b'\n' | b'\r' => {
                at += 1;
                continue;
            }
            b'"' => string_end(bytes, at),
            _ => at + 1,
        };

        match bytes[at] {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth = depth.saturating_sub(1),
            b'!' if token_end < at => gaps.push((token_end, at)),
            _ => {}
        }

        if depth > MAX_NESTING {
            return Err(refusal(format!("the document is nested deeper than {MAX_NESTING} levels")));
        }

        at = end;
        token_end = end;
    }

    Ok(gaps)
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..].iter().position(|b| matches!(b, b'\n' | b'\r')).map_or(bytes.len(), |length| from + length)
}

/// The end of the string that starts at `from`. One that is not closed ends
/// with its line, and the parser refuses it.
fn string_end(bytes: &[u8], from: usize) -> usize {
    let block = bytes[from..].starts_with(b"\"\"\"");
    let mut at = from + if block { 3 } else { 1 };
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if !block => at += 2,
            b'\\' if bytes[at..].starts_with(b"\\\"\"\"") => at += 4,
            b'"' if !block => return at + 1,
            b'"' if bytes[at..].starts_with(b"\"\"\"") => return at + 3,
            b'\n' | b'\r' if !block => return at,
            _ => at += 1,
        }
    }

    bytes.len()
}

/// Puts each `!` right behind its type. The length stays, and so do the
/// positions of everything else.
fn close_gaps(text: &mut String, gaps: &[Gap]) {
    let mut bytes = std::mem::take(text).into_bytes();
    for (type_end, mark) in gaps {
        // a gap is white space and comments, which may hold longer characters
        bytes[*type_end..=*mark].iter_mut().filter(|b| !matches!(b, b'\n' | b'\r')).for_each(|b| *b = b' ');
        bytes[*type_end] = b'!';
    }

    *text = String::from_utf8(bytes).expect("whole characters were replaced");
}

/// Refuses a document that asks for too much. `limits` are those for clients;
/// `None` for a document rumble wrote itself.
pub(crate) fn check_size(document: &ExecutableDocument, limits: Option<&Limits>) -> Result<()> {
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
pub(crate) struct Rewritten {
    pub prepared: Prepared,

    /// Variables the operation uses.
    pub used: Vec<String>,

    /// The document already was as it should be.
    pub unchanged: bool,
}

/// The operation `request` runs, rewritten; `None` when the document has no
/// such operation. async-graphql has to check the original as well, unless it
/// is `unchanged`.
pub(crate) fn rewrite(
    request: &Request,
    document: &ExecutableDocument,
    registry: &Registry,
) -> Option<Result<Rewritten>> {
    let (_, operation) = selected(document, request.operation_name.as_deref())?;
    Some(rewrite_operation(request, document, operation, registry))
}

/// The operation called `name`, or the only one.
pub(crate) fn selected<'d>(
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
        async_graphql::parser::types::OperationType::Query => Some(registry.query_type.as_str()),
        async_graphql::parser::types::OperationType::Mutation => registry.mutation_type.as_deref(),
        async_graphql::parser::types::OperationType::Subscription => registry.subscription_type.as_deref(),
    };

    let mut rewriter = Rewriter {
        fragments: document,
        registry,
        variables: HashMap::new(),
        used: vec![],
        unchanged: operation.node.variable_definitions.is_empty(),
        has_stand_ins: false,
    };

    rewriter.read_variables(&operation.node, &request.variables)?;
    let selection_set = rewriter.merge(vec![&operation.node.selection_set], root)?;
    let Rewriter { used, unchanged, has_stand_ins, .. } = rewriter;

    let prepared = if unchanged {
        Prepared {
            query: request.query.clone(),
            document: document.clone(),
            operation_name: request.operation_name.clone(),
            variables: request.variables.clone(),
            checked: false,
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
            checked: true,
            has_stand_ins,
        }
    };

    Ok(Rewritten { prepared, used, unchanged })
}

struct Rewriter<'d> {
    fragments: &'d ExecutableDocument,
    registry: &'d Registry,

    /// The variables of the operation; `None` for one without a value.
    variables: HashMap<&'d str, Option<Value>>,

    used: Vec<String>,
    unchanged: bool,
    has_stand_ins: bool,
}

/// The selections of one response key.
struct Merged<'d> {
    first: &'d Positioned<Field>,
    arguments: Vec<(Positioned<Name>, Positioned<Written>)>,
    selection_sets: Vec<&'d Positioned<SelectionSet>>,
}

impl<'d> Rewriter<'d> {
    fn read_variables(&mut self, operation: &'d OperationDefinition, sent: &Variables) -> Result<()> {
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

            self.variables.insert(name, value);
        }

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
            let Some(value) = self.value(&written.node) else { continue };
            if let Some(expected) = expected.and_then(|expected| expected.get(name.node.as_str())) {
                self.check(&expected.ty, &value).map_err(|problem| {
                    let message = format!("Invalid value for argument \"{}\", {problem}", name.node);
                    ServerError::new(message, Some(written.pos))
                })?;
            }

            arguments.push((name.clone(), Positioned::new(value.into_value(), written.pos)));
        }

        let has = |name: &str| arguments.iter().any(|(sent, _)| sent.node.as_str() == name);
        let missing = expected.into_iter().flat_map(IndexMap::values).find(|arg| is_required(arg) && !has(&arg.name));
        // without variables, the checks find that
        if let Some(missing) = missing.filter(|_| !self.variables.is_empty()) {
            let message = format!(
                "Field \"{}\" argument \"{}\" of type \"{}\" is required but not provided",
                field.node.name.node, missing.name, missing.ty
            );

            return Err(ServerError::new(message, Some(field.pos)));
        }

        Ok(arguments)
    }

    /// The value of what the document says; `None` for a variable without one.
    fn value(&mut self, written: &'d Written) -> Option<Value> {
        Some(match written {
            Written::Variable(name) => {
                self.used.push(name.to_string());
                return self.variables.get(name.as_str()).cloned().flatten();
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

    /// Checks what variables can break, as they come without a value or with
    /// null, and that an `Int` has 32 bits. async-graphql checked the rest.
    fn check(&self, ty: &str, value: &Value) -> Result<(), String> {
        if let Some(ty) = ty.strip_suffix('!') {
            return match value {
                Value::Null => Err(format!("expected type \"{ty}!\", got null")),
                value => self.check(ty, value),
            };
        }

        if let Some(item) = ty.strip_prefix('[').and_then(|ty| ty.strip_suffix(']')) {
            return match value {
                Value::List(items) => items.iter().try_for_each(|value| self.check(item, value)),
                Value::Null => Ok(()),
                // GraphQL takes a single value for a list of one
                value => self.check(item, value),
            };
        }

        match (value, self.registry.types.get(ty)) {
            (Value::Number(n), _) if ty == "Int" && n.as_i64().is_none_or(|n| i32::try_from(n).is_err()) => {
                Err(format!("expected type \"Int\", got {n}"))
            }
            (Value::Object(sent), Some(MetaType::InputObject { input_fields, .. })) => {
                input_fields.values().try_for_each(|field| match sent.get(field.name.as_str()) {
                    Some(value) => {
                        self.check(&field.ty, value).map_err(|problem| format!("`{}`: {problem}", field.name))
                    }
                    None if is_required(field) => Err(format!("`{}` of \"{ty}\" is missing", field.name)),
                    None => Ok(()),
                })
            }
            _ => Ok(()),
        }
    }
}

fn is_required(value: &MetaInputValue) -> bool {
    value.ty.ends_with('!') && value.default_value.is_none()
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

/// Data of a request whose document async-graphql already checked.
struct Checked;

/// Data of a request that is only to be checked.
pub(crate) struct ValidateOnly;

/// Whether `error` is about a variable that is used after all: async-graphql
/// overlooks the directives of `__typename`.
pub(crate) fn is_used_after_all(error: &ServerError, used: &[String]) -> bool {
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
    async fn validation(
        &self,
        ctx: &ExtensionContext<'_>,
        next: NextValidation<'_>,
    ) -> Result<ValidationResult, Vec<ServerError>> {
        if ctx.data_opt::<Checked>().is_none() {
            return next.run(ctx).await;
        }

        Ok(ValidationResult { cache_control: CacheControl::default(), complexity: 0, depth: 0 })
    }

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
        assert!(scan(&format!("{{ a(b: {deep}")).is_err());
        assert!(scan(&format!("{{ a(b: \"{deep}\") }}")).is_ok());
        assert!(scan(&format!("{{ a(b: \"\\\"{deep}\") }}")).is_ok());
        assert!(scan(&format!("{{ a(b: \"\"\"\n\" \\\"\"\" {deep}\n\"\"\") }}")).is_ok());
        assert!(scan(&format!("{{ a # {deep}\n b }}")).is_ok());
        assert!(scan(&format!("{{ a(b: \"\") c(d: {deep}")).is_err());
        assert!(scan(&"{ a(b: [1]) } ".repeat(200)).is_ok());
    }

    #[test]
    fn moves_the_mark_of_a_type() {
        let mut text = "query ($a: Int # zwölf\n !, $b: [Int!] !) { c }".to_owned();
        let gaps = scan(&text).unwrap();
        let length = text.len();
        close_gaps(&mut text, &gaps);
        assert_eq!(text.len(), length);
        assert!(text.starts_with("query ($a: Int!") && text.contains("[Int!]! "), "{text}");
        assert!(async_graphql::parser::parse_query(&text).is_ok());
    }
}
