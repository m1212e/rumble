//! The app's own fields, `{ type, nullable, args, description, resolve }`:
//! what they look like in GraphQL and how their resolver is called.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function};
use rumble_core::types::TypedName;
use rumble_core::{Builder, CustomField, Output, ResolveParams, Resolver};
use send_wrapper::SendWrapper;
use serde_json::Value;
use toasty_core::schema::app::ModelId;
use wasm_bindgen::prelude::*;

use super::Shared;
use crate::call::{boxed, call_js, ctx_js};
use crate::columns::Columns;
use crate::convert::{js_to_json, to_js};
use crate::errors::{err, js_error, setup_error};
use crate::tools::Session;
use crate::{config, js};

/// A field with the resolver `resolve(parent, args, ctx, session)`.
pub(super) fn custom_field(
    b: &Builder,
    shared: &Rc<Shared>,
    name: String,
    config: &JsValue,
) -> Result<CustomField, JsValue> {
    let resolve = config::function(config, "resolve", &format!("field \"{name}\""))?;
    let Signature { output, args, description } = signature(b, shared, &name, config)?;

    Ok(CustomField {
        resolve: resolver(resolve, shared.clone(), returned_rows(&output)),
        mcp: mcp_tool(&name, &js::get(config, "mcp")?)?,
        name,
        output,
        args,
        description,
    })
}

/// What GraphQL shows of a field.
pub(super) struct Signature {
    pub(super) output: Output,
    pub(super) args: Vec<TypedName>,
    pub(super) description: Option<String>,
}

/// `type` is a GraphQL type or what `implementObject` returned.
pub(super) fn signature(b: &Builder, shared: &Shared, name: &str, config: &JsValue) -> Result<Signature, JsValue> {
    let ty = js::get(config, "type")?;
    let item = config::list_item(&ty);
    let table = js::text(item.as_ref().unwrap_or(&ty), "table")?;

    let output = match table {
        Some(table) => Output::Model {
            model: b.model(&table).map_err(err)?,
            list: item.is_some(),
            nullable: js::get(config, "nullable")?.is_truthy(),
        },
        None => Output::Type(config::graphql_type(config, &format!("field \"{name}\""), &shared.scalars)?),
    };

    Ok(Signature {
        output,
        args: config::typed_names(
            &js::get(config, "args")?,
            &format!("argument of field \"{name}\":"),
            &shared.scalars,
        )?,
        description: js::text(config, "description")?,
    })
}

fn resolver(resolve: Function, shared: Rc<Shared>, rows: Option<Rows>) -> Resolver {
    let host = SendWrapper::new((resolve, shared));

    Arc::new(move |params: ResolveParams| {
        let host = host.clone();

        boxed(async move {
            let (resolve, shared) = &*host;
            let answer = resolved(resolve, shared, params).await;
            answer.and_then(|answer| read_result(&shared.tables.columns, rows, &answer)).map_err(js_error)
        })
    })
}

async fn resolved(resolve: &Function, shared: &Rc<Shared>, params: ResolveParams) -> Result<JsValue, JsValue> {
    let parent = match &params.row {
        Some(row) => shared.tables.columns.rows(row.model, [&**row])?.get(0),
        None => JsValue::NULL,
    };

    let args = to_js(&params.args)?;
    let session = Session { inner: params.session.clone(), shared: shared.clone() };
    let args = Array::of4(&parent, &args, &ctx_js(&params.session.ctx()), &session.into());
    call_js(resolve, &args).await
}

/// The table whose rows a field returns.
#[derive(Clone, Copy)]
pub(super) struct Rows {
    model: ModelId,
    list: bool,
}

pub(super) fn returned_rows(output: &Output) -> Option<Rows> {
    match output {
        Output::Model { model, list, .. } => Some(Rows { model: *model, list: *list }),
        Output::Type(_) => None,
    }
}

/// What a resolver returned: of rows, only their keys.
pub(super) fn read_result(columns: &Columns, rows: Option<Rows>, result: &JsValue) -> Result<Value, JsValue> {
    match rows {
        Some(Rows { model, list }) => columns.keys(model, list, result),
        None => js_to_json(result),
    }
}

/// `mcp` of a mutation field: whether it is an MCP tool.
fn mcp_tool(field: &str, value: &JsValue) -> Result<bool, JsValue> {
    if value.is_undefined() || value.is_null() {
        return Ok(false);
    }

    value.as_bool().ok_or_else(|| {
        setup_error(format!("`mcp` of field \"{field}\" is true or false, got {}", js::json_text(value)))
    })
}
