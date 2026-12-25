//! The protocol: versions, headers and JSON-RPC messages.

use rmcp::model::{
    CallToolRequestMethod, ConstString, DiscoverResult, ErrorCode, ErrorData, Implementation, MetaObject,
    ProtocolVersion, ReadResourceRequestMethod, RequestId, RequestMetaObject, ServerCapabilities, ServerJsonRpcMessage,
    ServerResult,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as Json, json};
use tracing::Span;

use super::McpConfig;
use crate::http::{HttpRequest, HttpResponse};
use crate::telemetry;

/// Protocol versions without the `initialize` handshake.
const MODERN: &[ProtocolVersion] = &[ProtocolVersion::V_2026_07_28];

/// Versions with the handshake, newest first.
pub(super) const LEGACY: &[ProtocolVersion] =
    &[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2025_06_18, ProtocolVersion::V_2025_03_26];

/// A JSON-RPC error answer.
pub(super) struct Fail {
    pub(super) status: u16,
    pub(super) error: ErrorData,
}

impl Fail {
    pub(super) fn new(status: u16, code: ErrorCode, message: impl Into<String>) -> Self {
        Self { status, error: ErrorData::new(code, message.into(), None) }
    }
}

/// How a request speaks the protocol.
pub(super) struct Call<'a> {
    pub(super) method: &'a str,
    pub(super) params: Map<String, Json>,

    /// Protocol 2026-07-28 or later: every result names the server.
    pub(super) modern: bool,
}

impl Call<'_> {
    /// The parameters as the method's type.
    pub(super) fn params<T: DeserializeOwned>(&self) -> Result<T, Fail> {
        serde_json::from_value(Json::Object(self.params.clone()))
            .map_err(|e| Fail::new(200, ErrorCode::INVALID_PARAMS, format!("invalid params: {e}")))
    }
}

/// Reads the protocol version and checks the request headers against the body.
pub(super) fn check<'a>(request: &HttpRequest, method: &'a str, params: Map<String, Json>) -> Result<Call<'a>, Fail> {
    let meta = params.get("_meta").and_then(|m| <RequestMetaObject as Deserialize>::deserialize(m).ok());
    let Some(version) = meta.and_then(|m| m.protocol_version()) else {
        return Ok(Call { method, params, modern: false });
    };

    let mismatch = |what: &str| Fail::new(400, ErrorCode::HEADER_MISMATCH, format!("Header mismatch: {what}"));
    if request.header("mcp-protocol-version") != Some(version.as_str()) {
        return Err(mismatch("MCP-Protocol-Version does not match the request's protocol version"));
    }

    if !MODERN.contains(&version) {
        let mut fail = Fail::new(400, ErrorCode::UNSUPPORTED_PROTOCOL_VERSION, "Unsupported protocol version");
        fail.error.data = Some(json!({ "supported": supported_versions(), "requested": version }));
        return Err(fail);
    }

    if request.header("mcp-method") != Some(method) {
        return Err(mismatch("Mcp-Method does not match the method"));
    }

    let named = match method {
        CallToolRequestMethod::VALUE => params.get("name"),
        ReadResourceRequestMethod::VALUE => params.get("uri"),
        _ => None,
    };

    if let Some(name) = named.map(|n| n.as_str())
        && request.header("mcp-name").map(decode_header).as_deref() != name
    {
        return Err(mismatch("Mcp-Name does not match the request"));
    }

    Ok(Call { method, params, modern: true })
}

/// Decodes the `=?base64?...?=` form of MCP header values.
fn decode_header(value: &str) -> String {
    let Some(encoded) = value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) else {
        return value.to_owned();
    };

    base64_decode(encoded).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in input.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;

        buf = (buf << 6) | v;
        bits += 6;

        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }

    Some(out)
}

pub(super) fn supported_versions() -> Vec<ProtocolVersion> {
    MODERN.iter().chain(LEGACY).cloned().collect()
}

pub(super) fn implementation(config: &McpConfig) -> Implementation {
    Implementation::new(&config.name, &config.version)
}

/// Names the server in the result's `_meta`, as every 2026-07-28 result does.
pub(super) fn name_server(result: &mut ServerResult, config: &McpConfig) {
    let server = implementation(config);
    // the SDK writes the key only through its discovery result
    let meta = |server| DiscoverResult::new(Vec::new(), ServerCapabilities::default()).with_server_info(server).meta;
    let slot: &mut Option<MetaObject> = match result {
        ServerResult::DiscoverResult(r) => &mut r.meta,
        ServerResult::ListToolsResult(r) => &mut r.meta,
        ServerResult::CallToolResult(r) => &mut r.meta,
        ServerResult::ListResourcesResult(r) => &mut r.meta,
        ServerResult::ListResourceTemplatesResult(r) => &mut r.meta,
        ServerResult::ReadResourceResult(r) => &mut r.meta,
        _ => return,
    };

    *slot = meta(server);
}

/// Marks the request's span failed and answers the error.
pub(super) fn failed(span: &Span, id: RequestId, fail: Fail) -> HttpResponse {
    span.record("rpc.response.status_code", fail.error.code.0);
    telemetry::fail(span, &fail.error.message);
    rpc_error(Some(id), fail)
}

pub(super) fn rpc_error(id: Option<RequestId>, fail: Fail) -> HttpResponse {
    json_rpc(fail.status, &ServerJsonRpcMessage::error(fail.error, id))
}

pub(super) fn json_rpc(status: u16, message: &ServerJsonRpcMessage) -> HttpResponse {
    HttpResponse::new(status, "application/json", to_json(message))
}

pub(super) fn to_json(message: &ServerJsonRpcMessage) -> String {
    serde_json::to_string(message).expect("messages are plain JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails when a new `rmcp` knows a protocol version this endpoint does
    /// not: support it, then add it to `MODERN`.
    #[test]
    fn speaks_every_version_of_the_sdk() {
        let mut spoken = supported_versions();
        spoken.reverse();

        // 2024-11-05 has another transport (HTTP with SSE)
        let known: Vec<_> =
            ProtocolVersion::KNOWN_VERSIONS.iter().filter(|v| **v != ProtocolVersion::V_2024_11_05).cloned().collect();

        assert_eq!(spoken, known);
        assert_eq!(MODERN[0], ProtocolVersion::LATEST);
        assert_eq!(LEGACY[0], ProtocolVersion::LATEST_WITH_INITIALIZE);
    }
}
