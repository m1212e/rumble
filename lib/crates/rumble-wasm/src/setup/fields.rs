//! The app's own fields, `{ type, nullable, args, description, resolve }`:
//! what they look like in GraphQL and how their resolver is called.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function};
use rumble::engine::types::TypedName;
use rumble::engine::{Builder, CustomField, Output, ResolveParams, Resolved, Resolver};
use send_wrapper::SendWrapper;
use toasty_core::schema::app::ModelId;
use wasm_bindgen::prelude::*;

use super::{Shared, held};
use crate::call::{boxed, call_js, ctx_js};
use crate::errors::{err, js_error, setup_error};
use crate::options::known::check_names;
use crate::tools::Session;
use crate::{config, js};

/// A field with the resolver `resolve(parent, args, ctx, session)`.
pub(super) fn custom_field(
    b: &Builder,
    shared: &Rc<Shared>,
    name: String,
    config: &JsValue,
    mutation: bool,
) -> Result<CustomField, JsValue> {
    let known = ["type", "nullable", "args", "description", "resolve", "mcp"];
    let known = if mutation { &known[..] } else { &known[..5] };
    check_names(config, &format!("field \"{name}\""), known)?;

    let resolve = config::function(config, "resolve", &format!("field \"{name}\""))?;
    let Signature { output, args, description } = signature(b, shared, &name, config)?;

    Ok(CustomField {
        resolve: resolver(resolve, shared.clone(), Returned::of(&output)),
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

fn resolver(resolve: Function, shared: Rc<Shared>, returned: Returned) -> Resolver {
    let host = SendWrapper::new((resolve, shared, returned));

    Arc::new(move |params: ResolveParams| {
        let host = host.clone();

        boxed(async move {
            let (resolve, shared, returned) = &*host;
            let answer = resolved(resolve, shared, params).await;
            answer.and_then(|answer| returned.read(shared, &answer)).map_err(js_error)
        })
    })
}

async fn resolved(resolve: &Function, shared: &Rc<Shared>, params: ResolveParams) -> Result<JsValue, JsValue> {
    let parent = match &params.row {
        Some(row) => shared.tables.columns.rows(row.model, [&**row])?.get(0),
        None => JsValue::NULL,
    };

    let args = held::arguments(&params.args)?;
    let session = Session { session: params.session.clone(), shared: shared.clone() };
    let args = Array::of4(&parent, &args, &ctx_js(&params.session.ctx()), &session.into());
    call_js(resolve, &args).await
}

/// What a field returns.
#[derive(Clone)]
pub(super) enum Returned {
    /// Rows of a table.
    Rows { model: ModelId, list: bool },

    /// A value of this GraphQL type.
    Type(String),
}

impl Returned {
    pub(super) fn of(output: &Output) -> Self {
        match output {
            Output::Model { model, list, .. } => Self::Rows { model: *model, list: *list },
            Output::Type(ty) => Self::Type(ty.clone()),
        }
    }

    /// What a resolver returned: of rows, only their keys.
    pub(super) fn read(&self, shared: &Shared, result: &JsValue) -> Result<Resolved, JsValue> {
        match self {
            Self::Rows { model, list } => shared.tables.columns.keys(*model, *list, result).map(Into::into),
            Self::Type(ty) => {
                let results = shared.results.get().ok_or_else(|| err("the engine is not built yet"))?;
                results.read(ty, result)
            }
        }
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
