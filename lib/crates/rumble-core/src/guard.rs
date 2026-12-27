//! Document limits async-graphql lacks: the length, checked before parsing,
//! and aliases.

use std::sync::Arc;

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextParseQuery};
use async_graphql::parser::types::{ExecutableDocument, Selection, SelectionSet};
use async_graphql::{ServerError, ServerResult, Variables};

#[derive(Clone)]
pub(crate) struct Guard {
    pub max_document_bytes: Option<usize>,
    pub max_aliases: Option<usize>,
}

impl ExtensionFactory for Guard {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(self.clone())
    }
}

#[async_trait::async_trait]
impl Extension for Guard {
    async fn parse_query(
        &self,
        ctx: &ExtensionContext<'_>,
        query: &str,
        variables: &Variables,
        next: NextParseQuery<'_>,
    ) -> ServerResult<ExecutableDocument> {
        if let Some(max) = self.max_document_bytes
            && query.len() > max
        {
            return Err(ServerError::new(format!("the document is longer than {max} bytes"), None));
        }

        let doc = next.run(ctx, query, variables).await?;
        if let Some(max) = self.max_aliases {
            let n = doc.operations.iter().map(|(_, op)| aliases(&op.node.selection_set.node)).sum::<usize>()
                + doc.fragments.values().map(|f| aliases(&f.node.selection_set.node)).sum::<usize>();

            if n > max {
                return Err(ServerError::new(format!("the document has more than {max} aliases"), None));
            }
        }

        Ok(doc)
    }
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
