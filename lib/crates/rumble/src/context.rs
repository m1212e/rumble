//! The request context: built from the request by the `context` option, then
//! handed to rules and resolvers as the host's own type.

use std::sync::Arc;

use http::{Extensions, HeaderMap, Method, Uri};

use crate::{BoxFuture, Ctx, Error, Json};

/// What the `context` option sees of a request. For a WebSocket it is the
/// upgrade request, with what the client sent on connecting.
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,

    /// What middleware put on the request (e.g. the signed-in user).
    pub extensions: Extensions,

    /// The payload of the WebSocket `connection_init` message.
    pub connection_params: Option<Json>,

    /// The request came over MCP: an AI agent calls. Put it into your
    /// context if your rules should treat agents differently.
    pub mcp: bool,
}

/// Builds the request context from a request.
pub(crate) type ContextFn = Arc<dyn Fn(RequestHead) -> BoxFuture<Result<Ctx, Error>> + Send + Sync>;

/// A typed context function, type-erased.
pub(crate) fn context_fn<C, F, Fut>(context: F) -> ContextFn
where
    C: Send + Sync + 'static,
    F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C, Error>> + Send + 'static,
{
    Arc::new(move |head| {
        let fut = context(head);
        Box::pin(async move { fut.await.map(|c| Arc::new(c) as Ctx) })
    })
}

/// The context of instances without the `context` option.
pub(crate) fn unit_context() -> ContextFn {
    context_fn(|_| async { Ok(()) })
}

/// The request context as the host's type `C`.
pub(crate) fn borrow<C: Send + Sync + 'static>(ctx: &Ctx) -> Result<&C, Error> {
    ctx.downcast_ref::<C>().ok_or_else(wrong_type::<C>)
}

pub(crate) fn downcast<C: Send + Sync + 'static>(ctx: Ctx) -> Result<Arc<C>, Error> {
    ctx.downcast::<C>().map_err(|_| wrong_type::<C>())
}

fn wrong_type<C>() -> Error {
    Error::internal(format!("the request context is not a `{}`", std::any::type_name::<C>()))
}
