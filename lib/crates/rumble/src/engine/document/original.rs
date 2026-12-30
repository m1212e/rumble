//! async-graphql's checks of a document as the client wrote it.

use async_graphql::dynamic::Schema;
use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextExecute};
use async_graphql::parser::types::{ExecutableDocument, Selection, SelectionSet};
use async_graphql::registry::{MetaTypeName, Registry};
use async_graphql::{Request, Response, ServerError};
use async_graphql_value::Value as Written;

use super::Result;

/// Refuses variables of types the schema does not have: async-graphql panics
/// on lists of them.
pub(super) fn check_variable_types(document: &ExecutableDocument, registry: &Registry) -> Result<()> {
    let variables = document.operations.iter().flat_map(|(_, operation)| &operation.node.variable_definitions);
    for variable in variables {
        let ty = variable.node.var_type.node.to_string();
        let name = MetaTypeName::concrete_typename(&ty);
        if !registry.types.contains_key(name) {
            return Err(ServerError::new(format!("Unknown type \"{name}\""), Some(variable.pos)));
        }
    }

    Ok(())
}

/// Lets async-graphql check the document as the client wrote it.
pub(super) async fn check(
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
