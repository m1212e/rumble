//! The one pass over a client's document before a request runs: it bounds the
//! work the document can cause, and turns the operation into one without
//! fragments, directives and variables, where each response key occurs once
//! per level. async-graphql and the planner (see `plan`) only see that one.
//!
//! async-graphql 7 runs a field once per selection, reads a relation selected
//! twice by one of its selections only, and doesn't know variables without a
//! value. It still checks the document the client wrote (see [`original`]).

mod limits;
mod order;
mod original;
mod rewrite;
mod rows;
mod values;

use async_graphql::dynamic::Schema;
use async_graphql::parser::types::{ExecutableDocument, OperationDefinition, OperationType, Selection};
use async_graphql::{Name, Positioned, Request, Response, ServerError, Variables};

pub(crate) use limits::check_size;
pub(crate) use original::Phases;
pub(crate) use rows::RowBound;

use crate::engine::Limits;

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

    /// Sorts the fields of a response, and takes out what stood in for
    /// selections without fields.
    pub fn clean(&self, response: &mut Response) {
        if let Some((_, operation)) = selected(&self.document, self.operation_name.as_deref()) {
            order::sort(&mut response.data, &operation.node.selection_set.node);
        }

        if self.has_stand_ins {
            rewrite::remove_stand_ins(&mut response.data);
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

    limits::check_nesting(&request.query)?;

    request.parsed_query()
}

/// Checks the `document` that [`read`] got from `request`, and rewrites its
/// operation. async-graphql checks the document as the client wrote it first
/// when the operation is another one afterwards. `rows` bounds what a
/// client's document can return.
pub(crate) async fn prepare(
    schema: &Schema,
    request: &Request,
    document: Result<ExecutableDocument>,
    limits: Option<&Limits>,
    rows: Option<&RowBound>,
) -> Result<Prepared, Vec<ServerError>> {
    let refused = |e: ServerError| vec![e];
    let document = document.map_err(refused)?;
    check_size(&document, limits).map_err(refused)?;
    original::check_variable_types(&document, schema.registry()).map_err(refused)?;

    let rewritten = rewrite::rewrite(request, &document, schema.registry());
    let unchanged = matches!(&rewritten, Some(Ok(rewritten)) if rewritten.unchanged);
    if !unchanged {
        original::check(schema, request, document).await?;
    }

    let Some(rewritten) = rewritten else { return Err(refused(refusal("the document has no operation to run"))) };
    let prepared = rewritten.map_err(refused)?.prepared;
    if let Some(rows) = rows {
        rows::check(&prepared, schema.registry(), rows).map_err(refused)?;
    }

    Ok(prepared)
}

/// Why `limits` would refuse a document that ran without them.
pub(crate) fn refused_by(
    schema: &Schema,
    prepared: &Prepared,
    limits: &Limits,
    rows: Option<&RowBound>,
) -> Option<ServerError> {
    let size = check_size(&prepared.document, Some(limits));
    size.and_then(|()| rows.map_or(Ok(()), |rows| rows::check(prepared, schema.registry(), rows))).err()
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

fn refusal(message: impl Into<String>) -> ServerError {
    ServerError::new(message, None)
}
