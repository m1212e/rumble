//! Turns an operation into one without fragments, directives and variables,
//! where each response key occurs once per level.

use std::collections::HashMap;

use async_graphql::indexmap::IndexMap;
use async_graphql::indexmap::map::Entry;
use async_graphql::parser::types::{
    Directive, DocumentOperations, ExecutableDocument, Field, OperationDefinition, OperationType, Selection,
    SelectionSet,
};
use async_graphql::registry::{MetaField, MetaInputValue, MetaType, MetaTypeName, Registry};
use async_graphql::{Name, Pos, Positioned, Request, ServerError, Value, Variables};
use async_graphql_value::Value as Written;

use super::values::{Values, check_ints};
use super::{Prepared, Result, refusal, selected};

/// The alias of a field that stands in for a selection without fields, which
/// async-graphql can't run. [`Prepared::clean`] takes it out of the response.
const STAND_IN: &str = "__rumbleEmpty";

/// What [`rewrite`] made of an operation.
pub(super) struct Rewritten {
    pub(super) prepared: Prepared,

    /// The document already was as it should be.
    pub(super) unchanged: bool,
}

/// The operation `request` runs, rewritten; `None` when the document has no
/// such operation. async-graphql has to check the original as well, unless it
/// is `unchanged`.
pub(super) fn rewrite(
    request: &Request,
    document: &ExecutableDocument,
    registry: &Registry,
) -> Option<Result<Rewritten>> {
    let (_, operation) = selected(document, request.operation_name.as_deref())?;
    Some(rewrite_operation(request, document, operation, registry))
}

fn rewrite_operation(
    request: &Request,
    document: &ExecutableDocument,
    operation: &Positioned<OperationDefinition>,
    registry: &Registry,
) -> Result<Rewritten> {
    let root = root_type(registry, operation.node.ty);
    let mut rewriter = Rewriter {
        fragments: document,
        registry,
        values: Values::read(&operation.node, &request.variables)?,
        unchanged: operation.node.variable_definitions.is_empty(),
        has_stand_ins: false,
    };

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

/// The type an operation of this `kind` selects from, if the schema has it.
pub(super) fn root_type(registry: &Registry, kind: OperationType) -> Option<&str> {
    match kind {
        OperationType::Query => Some(registry.query_type.as_str()),
        OperationType::Mutation => registry.mutation_type.as_deref(),
        OperationType::Subscription => registry.subscription_type.as_deref(),
    }
}

struct Rewriter<'d> {
    fragments: &'d ExecutableDocument,
    registry: &'d Registry,

    values: Values<'d>,

    /// See [`Rewritten`].
    unchanged: bool,

    /// See [`Prepared`].
    has_stand_ins: bool,
}

/// The selections of one response key.
struct Merged<'d> {
    first: &'d Positioned<Field>,
    arguments: Vec<(Positioned<Name>, Positioned<Written>)>,
    selection_sets: Vec<&'d Positioned<SelectionSet>>,
}

impl<'d> Rewriter<'d> {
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
            let ty = fields
                .and_then(|fields| fields.get(first.node.name.node.as_str()))
                .map(|field| MetaTypeName::concrete_typename(&field.ty));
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
        fields: Option<&IndexMap<String, MetaField>>,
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
                        Entry::Vacant(entry) => {
                            let selection_sets = vec![&field.node.selection_set];
                            entry.insert(Merged { first: field, arguments, selection_sets });
                        }
                        Entry::Occupied(mut entry) => {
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

            let condition = directive.node.get_argument("if").and_then(|value| self.values.resolve(&value.node));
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
            let value = self.values.resolve(&written.node);
            if self.values.are_used_up() {
                return Err(refusal("Query is too complex."));
            }

            let Some(value) = value else { continue };
            if let Some(expected) = expected.and_then(|expected| expected.get(name.node.as_str())) {
                check_ints(self.registry, &expected.ty, &value).map_err(|problem| {
                    let message = format!("Invalid value for argument \"{}\", {problem}", name.node);
                    ServerError::new(message, Some(written.pos))
                })?;
            }

            arguments.push((name.clone(), Positioned::new(value.into_value(), written.pos)));
        }

        Ok(arguments)
    }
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

pub(super) fn remove_stand_ins(data: &mut Value) {
    match data {
        Value::List(items) => items.iter_mut().for_each(remove_stand_ins),
        Value::Object(fields) => {
            fields.shift_remove(STAND_IN);
            fields.values_mut().for_each(remove_stand_ins);
        }
        _ => {}
    }
}
