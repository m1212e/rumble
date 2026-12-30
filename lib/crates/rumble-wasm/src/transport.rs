//! How requests reach the engine: in process, over HTTP (GraphQL, REST, MCP and
//! server-sent events) and over WebSockets.

mod ahead;
mod http;
mod subscription;
mod websocket;

use std::sync::Arc;

use async_graphql::{Request, Variables};
use futures_util::StreamExt;
use js_sys::Promise;
use rumble::engine::{Ctx, Error};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;

use crate::call::settled;
use crate::convert::{js_to_json, to_js};
use crate::engine::Engine;
use crate::errors::{err, js_error};
use crate::runtime;

pub use subscription::Subscription;
pub use websocket::{WebSocketPeer, WsConnection};

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/**
 * A GraphQL operation to run, as sent over HTTP.
 */
export type GraphQLRequest = {
    query: string;
    variables?: Record<string, unknown> | null;
    operationName?: string | null;
};

/**
 * The result of a GraphQL operation.
 */
export type GraphQLResponse = {
    data?: any;
    errors?: {
        message: string;
        path?: (string | number)[];
        locations?: unknown;

        /**
         * Holds the error `code`; check it to tell kinds of errors apart.
         */
        extensions?: Record<string, unknown>;
    }[];
};
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "GraphQLRequest")]
    pub type GraphQLRequest;

    #[wasm_bindgen(method, getter)]
    fn query(this: &GraphQLRequest) -> JsValue;

    #[wasm_bindgen(method, getter)]
    fn variables(this: &GraphQLRequest) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = operationName)]
    fn operation_name(this: &GraphQLRequest) -> Option<String>;
}

impl GraphQLRequest {
    fn read(&self) -> Result<Request, JsValue> {
        let query = self.query().as_string().ok_or_else(|| err("`query` must be a string"))?;
        let mut request = Request::new(query);

        let variables = self.variables();
        if variables.is_truthy() {
            request = request.variables(Variables::from_json(js_to_json(&variables)?));
        }

        if let Some(name) = self.operation_name() {
            request = request.operation_name(name);
        }

        Ok(request)
    }
}

/// The request context the `context` option built, which may be a promise.
async fn context_from(built: Result<JsValue, JsValue>) -> Result<Ctx, Error> {
    let context = settled(built.map_err(js_error)?).await.map_err(js_error)?;
    Ok(Arc::new(SendWrapper::new(context)))
}

#[wasm_bindgen]
impl Engine {
    /// Executes a GraphQL request for the caller `context` describes.
    #[wasm_bindgen(unchecked_return_type = "Promise<GraphQLResponse>")]
    pub fn execute(&self, request: &GraphQLRequest, context: JsValue) -> Result<Promise, JsValue> {
        let request = request.read()?;
        let engine = self.engine.clone();
        let session = engine.session(Arc::new(SendWrapper::new(context)));

        Ok(runtime::spawn(async move { to_js(&engine.execute(session, request).await) }))
    }

    /// Executes a request that may be a subscription.
    pub fn subscribe(&self, request: &GraphQLRequest, context: JsValue) -> Result<Subscription, JsValue> {
        let session = self.engine.session(Arc::new(SendWrapper::new(context)));
        Ok(Subscription::new(self.engine.execute_stream(session, request.read()?).boxed()))
    }
}
