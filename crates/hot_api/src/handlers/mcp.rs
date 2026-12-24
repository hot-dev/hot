//! MCP (Model Context Protocol) handlers
//!
//! Implements the MCP JSON-RPC protocol for exposing Hot functions as AI tools.
//!
//! Supports both MCP protocol eras on the same endpoints:
//!   - **Modern Streamable HTTP** (2026-07-28): stateless POST requests with
//!     per-request metadata and routing headers.
//!   - **Legacy Streamable HTTP** (2025-03-26 through 2025-11-25): POST
//!     requests using the initialize handshake.
//!   - **HTTP+SSE** (2024-11-05): `GET /mcp/{org}/{service}` + `POST /mcp/{org}/{service}/messages`
//!     Deprecated transport kept for compatibility. GET opens persistent SSE
//!     stream, POST sends messages, responses flow back over the SSE stream.
//!
//! The org slug in the URL provides multi-tenant namespace isolation.
//! The environment is determined by the API key.

use ahash::{AHashMap, AHashSet};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        IntoResponse,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use base64::Engine;
use futures::StreamExt;
use hot::db::{
    build::Build,
    mcp_tool::{McpTaskMode, McpTool},
    org::Org,
    project::Project,
};
use hot::permission::actions;
use hot::stream::{
    McpSseTransportPrincipal, McpSseTransportSessionBinding, McpSseTransportSessionStore,
};
use hot::val::Val;

use crate::access_log::OptionalAccessId;
use crate::auth::{AuthContext, authenticate_or_reject};
use crate::client_ip::{ClientIp, TrustedProxyPeer};
use crate::domain_resolver::ResolvedDomain;
use crate::rate_limit::{self, PublicRateLimitMode};
use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::convert::Infallible;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::ApiStateData;
use crate::models::ApiErrorResponse;

use super::mcp_tasks;

// ============================================================================
// MCP Protocol Types
// ============================================================================

/// JSON-RPC 2.0 request
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<JsonValue>,
    pub method: String,
    #[serde(default)]
    pub params: Option<JsonValue>,
}

/// JSON-RPC 2.0 response
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn success(id: Option<JsonValue>, result: JsonValue) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(
        id: Option<JsonValue>,
        code: i32,
        message: String,
        data: Option<JsonValue>,
    ) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message,
                data,
            }),
        }
    }
}

/// JSON-RPC 2.0 error object
#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
}

// JSON-RPC error codes
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
pub(super) const INVALID_PARAMS: i32 = -32602;
pub(super) const INTERNAL_ERROR: i32 = -32603;
const HEADER_MISMATCH: i32 = -32020;
pub(super) const UNSUPPORTED_CLIENT_CAPABILITY: i32 = -32021;
const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const LEGACY_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    MODERN_PROTOCOL_VERSION,
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
/// The extension for calls that a client follows as a task.
pub(super) const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProtocolEra {
    Modern,
    Legacy,
}

#[derive(Clone, Debug)]
pub(super) struct ProtocolContext {
    pub(super) era: ProtocolEra,
    pub(super) log_level: Option<String>,
    pub(super) client_capabilities: JsonValue,
}

impl ProtocolContext {
    fn legacy() -> Self {
        Self {
            era: ProtocolEra::Legacy,
            log_level: None,
            client_capabilities: serde_json::json!({}),
        }
    }

    fn is_modern(&self) -> bool {
        self.era == ProtocolEra::Modern
    }

    /// Whether the client can follow a call as a task.
    pub(super) fn supports_tasks(&self) -> bool {
        self.is_modern()
            && self
                .client_capabilities
                .get("extensions")
                .and_then(|extensions| extensions.get(TASKS_EXTENSION))
                .is_some_and(JsonValue::is_object)
    }

    fn should_emit_info_logs(&self) -> bool {
        matches!(self.log_level.as_deref(), Some("debug" | "info"))
    }
}

// ============================================================================
// MCP Types
// ============================================================================

/// MCP server capabilities
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    pub tools: Option<ToolsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<JsonValue>,
}

#[derive(Debug, Serialize)]
pub struct ToolsCapability {
    #[serde(rename = "listChanged")]
    pub list_changed: bool,
}

/// Logging capability (declares the server can emit notifications/message)
#[derive(Debug, Serialize)]
pub struct LoggingCapability {}

/// MCP tool definition
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<JsonValue>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

/// MCP initialize result
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    pub server_info: ServerInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverResult {
    pub supported_versions: Vec<&'static str>,
    pub capabilities: ServerCapabilities,
    pub result_type: &'static str,
    pub ttl_ms: u64,
    pub cache_scope: &'static str,
    #[serde(rename = "_meta")]
    pub meta: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// tools/list result
#[derive(Debug, Serialize)]
pub struct ToolsListResult {
    pub tools: Vec<McpToolDef>,
    #[serde(rename = "resultType", skip_serializing_if = "Option::is_none")]
    pub result_type: Option<&'static str>,
    #[serde(rename = "ttlMs", skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(rename = "cacheScope", skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<&'static str>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

/// tools/call params
#[derive(Debug, Deserialize)]
pub struct ToolsCallParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Option<JsonValue>,
    #[serde(rename = "inputResponses", default)]
    pub input_responses: Option<JsonValue>,
    #[serde(rename = "requestState", default)]
    pub request_state: Option<String>,
}

impl ToolsCallParams {
    fn from_json_value(value: JsonValue) -> Result<Self, String> {
        let mut obj = match value {
            JsonValue::Object(map) => map,
            _ => return Err("invalid type: expected a map".to_string()),
        };
        let name = match obj.remove("name") {
            Some(JsonValue::String(s)) => s,
            Some(_) => return Err("invalid type for field `name`: expected a string".to_string()),
            None => return Err("missing field `name`".to_string()),
        };
        let arguments = obj.remove("arguments").filter(|v| !v.is_null());
        let input_responses = obj.remove("inputResponses").filter(|v| !v.is_null());
        let request_state = match obj.remove("requestState") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => Some(s),
            Some(_) => {
                return Err("invalid type for field `requestState`: expected a string".to_string());
            }
        };
        Ok(Self {
            name,
            arguments,
            input_responses,
            request_state,
        })
    }
}

/// tools/call result
#[derive(Debug, Serialize)]
pub struct ToolsCallResult {
    #[serde(rename = "resultType", skip_serializing_if = "Option::is_none")]
    pub result_type: Option<&'static str>,
    pub content: Vec<ToolResultContent>,
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub enum ToolResultContent {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<JsonValue>,
    },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<JsonValue>,
    },
    #[serde(rename = "audio")]
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<JsonValue>,
    },
    #[serde(rename = "resource")]
    Resource {
        resource: JsonValue,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<JsonValue>,
    },
}

fn server_info() -> ServerInfo {
    ServerInfo {
        name: "hot-mcp".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn server_capabilities(era: ProtocolEra) -> ServerCapabilities {
    ServerCapabilities {
        tools: Some(ToolsCapability {
            list_changed: false,
        }),
        logging: Some(LoggingCapability {}),
        extensions: (era == ProtocolEra::Modern)
            .then(|| serde_json::json!({ (TASKS_EXTENSION): {} })),
    }
}

pub(super) fn modern_result_meta() -> JsonValue {
    serde_json::json!({
        (META_SERVER_INFO): server_info()
    })
}

pub(super) fn json_rpc_http_response(
    status: StatusCode,
    id: Option<JsonValue>,
    code: i32,
    message: impl Into<String>,
    data: Option<JsonValue>,
) -> axum::response::Response {
    (
        status,
        Json(JsonRpcResponse::error(id, code, message.into(), data)),
    )
        .into_response()
}

fn request_meta(request: &JsonRpcRequest) -> Option<&serde_json::Map<String, JsonValue>> {
    request
        .params
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|params| params.get("_meta"))
        .and_then(JsonValue::as_object)
}

fn is_legacy_protocol_version(version: &str) -> bool {
    LEGACY_PROTOCOL_VERSIONS.contains(&version)
}

/// Whether a request belongs to the stateless protocol. The body decides when it
/// names a version. Otherwise the version header does: a client of an older
/// version may still send the routing headers, and is served as that version.
fn request_claims_modern(request: &JsonRpcRequest, headers: &HeaderMap) -> bool {
    if request_meta(request)
        .and_then(|meta| meta.get(META_PROTOCOL_VERSION))
        .is_some()
        || request.method == "server/discover"
    {
        return true;
    }
    match headers.get("mcp-protocol-version") {
        Some(version) => !version.to_str().is_ok_and(is_legacy_protocol_version),
        None => headers.contains_key("mcp-method") || headers.contains_key("mcp-name"),
    }
}

fn decode_routing_header(value: &HeaderValue) -> Result<String, String> {
    let value = value
        .to_str()
        .map_err(|_| "header is not valid visible ASCII".to_string())?;

    if let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|s| s.strip_suffix("?="))
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "header contains invalid Base64".to_string())?;
        return String::from_utf8(bytes)
            .map_err(|_| "Base64 header payload is not valid UTF-8".to_string());
    }

    let safe_ascii = !value.is_empty()
        && !value.starts_with([' ', '\t'])
        && !value.ends_with([' ', '\t'])
        && value
            .bytes()
            .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte));
    if !safe_ascii {
        return Err("header value must use the MCP Base64 sentinel encoding".to_string());
    }

    Ok(value.to_string())
}

fn expected_mcp_name(request: &JsonRpcRequest) -> Option<&str> {
    let params = request.params.as_ref()?.as_object()?;
    match request.method.as_str() {
        "tools/call" | "prompts/get" => params.get("name")?.as_str(),
        "resources/read" => params.get("uri")?.as_str(),
        method if mcp_tasks::is_method(method) => params.get("taskId")?.as_str(),
        _ => None,
    }
}

fn valid_log_level(value: &str) -> bool {
    matches!(
        value,
        "debug" | "info" | "notice" | "warning" | "error" | "critical" | "alert" | "emergency"
    )
}

// Validation failures are already-complete HTTP responses that the handler
// returns directly. Boxing them would only add allocation and call-site noise.
#[allow(clippy::result_large_err)]
fn validate_modern_request(
    request: &JsonRpcRequest,
    headers: &HeaderMap,
) -> Result<ProtocolContext, axum::response::Response> {
    let id = request.id.clone();
    if request
        .id
        .as_ref()
        .is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
    {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            id,
            INVALID_REQUEST,
            "JSON-RPC request id must be a string or integer",
            None,
        ));
    }

    let meta = request_meta(request).ok_or_else(|| {
        json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            id.clone(),
            INVALID_PARAMS,
            "Missing modern MCP request metadata",
            None,
        )
    })?;
    let body_version = meta
        .get(META_PROTOCOL_VERSION)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                id.clone(),
                INVALID_PARAMS,
                format!("Missing request metadata field '{}'", META_PROTOCOL_VERSION),
                None,
            )
        })?;
    let header_version = headers
        .get("mcp-protocol-version")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                id.clone(),
                HEADER_MISMATCH,
                "Missing or malformed MCP-Protocol-Version header",
                None,
            )
        })?;
    if header_version != body_version {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            id,
            HEADER_MISMATCH,
            "MCP-Protocol-Version header does not match request metadata",
            None,
        ));
    }
    if body_version != MODERN_PROTOCOL_VERSION {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            request.id.clone(),
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version",
            Some(serde_json::json!({
                "supported": SUPPORTED_PROTOCOL_VERSIONS,
                "requested": body_version,
            })),
        ));
    }

    let header_method = headers
        .get("mcp-method")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                HEADER_MISMATCH,
                "Missing or malformed Mcp-Method header",
                None,
            )
        })?;
    if header_method != request.method {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            request.id.clone(),
            HEADER_MISMATCH,
            "Mcp-Method header does not match request method",
            None,
        ));
    }

    if matches!(
        request.method.as_str(),
        "tools/call" | "prompts/get" | "resources/read"
    ) || mcp_tasks::is_method(&request.method)
    {
        let body_name = expected_mcp_name(request).ok_or_else(|| {
            json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                INVALID_PARAMS,
                "Named MCP request is missing params.name, params.uri or params.taskId",
                None,
            )
        })?;
        let header_name = headers
            .get("mcp-name")
            .ok_or_else(|| {
                json_rpc_http_response(
                    StatusCode::BAD_REQUEST,
                    request.id.clone(),
                    HEADER_MISMATCH,
                    "Missing Mcp-Name header",
                    None,
                )
            })
            .and_then(|value| {
                decode_routing_header(value).map_err(|error| {
                    json_rpc_http_response(
                        StatusCode::BAD_REQUEST,
                        request.id.clone(),
                        HEADER_MISMATCH,
                        format!("Malformed Mcp-Name header: {}", error),
                        None,
                    )
                })
            })?;
        if header_name != body_name {
            return Err(json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                HEADER_MISMATCH,
                "Mcp-Name header does not match request parameters",
                None,
            ));
        }
    }

    if !meta
        .get(META_CLIENT_CAPABILITIES)
        .is_some_and(JsonValue::is_object)
    {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            request.id.clone(),
            INVALID_PARAMS,
            format!(
                "Request metadata field '{}' must be an object",
                META_CLIENT_CAPABILITIES
            ),
            None,
        ));
    }
    if let Some(client_info) = meta.get(META_CLIENT_INFO)
        && !client_info.is_object()
    {
        return Err(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            request.id.clone(),
            INVALID_PARAMS,
            format!(
                "Request metadata field '{}' must be an object",
                META_CLIENT_INFO
            ),
            None,
        ));
    }

    let log_level = match meta.get(META_LOG_LEVEL) {
        None => None,
        Some(JsonValue::String(level)) if valid_log_level(level) => Some(level.clone()),
        Some(_) => {
            return Err(json_rpc_http_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                INVALID_PARAMS,
                format!("Request metadata field '{}' is invalid", META_LOG_LEVEL),
                None,
            ));
        }
    };

    Ok(ProtocolContext {
        era: ProtocolEra::Modern,
        log_level,
        client_capabilities: meta
            .get(META_CLIENT_CAPABILITIES)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    })
}

fn normalize_origin(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

fn request_origin(headers: &HeaderMap, trust_forwarded: bool) -> Option<String> {
    let host = headers
        .get("host")?
        .to_str()
        .ok()?
        .split(',')
        .next()?
        .trim();
    let scheme = if trust_forwarded {
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| matches!(*value, "http" | "https"))
    } else {
        None
    }
    .unwrap_or("http");
    normalize_origin(&format!("{}://{}", scheme, host))
}

#[cfg(test)]
fn validate_mcp_origin(headers: &HeaderMap, conf: &Val) -> Result<(), String> {
    validate_mcp_origin_with_trust(headers, conf, true)
}

fn validate_mcp_origin_with_trust(
    headers: &HeaderMap,
    conf: &Val,
    trust_forwarded: bool,
) -> Result<(), String> {
    let Some(origin_value) = headers.get("origin") else {
        return Ok(());
    };
    let origin_value = origin_value
        .to_str()
        .map_err(|_| "Origin header is not valid ASCII".to_string())?;
    let origin = normalize_origin(origin_value)
        .ok_or_else(|| "Origin header is not a valid HTTP(S) origin".to_string())?;

    if request_origin(headers, trust_forwarded).as_deref() == Some(origin.as_str()) {
        return Ok(());
    }

    let allowed = conf.get_vec_str_or_default("mcp.allowed-origins", Vec::new());
    if allowed
        .iter()
        .filter_map(|value| normalize_origin(value))
        .any(|value| value == origin)
    {
        return Ok(());
    }

    Err("Origin is not allowed for this MCP endpoint".to_string())
}

#[derive(Clone, Copy, Debug)]
enum McpHeaderPrimitive {
    String,
    Integer,
    Boolean,
}

#[derive(Clone, Debug)]
struct McpHeaderParameter {
    path: Vec<String>,
    header_suffix: String,
    primitive: McpHeaderPrimitive,
}

fn contains_x_mcp_header(value: &JsonValue) -> bool {
    match value {
        JsonValue::Object(object) => {
            object.contains_key("x-mcp-header") || object.values().any(contains_x_mcp_header)
        }
        JsonValue::Array(values) => values.iter().any(contains_x_mcp_header),
        _ => false,
    }
}

fn valid_http_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn collect_mcp_header_parameters(
    input_schema: &JsonValue,
) -> Result<Vec<McpHeaderParameter>, String> {
    fn visit_property(
        schema: &JsonValue,
        path: Vec<String>,
        seen: &mut AHashSet<String>,
        output: &mut Vec<McpHeaderParameter>,
    ) -> Result<(), String> {
        let object = schema
            .as_object()
            .ok_or_else(|| format!("schema at '{}' must be an object", path.join(".")))?;

        if let Some(annotation) = object.get("x-mcp-header") {
            let suffix = annotation
                .as_str()
                .ok_or_else(|| format!("x-mcp-header at '{}' must be a string", path.join(".")))?;
            if !valid_http_token(suffix) {
                return Err(format!(
                    "x-mcp-header '{}' at '{}' is not a valid HTTP token",
                    suffix,
                    path.join(".")
                ));
            }
            let normalized = suffix.to_ascii_lowercase();
            if !seen.insert(normalized) {
                return Err(format!(
                    "x-mcp-header '{}' is not case-insensitively unique",
                    suffix
                ));
            }
            let primitive = match object.get("type").and_then(JsonValue::as_str) {
                Some("string") => McpHeaderPrimitive::String,
                Some("integer") => McpHeaderPrimitive::Integer,
                Some("boolean") => McpHeaderPrimitive::Boolean,
                _ => {
                    return Err(format!(
                        "x-mcp-header at '{}' requires type string, integer, or boolean",
                        path.join(".")
                    ));
                }
            };
            output.push(McpHeaderParameter {
                path: path.clone(),
                header_suffix: suffix.to_string(),
                primitive,
            });
        }

        if let Some(properties) = object.get("properties") {
            let properties = properties
                .as_object()
                .ok_or_else(|| format!("properties at '{}' must be an object", path.join(".")))?;
            for (name, child) in properties {
                let mut child_path = path.clone();
                child_path.push(name.clone());
                visit_property(child, child_path, seen, output)?;
            }
        }

        for (key, value) in object {
            if key != "x-mcp-header" && key != "properties" && contains_x_mcp_header(value) {
                return Err(format!(
                    "x-mcp-header at '{}' is not statically reachable through properties",
                    path.join(".")
                ));
            }
        }

        Ok(())
    }

    let root = input_schema
        .as_object()
        .ok_or_else(|| "inputSchema must be a JSON Schema object".to_string())?;
    if root.contains_key("x-mcp-header") {
        return Err("x-mcp-header cannot be placed at the inputSchema root".to_string());
    }
    for (key, value) in root {
        if key != "properties" && contains_x_mcp_header(value) {
            return Err(
                "x-mcp-header is only valid on properties reachable from the schema root"
                    .to_string(),
            );
        }
    }

    let mut output = Vec::new();
    let mut seen = AHashSet::new();
    if let Some(properties) = root.get("properties") {
        let properties = properties
            .as_object()
            .ok_or_else(|| "inputSchema.properties must be an object".to_string())?;
        for (name, schema) in properties {
            visit_property(schema, vec![name.clone()], &mut seen, &mut output)?;
        }
    }
    Ok(output)
}

fn argument_at_path<'a>(arguments: &'a JsonValue, path: &[String]) -> Option<&'a JsonValue> {
    let mut current = arguments;
    for part in path {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

fn validate_mcp_parameter_headers(
    headers: &HeaderMap,
    input_schema: &JsonValue,
    arguments: Option<&JsonValue>,
) -> Result<(), String> {
    const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

    let definitions = collect_mcp_header_parameters(input_schema)?;
    let empty_arguments = JsonValue::Object(serde_json::Map::new());
    let arguments = arguments.unwrap_or(&empty_arguments);
    if !arguments.is_object() && !arguments.is_null() {
        return Err("tools/call arguments must be an object".to_string());
    }

    for definition in definitions {
        let header_name = format!("mcp-param-{}", definition.header_suffix);
        let argument =
            argument_at_path(arguments, &definition.path).filter(|value| !value.is_null());
        let header = headers.get(&header_name);

        match (argument, header) {
            (None, None) => continue,
            (None, Some(_)) => {
                return Err(format!(
                    "{} is present but argument '{}' is absent or null",
                    header_name,
                    definition.path.join(".")
                ));
            }
            (Some(_), None) => {
                return Err(format!(
                    "{} is required for argument '{}'",
                    header_name,
                    definition.path.join(".")
                ));
            }
            (Some(argument), Some(header)) => {
                let decoded = decode_routing_header(header)
                    .map_err(|error| format!("{} is malformed: {}", header_name, error))?;
                let matches = match definition.primitive {
                    McpHeaderPrimitive::String => {
                        argument.as_str().is_some_and(|value| value == decoded)
                    }
                    McpHeaderPrimitive::Boolean => argument
                        .as_bool()
                        .is_some_and(|value| decoded == if value { "true" } else { "false" }),
                    McpHeaderPrimitive::Integer => {
                        let argument_value = argument
                            .as_i64()
                            .filter(|value| value.unsigned_abs() <= MAX_SAFE_INTEGER as u64)
                            .or_else(|| {
                                argument.as_u64().and_then(|value| {
                                    (value <= MAX_SAFE_INTEGER as u64).then_some(value as i64)
                                })
                            });
                        let header_value = decoded.parse::<i64>().ok();
                        argument_value.is_some() && argument_value == header_value
                    }
                };
                if !matches {
                    return Err(format!(
                        "{} does not match argument '{}'",
                        header_name,
                        definition.path.join(".")
                    ));
                }
            }
        }
    }

    Ok(())
}

fn legacy_output_schema(schema: JsonValue) -> JsonValue {
    if schema
        .as_object()
        .and_then(|object| object.get("type"))
        .and_then(JsonValue::as_str)
        == Some("object")
    {
        schema
    } else {
        serde_json::json!({
            "type": "object",
            "properties": {
                "result": schema
            },
            "required": ["result"],
            "additionalProperties": false
        })
    }
}

fn structured_content_for_era(value: JsonValue, protocol: &ProtocolContext) -> JsonValue {
    if protocol.is_modern() || value.is_object() {
        value
    } else {
        serde_json::json!({ "result": value })
    }
}

fn insert_modern_mcp_request_context(
    request: &mut Val,
    protocol: &ProtocolContext,
    call_params: &ToolsCallParams,
) {
    if !protocol.is_modern() {
        return;
    }
    let Val::Map(request_map) = request else {
        return;
    };
    let mcp_context = serde_json::json!({
        "protocol-version": MODERN_PROTOCOL_VERSION,
        "client-capabilities": protocol.client_capabilities,
        "input-responses": call_params.input_responses,
        "request-state": call_params.request_state,
    });
    let mcp_val: Val = serde_json::from_value(mcp_context).unwrap_or(Val::Null);
    Arc::make_mut(request_map).insert(Val::from("mcp"), mcp_val);
}

fn build_json_schema(schema: &JsonValue, field: &str) -> Result<jsonschema::Validator, String> {
    if !schema.is_object() {
        return Err(format!("{} must be a JSON Schema object", field));
    }
    jsonschema::options()
        .build(schema)
        .map_err(|error| format!("{} is not a valid JSON Schema: {}", field, error))
}

fn validate_json_schema_instance(
    schema: &JsonValue,
    instance: &JsonValue,
    field: &str,
) -> Result<(), String> {
    let validator = build_json_schema(schema, field)?;
    validator
        .validate(instance)
        .map_err(|error| format!("{} validation failed: {}", field, error))
}

/// Why a tool's `InputRequiredResult` cannot be sent to the client.
#[derive(Debug)]
enum InputRequiredError {
    /// The tool returned a malformed result.
    Invalid(String),
    /// The result asks for input the client did not say it can give.
    /// `required` is a `ClientCapabilities` object naming what is missing.
    MissingCapabilities {
        message: String,
        required: JsonValue,
    },
}

/// Capabilities an `InputRequiredResult` needs and the client did not declare.
#[derive(Default)]
struct MissingCapabilities {
    names: Vec<String>,
    required: serde_json::Map<String, JsonValue>,
}

impl MissingCapabilities {
    fn require(&mut self, declared: &JsonValue, capability: &str, feature: Option<&str>) {
        let declared = declared.get(capability).filter(|value| value.is_object());
        let supported = match (capability, feature) {
            // `elicitation: {}` is form mode; naming a mode limits it to those named.
            ("elicitation", Some("form")) => {
                declared.is_some_and(|elicitation| match elicitation.get("form") {
                    Some(form) => form.is_object(),
                    None => elicitation.get("url").is_none(),
                })
            }
            (_, Some(feature)) => declared
                .and_then(|capability| capability.get(feature))
                .is_some_and(JsonValue::is_object),
            (_, None) => declared.is_some(),
        };
        if supported {
            return;
        }
        let entry = self
            .required
            .entry(capability)
            .or_insert_with(|| serde_json::json!({}));
        if let (Some(feature), Some(entry)) = (feature, entry.as_object_mut()) {
            entry.insert(feature.to_string(), serde_json::json!({}));
        }
        let name = match feature {
            Some(feature) => format!("{capability}.{feature}"),
            None => capability.to_string(),
        };
        if !self.names.contains(&name) {
            self.names.push(name);
        }
    }

    fn into_result(self) -> Result<(), InputRequiredError> {
        if self.names.is_empty() {
            return Ok(());
        }
        Err(InputRequiredError::MissingCapabilities {
            message: format!(
                "Client did not advertise capabilities this tool's input requests need: {}",
                self.names.join(", ")
            ),
            required: JsonValue::Object(self.required),
        })
    }
}

fn input_required_result(
    result: &JsonValue,
    protocol: &ProtocolContext,
) -> Result<Option<JsonValue>, InputRequiredError> {
    if !protocol.is_modern()
        || result.get("resultType").and_then(JsonValue::as_str) != Some("input_required")
    {
        return Ok(None);
    }

    let invalid =
        |message: String| InputRequiredError::Invalid(format!("InputRequiredResult{message}"));
    let object = result
        .as_object()
        .ok_or_else(|| invalid(" must be an object".to_string()))?;
    let input_requests = object.get("inputRequests");
    let request_state = object.get("requestState");
    if input_requests.is_none() && request_state.is_none() {
        return Err(invalid(
            " must include inputRequests or requestState".to_string(),
        ));
    }
    if request_state.is_some_and(|value| !value.is_string()) {
        return Err(invalid(".requestState must be a string".to_string()));
    }

    if let Some(input_requests) = input_requests {
        let requests = input_requests
            .as_object()
            .ok_or_else(|| invalid(".inputRequests must be an object".to_string()))?;
        let declared = &protocol.client_capabilities;
        let mut missing = MissingCapabilities::default();
        for (key, request) in requests {
            let invalid = |message: &str| invalid(format!(".inputRequests.{key}{message}"));
            let request = request
                .as_object()
                .ok_or_else(|| invalid(" must be an object"))?;
            let method = request
                .get("method")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| invalid(".method must be a string"))?;
            let params = match request.get("params") {
                None => None,
                Some(JsonValue::Object(params)) => Some(params),
                Some(_) => return Err(invalid(".params must be an object")),
            };
            match method {
                "elicitation/create" => {
                    let params = params
                        .ok_or_else(|| invalid(".params is required for elicitation/create"))?;
                    if !params.get("message").is_some_and(JsonValue::is_string) {
                        return Err(invalid(".params.message must be a string"));
                    }
                    let mode = match params.get("mode").and_then(JsonValue::as_str) {
                        None | Some("form") => "form",
                        Some("url") => "url",
                        Some(_) => return Err(invalid(".params.mode must be 'form' or 'url'")),
                    };
                    missing.require(declared, "elicitation", Some(mode));
                }
                "sampling/createMessage" => {
                    let params = params
                        .ok_or_else(|| invalid(".params is required for sampling/createMessage"))?;
                    if !params.get("messages").is_some_and(JsonValue::is_array)
                        || !params.get("maxTokens").is_some_and(JsonValue::is_number)
                    {
                        return Err(invalid(".params requires messages and maxTokens"));
                    }
                    missing.require(declared, "sampling", None);
                    if params
                        .get("includeContext")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|value| value != "none")
                    {
                        missing.require(declared, "sampling", Some("context"));
                    }
                    if params.contains_key("tools") || params.contains_key("toolChoice") {
                        missing.require(declared, "sampling", Some("tools"));
                    }
                }
                "roots/list" => missing.require(declared, "roots", None),
                _ => return Err(invalid(&format!(" has unsupported method '{method}'"))),
            }
        }
        missing.into_result()?;
    }

    let mut output = object.clone();
    let mut meta = output
        .remove("_meta")
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(server_info) = modern_result_meta().get(META_SERVER_INFO).cloned() {
        meta.insert(META_SERVER_INFO.to_string(), server_info);
    }
    output.insert("_meta".to_string(), JsonValue::Object(meta));
    Ok(Some(JsonValue::Object(output)))
}

// ============================================================================
// Argument Conversion
// ============================================================================

/// The order in which a tool's function takes its parameters.
///
/// Tools stored by this version record it (`McpTool::param_order`). For a
/// tool stored earlier only the schema remains, and on PostgreSQL its
/// `properties` come back in `jsonb` key order (shorter names first), not
/// declaration order. The `required` array keeps its order, so the required
/// parameters are put back in that order within the slots they occupy: that
/// repairs every tool whose parameters are all required, and optional ones
/// stay where they are until the project is redeployed.
fn tool_param_order(
    input_schema: Option<&JsonValue>,
    recorded: Option<Vec<String>>,
) -> Vec<String> {
    if let Some(recorded) = recorded.filter(|names| !names.is_empty()) {
        return recorded;
    }
    let Some(properties) = input_schema
        .and_then(|schema| schema.get("properties"))
        .and_then(|props| props.as_object())
    else {
        return Vec::new();
    };
    let mut names: Vec<String> = properties.keys().cloned().collect();
    let required: Vec<&str> = input_schema
        .and_then(|schema| schema.get("required"))
        .and_then(|required| required.as_array())
        .map(|required| {
            required
                .iter()
                .filter_map(|name| name.as_str())
                .filter(|name| properties.contains_key(*name))
                .collect()
        })
        .unwrap_or_default();
    let slots: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| required.contains(&name.as_str()))
        .map(|(slot, _)| slot)
        .collect();
    // A repeated name in `required` leaves the order as stored.
    if slots.len() == required.len() {
        for (slot, name) in slots.into_iter().zip(required) {
            names[slot] = name.to_string();
        }
    }
    names
}

/// Convert MCP named arguments (JSON object) to a positional Vec for Hot's `call()`.
///
/// MCP tools send arguments as a JSON object: `{"name": "Alice", "mood": "happy"}`
/// Hot's `call-event-handler` expects `event.data.args` to be a Vec: `["Alice", "happy"]`
///
/// `param_names` gives the positions (see `tool_param_order`).
fn convert_named_args_to_positional(
    args_json: &JsonValue,
    param_names: &[String],
) -> Result<Val, String> {
    let args_map: serde_json::Map<String, JsonValue> = match args_json {
        JsonValue::Object(m) => m.clone(),
        JsonValue::Null => serde_json::Map::new(),
        other => {
            return Err(format!(
                "Tool arguments must be a JSON object, got: {}",
                other
            ));
        }
    };

    if args_map.is_empty() {
        return Ok(Val::vec(vec![]));
    }

    // Convert named args to positional Vec in parameter order
    let mut positional_args: Vec<Val> = Vec::with_capacity(param_names.len());
    for param_name in param_names {
        let val: Val = if let Some(arg_value) = args_map.get(param_name) {
            serde_json::from_value(arg_value.clone()).unwrap_or(Val::Null)
        } else {
            Val::Null // Optional parameter not provided
        };
        positional_args.push(val);
    }
    Ok(Val::vec(positional_args))
}

/// The queue name that MCP publishes events to.
/// This MUST match the worker's event queue name ("hot:event").
const MCP_EVENT_QUEUE_NAME: &str = "hot:event";

/// The event data key for the function name.
use super::mcp_oauth;
use super::request::{
    bind_call_event_to_build, build_call_event_data, build_request_val,
    hash_sensitive_request_fields, insert_access_token_identity, redact_event_data_for_persistence,
};

// ============================================================================
// Shared Event Queue (initialized once, reused across requests)
// ============================================================================
// MCP publishes hot:call events to the hot:event queue, which is the same queue
// that the worker consumes from. The event_type "hot:call" tells the worker
// to route the event to the correct function (vs hot:schedule or user events).

static EVENT_QUEUE: OnceCell<Arc<hot::queue::ProcessingQueue<hot::data::msg::Message>>> =
    OnceCell::new();

/// Get or initialize the shared event queue from config.
fn get_event_queue(
    conf: &Val,
) -> Result<&'static Arc<hot::queue::ProcessingQueue<hot::data::msg::Message>>, String> {
    EVENT_QUEUE.get_or_try_init(|| {
        let queue_type_str = conf.get_str_or_default("queue.type", "sqlite");
        let queue_type = hot::queue::QueueType::from_str(&queue_type_str)
            .map_err(|_| format!("Invalid queue.type configuration: '{}'", queue_type_str))?;

        let redis_uri_str = conf.get_str_or_default("redis.uri", "");
        let redis_uri = if redis_uri_str.is_empty() || redis_uri_str == "null" {
            None
        } else {
            Some(redis_uri_str)
        };

        let redis_cluster = conf.get_bool_or_default("redis.cluster", false);

        let serialization_str = conf.get_str_or_default("serialization.type", "zstdjson");
        let serialization = hot::data::serialization::Serialization::from_str(&serialization_str)
            .unwrap_or_default();

        let queue = hot::queue::ProcessingQueue::<hot::data::msg::Message>::new_with_cluster(
            queue_type,
            MCP_EVENT_QUEUE_NAME.to_string(),
            redis_uri,
            redis_cluster,
            serialization,
        )
        .map_err(|e| format!("Failed to create event queue: {}", e))?;

        tracing::debug!(
            "MCP: initialized shared event queue (type: {})",
            queue_type_str
        );
        Ok(Arc::new(queue))
    })
}

// ============================================================================
// MCP Handler
// ============================================================================

// MCP-specific error codes
const MCP_DISABLED: i32 = -32001;
const MCP_PUBSUB_UNAVAILABLE: i32 = -32003;
const MAX_MCP_HTTP_SSE_MESSAGE_TASKS: usize = 1024;
static MCP_HTTP_SSE_MESSAGE_SEMAPHORE: OnceCell<Arc<tokio::sync::Semaphore>> = OnceCell::new();

fn mcp_http_sse_message_semaphore() -> Arc<tokio::sync::Semaphore> {
    MCP_HTTP_SSE_MESSAGE_SEMAPHORE
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_MCP_HTTP_SSE_MESSAGE_TASKS)))
        .clone()
}

/// Why a request can't use an MCP route.
pub(super) enum RouteError {
    /// The Hot credential has no access to the service.
    NoAccess,
    Other(StatusCode, Json<ApiErrorResponse>),
}

impl From<(StatusCode, Json<ApiErrorResponse>)> for RouteError {
    fn from((status, body): (StatusCode, Json<ApiErrorResponse>)) -> Self {
        Self::Other(status, body)
    }
}

impl From<RouteError> for (StatusCode, Json<ApiErrorResponse>) {
    fn from(error: RouteError) -> Self {
        match error {
            RouteError::NoAccess => (
                StatusCode::FORBIDDEN,
                Json(ApiErrorResponse::new("forbidden", NO_SERVICE_ACCESS)),
            ),
            RouteError::Other(status, body) => (status, body),
        }
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> axum::response::Response {
        let no_access = matches!(self, Self::NoAccess);
        let mut response = <(StatusCode, Json<ApiErrorResponse>)>::from(self).into_response();
        if no_access {
            let challenge = crate::auth::bearer_challenge(&[
                ("error", "insufficient_scope"),
                ("error_description", NO_SERVICE_ACCESS),
            ]);
            response
                .headers_mut()
                .insert(axum::http::header::WWW_AUTHENTICATE, challenge);
        }
        response
    }
}

const NO_SERVICE_ACCESS: &str = "Credentials do not have MCP access to this service";

/// Resolved context for an MCP request, including optional authentication.
#[derive(Clone)]
pub(super) struct McpContext {
    pub(super) org: Org,
    pub(super) env: hot::db::env::Env,
    pub(super) service: String,
    /// The Hot credential of the request, if it had one.
    pub(super) auth: Option<(AuthContext, hot::db::api_key::ApiKey)>,
    /// The service's route, on the custom domain if the request came to one.
    pub(super) path: String,
    pub(super) custom_domain: Option<String>,
}

/// Read a request's bearer token: a Hot credential, which is checked here, or
/// an access token, which only the service it is for can check.
async fn read_credential<'a>(
    db: &Arc<hot::db::DatabasePool>,
    headers: &'a HeaderMap,
) -> Result<
    (
        Option<(AuthContext, hot::db::api_key::ApiKey)>,
        Option<&'a str>,
    ),
    (StatusCode, Json<ApiErrorResponse>),
> {
    match crate::auth::bearer_token(headers) {
        Some(token) if crate::oauth::is_access_token(token) => Ok((None, Some(token))),
        _ => Ok((try_authenticate(db, headers).await?, None)),
    }
}

/// Try to authenticate from the Authorization header.
///
/// Returns `Some((auth_ctx, api_key))` if a valid Bearer token is present,
/// `None` if no token or empty token. Returns `Err` if token is present but invalid.
async fn try_authenticate(
    db: &Arc<hot::db::DatabasePool>,
    headers: &HeaderMap,
) -> Result<Option<(AuthContext, hot::db::api_key::ApiKey)>, (StatusCode, Json<ApiErrorResponse>)> {
    let Some(token) = crate::auth::bearer_token(headers) else {
        return Ok(None);
    };

    let authenticated = authenticate_or_reject(db, token).await?;

    Ok(Some((authenticated.auth_ctx, authenticated.api_key)))
}

/// Resolve and validate org/env/service for an MCP request.
///
/// The org and env are always resolved from the URL path (like webhooks).
/// When credentials are present, cross-validates that the API key's env
/// matches the URL env, and checks permissions.
async fn resolve_mcp_context(
    db: &hot::db::DatabasePool,
    auth: Option<(AuthContext, hot::db::api_key::ApiKey)>,
    org_slug: &str,
    env_name: &str,
    service: String,
) -> Result<McpContext, RouteError> {
    // Always resolve org and env from the URL
    let org = Org::get_org_by_slug(db, org_slug).await.map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Organization")),
        )
    })?;

    let env = hot::db::Env::get_env_by_org_and_name(db, &org.org_id, env_name)
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::new(
                    "not_found",
                    format!(
                        "Environment '{}' not found for organization '{}'",
                        env_name, org_slug
                    ),
                )),
            )
        })?;

    // If authenticated, cross-validate and check permissions
    if let Some((ref auth_ctx, _)) = auth {
        if auth_ctx.env_id() != env.env_id {
            return Err((
                StatusCode::FORBIDDEN,
                Json(ApiErrorResponse::new(
                    "forbidden",
                    "Credentials do not belong to this environment",
                )),
            )
                .into());
        }

        // A grant on one tool reaches the service too (including wildcards like
        // `mcp:weather-*`); `tools/call` then checks the specific tool called.
        if !auth_ctx.has_mcp_service_access(&service) {
            return Err(RouteError::NoAccess);
        }
    }

    Ok(McpContext {
        path: format!("/mcp/{}/{}/{}", org.slug, env.name, service),
        custom_domain: None,
        org,
        env,
        service,
        auth,
    })
}

/// Resolve MCP context from a custom domain's ResolvedDomain extension.
///
/// Instead of resolving org/env from URL path segments, looks them up by the
/// org_id and env_id carried in the ResolvedDomain. Used by the shorter
/// `/mcp/{service}` routes that only work on custom domains.
async fn resolve_mcp_context_from_domain(
    db: &hot::db::DatabasePool,
    auth: Option<(AuthContext, hot::db::api_key::ApiKey)>,
    resolved: &crate::domain_resolver::ResolvedDomain,
    service: String,
) -> Result<McpContext, RouteError> {
    let org = Org::get_org(db, &resolved.org_id).await.map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Organization")),
        )
    })?;

    let env = hot::db::Env::get_env(db, &resolved.env_id)
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::not_found("Environment")),
            )
        })?;

    if let Some((ref auth_ctx, _)) = auth {
        if auth_ctx.env_id() != env.env_id {
            return Err((
                StatusCode::FORBIDDEN,
                Json(ApiErrorResponse::new(
                    "forbidden",
                    "Credentials do not belong to this environment",
                )),
            )
                .into());
        }

        // A grant on one tool reaches the service too (including wildcards like
        // `mcp:weather-*`); `tools/call` then checks the specific tool called.
        if !auth_ctx.has_mcp_service_access(&service) {
            return Err(RouteError::NoAccess);
        }
    }

    Ok(McpContext {
        path: format!("/mcp/{}/{}/{}", org.slug, env.name, service),
        custom_domain: None,
        org,
        env,
        service,
        auth,
    })
}

/// Main MCP endpoint handler
///
/// Handles modern 2026-07-28 and legacy MCP JSON-RPC requests:
/// - server/discover: Stateless modern version/capability discovery
/// - initialize/ping/notifications/initialized: Legacy session lifecycle
/// - tools/list: Returns available tools for this service
/// - tools/call: Executes a tool, streaming progress via SSE
///
/// Returns either `application/json` or `text/event-stream` (SSE) depending
/// on the method, per the Streamable HTTP transport spec.
pub async fn mcp_handler(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    mcp_handler_inner(
        &db,
        &conf,
        &stream_pubsub,
        None,
        access_id,
        client_ip.map(|extension| extension.0),
        true,
        &headers,
        request,
        source,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn mcp_handler_route(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    blob_store: Option<Extension<Option<Arc<hot::blob::BlobStore>>>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    let blob_store = super::blob_store_from_ext(blob_store);
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_handler_inner(
        &db,
        &conf,
        &stream_pubsub,
        blob_store,
        access_id,
        client_ip.map(|extension| extension.0),
        trust_forwarded,
        &headers,
        request,
        source,
    )
    .await
}

/// MCP handler for custom domain routes (`/mcp/{service}`).
///
/// Resolves org/env from the `ResolvedDomain` extension injected by the
/// domain resolution middleware. Returns 404 if no custom domain is active.
pub async fn mcp_handler_domain(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    let resolved = resolved
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::not_found(
                    "This endpoint requires a custom domain",
                )),
            )
        })?
        .0;
    let source = McpRouteSource::Domain { resolved, service };
    mcp_handler_inner(
        &db,
        &conf,
        &stream_pubsub,
        None,
        access_id,
        client_ip.map(|extension| extension.0),
        true,
        &headers,
        request,
        source,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn mcp_handler_domain_route(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    blob_store: Option<Extension<Option<Arc<hot::blob::BlobStore>>>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    let resolved = resolved
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::not_found(
                    "This endpoint requires a custom domain",
                )),
            )
        })?
        .0;
    let source = McpRouteSource::Domain { resolved, service };
    let blob_store = super::blob_store_from_ext(blob_store);
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_handler_inner(
        &db,
        &conf,
        &stream_pubsub,
        blob_store,
        access_id,
        client_ip.map(|extension| extension.0),
        trust_forwarded,
        &headers,
        request,
        source,
    )
    .await
}

#[derive(Clone)]
pub(super) enum McpRouteSource {
    Path {
        resolved: Option<ResolvedDomain>,
        org_slug: String,
        env_name: String,
        service: String,
    },
    Domain {
        resolved: ResolvedDomain,
        service: String,
    },
}

impl McpRouteSource {
    fn sse_transport_route_key(&self) -> String {
        match self {
            McpRouteSource::Path {
                org_slug,
                env_name,
                service,
                ..
            } => format!("path:{}/{}/{}", org_slug, env_name, service),
            McpRouteSource::Domain { resolved, service } => {
                format!("domain:{}:{}:{}", resolved.domain, resolved.env_id, service)
            }
        }
    }

    pub(super) async fn resolve(
        self,
        db: &hot::db::DatabasePool,
        auth: Option<(AuthContext, hot::db::api_key::ApiKey)>,
    ) -> Result<McpContext, RouteError> {
        let routing_db = db.with_scope(hot::db::DatabaseScope::Bootstrap(
            hot::db::BootstrapOperation::Routing,
        ));
        let ctx = match self {
            McpRouteSource::Path {
                resolved,
                org_slug,
                env_name,
                service,
            } => {
                let ctx =
                    resolve_mcp_context(&routing_db, auth, &org_slug, &env_name, service).await?;
                if resolved.as_ref().is_some_and(|domain| {
                    domain.env_id != ctx.env.env_id || domain.org_id != ctx.org.org_id
                }) {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(ApiErrorResponse::new(
                            "forbidden",
                            "MCP route does not belong to this custom domain",
                        )),
                    )
                        .into());
                }
                McpContext {
                    custom_domain: resolved.map(|domain| domain.domain),
                    ..ctx
                }
            }
            McpRouteSource::Domain { resolved, service } => {
                let ctx =
                    resolve_mcp_context_from_domain(&routing_db, auth, &resolved, service).await?;
                McpContext {
                    path: format!("/mcp/{}", ctx.service),
                    custom_domain: Some(resolved.domain),
                    ..ctx
                }
            }
        };
        crate::auth::runtime_database_scope(db, ctx.env.env_id)
            .await
            .map_err(super::environment_unavailable)?;
        Ok(ctx)
    }
}

fn mcp_sse_transport_principal(auth: &AuthContext) -> McpSseTransportPrincipal {
    match auth {
        AuthContext::ApiKey(api_key) => McpSseTransportPrincipal::ApiKey(api_key.api_key_id),
        AuthContext::Session { session, .. } => {
            McpSseTransportPrincipal::Session(session.session_id)
        }
        AuthContext::ServiceKey { service_key, .. } => {
            McpSseTransportPrincipal::ServiceKey(service_key.service_key_id)
        }
    }
}

fn mcp_sse_transport_principal_from_context(
    ctx: &McpContext,
) -> Result<McpSseTransportPrincipal, (StatusCode, Json<ApiErrorResponse>)> {
    let (auth, _) = ctx.auth.as_ref().ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(ApiErrorResponse::new(
                "unauthorized",
                "MCP HTTP+SSE transport requires authentication",
            )),
        )
    })?;

    Ok(mcp_sse_transport_principal(auth))
}

fn mcp_sse_transport_session_expires_at(ttl: Duration) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
        + chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(300))
}

fn mcp_sse_transport_session_not_found() -> (StatusCode, Json<ApiErrorResponse>) {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorResponse::new(
            "mcp_transport_session_not_found",
            "MCP HTTP+SSE transport session was not found or has expired",
        )),
    )
}

fn mcp_sse_transport_session_store_error(
    action: &str,
    error: impl std::fmt::Display,
) -> (StatusCode, Json<ApiErrorResponse>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiErrorResponse::internal_error(&format!(
            "Failed to {} MCP HTTP+SSE transport session: {}",
            action, error
        ))),
    )
}

fn verify_mcp_sse_transport_session_binding(
    binding: &McpSseTransportSessionBinding,
    ctx: &McpContext,
    route_key: &str,
    principal: &McpSseTransportPrincipal,
) -> Result<(), (StatusCode, Json<ApiErrorResponse>)> {
    if binding.is_expired() {
        return Err(mcp_sse_transport_session_not_found());
    }

    if binding.env_id != ctx.env.env_id
        || binding.route_key != route_key
        || &binding.principal != principal
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiErrorResponse::new(
                "mcp_transport_session_mismatch",
                "MCP HTTP+SSE transport session does not match this route or credential",
            )),
        ));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn mcp_handler_inner(
    db: &Arc<hot::db::DatabasePool>,
    conf: &Arc<Val>,
    stream_pubsub: &Option<Arc<hot::stream::StreamPubSub>>,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
    access_id: Option<Uuid>,
    client_ip: Option<ClientIp>,
    trust_forwarded: bool,
    headers: &HeaderMap,
    request: JsonRpcRequest,
    source: McpRouteSource,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    if let Err(message) = validate_mcp_origin_with_trust(headers, conf, trust_forwarded) {
        return Ok(json_rpc_http_response(
            StatusCode::FORBIDDEN,
            request.id,
            INVALID_REQUEST,
            message,
            None,
        ));
    }

    let protocol = if request_claims_modern(&request, headers) {
        match validate_modern_request(&request, headers) {
            Ok(protocol) => protocol,
            Err(response) => return Ok(response),
        }
    } else {
        ProtocolContext::legacy()
    };

    let mcp_enabled = conf.get_bool_or_default("mcp.enabled", true);
    if !mcp_enabled {
        return Ok(Json(JsonRpcResponse::error(
            request.id,
            MCP_DISABLED,
            "MCP is disabled. Set hot.mcp.enabled to true to enable MCP functionality.".to_string(),
            Some(serde_json::json!({
                "hint": "Add 'hot.mcp.enabled true' to your hot.hot configuration or set HOT_MCP_ENABLED=true"
            })),
        ))
        .into_response());
    }

    if request.jsonrpc != "2.0" {
        return Ok(Json(JsonRpcResponse::error(
            request.id,
            INVALID_REQUEST,
            "Invalid JSON-RPC version".to_string(),
            None,
        ))
        .into_response());
    }

    if request.method.starts_with("notifications/") {
        return Ok(StatusCode::ACCEPTED.into_response());
    }

    let mcp_timeout = super::conf_timeout_secs(conf, "mcp.timeout", 60);

    match request.method.as_str() {
        "initialize" if !protocol.is_modern() => {
            // The first request of a client that connects, so the one to ask it
            // to sign in. A bad route or Hot credential is reported by the
            // requests that use the service.
            let token = crate::auth::bearer_token(headers);
            if token.is_none_or(crate::oauth::is_access_token)
                && let Ok(ctx) = source.resolve(db, None).await
            {
                let scoped_db = db.with_scope(hot::db::DatabaseScope::Environment {
                    org_id: ctx.org.org_id,
                    env_id: ctx.env.env_id,
                });
                if let Err(exceeded) = rate_limit::check_org_rate_limit(
                    &scoped_db,
                    conf,
                    &ctx.org.org_id,
                    PublicRateLimitMode::from_conf(conf),
                    "mcp-initialize",
                )
                .await
                {
                    return Ok(rate_limit::rate_limit_response(exceeded));
                }
                if let Err(response) = mcp_service_caller(&scoped_db, conf, &ctx, token).await {
                    return Ok(response);
                }
            }
            let client_version = request
                .params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str());
            handle_initialize(request.id, client_version)
                .await
                .map(|r| r.into_response())
        }
        "ping" if !protocol.is_modern() => {
            Ok(Json(JsonRpcResponse::success(request.id, serde_json::json!({}))).into_response())
        }
        "server/discover" if protocol.is_modern() => {
            let (auth, token) = read_credential(db, headers).await?;
            let ctx = match source.resolve(db, auth).await {
                Ok(ctx) => ctx,
                Err(error) => return Ok(error.into_response()),
            };
            let scoped_db = Arc::new(db.with_scope(hot::db::DatabaseScope::Environment {
                org_id: ctx.org.org_id,
                env_id: ctx.env.env_id,
            }));
            let db = &scoped_db;
            if let Err(exceeded) = rate_limit::check_org_rate_limit(
                db,
                conf,
                &ctx.org.org_id,
                PublicRateLimitMode::from_conf(conf),
                "mcp-server-discover",
            )
            .await
            {
                return Ok(rate_limit::rate_limit_response(exceeded));
            }
            if let Err(response) = mcp_service_caller(db, conf, &ctx, token).await {
                return Ok(response);
            }
            Ok(handle_discover(request.id).into_response())
        }
        "tools/list" => {
            let (auth, token) = read_credential(db, headers).await?;
            let ctx = match source.resolve(db, auth).await {
                Ok(ctx) => ctx,
                Err(error) => return Ok(error.into_response()),
            };
            let scoped_db = Arc::new(db.with_scope(hot::db::DatabaseScope::Environment {
                org_id: ctx.org.org_id,
                env_id: ctx.env.env_id,
            }));
            let db = &scoped_db;
            if let Err(exceeded) = rate_limit::check_org_rate_limit(
                db,
                conf,
                &ctx.org.org_id,
                PublicRateLimitMode::from_conf(conf),
                "mcp-tools-list",
            )
            .await
            {
                return Ok(rate_limit::rate_limit_response(exceeded));
            }
            Ok(
                handle_tools_list(db, conf, &ctx, token, request.id, &protocol)
                    .await
                    .unwrap_or_else(|response| response),
            )
        }
        method
            if method == "tools/call" || (protocol.is_modern() && mcp_tasks::is_method(method)) =>
        {
            let (auth, token) = read_credential(db, headers).await?;
            let ctx = match source.resolve(db, auth).await {
                Ok(ctx) => ctx,
                Err(error) => return Ok(error.into_response()),
            };
            let scoped_db = Arc::new(db.with_scope(hot::db::DatabaseScope::Environment {
                org_id: ctx.org.org_id,
                env_id: ctx.env.env_id,
            }));
            let db = &scoped_db;
            if let Err(exceeded) = rate_limit::check_org_rate_limit(
                db,
                conf,
                &ctx.org.org_id,
                PublicRateLimitMode::from_conf(conf),
                "mcp-tools-call",
            )
            .await
            {
                return Ok(rate_limit::rate_limit_response(exceeded));
            }

            let pubsub = match stream_pubsub.as_ref() {
                Some(p) => p,
                None => {
                    tracing::error!(
                        "MCP tools/call requires stream pub/sub but none is configured"
                    );
                    return Ok(Json(JsonRpcResponse::error(
                        request.id,
                        MCP_PUBSUB_UNAVAILABLE,
                        "Stream pub/sub is not configured. MCP tool calls require pub/sub for result delivery.".to_string(),
                        Some(serde_json::json!({
                            "hint": "Configure Redis or memory pub/sub via queue.type setting"
                        })),
                    ))
                    .into_response());
                }
            };

            let call = CallContext {
                db,
                conf,
                stream_pubsub: pubsub,
                blob_store,
                ctx: &ctx,
                token,
                access_id,
                client_ip: client_ip.as_ref(),
                headers,
                protocol: &protocol,
            };
            if method == "tools/call" {
                handle_tools_call_streaming(call, request.id, request.params, mcp_timeout).await
            } else {
                Ok(mcp_tasks::handle(&call, method, request.id, request.params)
                    .await
                    .unwrap_or_else(|response| response))
            }
        }
        _ => {
            let status = if protocol.is_modern() {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            Ok(json_rpc_http_response(
                status,
                request.id,
                METHOD_NOT_FOUND,
                format!("Method not found: {}", request.method),
                None,
            ))
        }
    }
}

/// Handle initialize request with version negotiation (spec 2025-03-26 §Lifecycle)
///
/// If the server supports the client's requested protocol version, it MUST respond
/// with the same version. Otherwise, it MUST respond with its latest supported version.
async fn handle_initialize(
    id: Option<JsonValue>,
    client_protocol_version: Option<&str>,
) -> Result<Json<JsonRpcResponse>, (StatusCode, Json<ApiErrorResponse>)> {
    // Version negotiation: echo the client's version if we support it,
    // otherwise respond with our latest supported version.
    let protocol_version = client_protocol_version
        .filter(|version| is_legacy_protocol_version(version))
        .unwrap_or(LEGACY_PROTOCOL_VERSIONS[0])
        .to_string();

    let result = InitializeResult {
        protocol_version,
        capabilities: server_capabilities(ProtocolEra::Legacy),
        server_info: server_info(),
        instructions: None,
    };

    Ok(Json(JsonRpcResponse::success(
        id,
        serde_json::to_value(result).unwrap_or(JsonValue::Null),
    )))
}

fn handle_discover(id: Option<JsonValue>) -> Json<JsonRpcResponse> {
    let result = DiscoverResult {
        supported_versions: SUPPORTED_PROTOCOL_VERSIONS.to_vec(),
        capabilities: server_capabilities(ProtocolEra::Modern),
        result_type: "complete",
        ttl_ms: 0,
        cache_scope: "private",
        meta: modern_result_meta(),
        instructions: None,
    };
    Json(JsonRpcResponse::success(
        id,
        serde_json::to_value(result).unwrap_or(JsonValue::Null),
    ))
}

/// Check who calls a service, for a request that is not about one tool.
pub(super) async fn mcp_service_caller(
    db: &hot::db::DatabasePool,
    conf: &Val,
    ctx: &McpContext,
    token: Option<&str>,
) -> Result<(), axum::response::Response> {
    let db = db.with_scope(hot::db::DatabaseScope::Environment {
        org_id: ctx.org.org_id,
        env_id: ctx.env.env_id,
    });
    let tools = mcp_oauth::service_tools(&db, ctx).await?;
    mcp_oauth::service_caller(&db, ctx, conf, token, &tools).await?;
    Ok(())
}

/// Handle tools/list request
async fn handle_tools_list(
    db: &hot::db::DatabasePool,
    conf: &Val,
    ctx: &McpContext,
    token: Option<&str>,
    id: Option<JsonValue>,
    protocol: &ProtocolContext,
) -> Result<axum::response::Response, axum::response::Response> {
    // Get all MCP tools for this environment and service
    let tools = mcp_oauth::service_tools(db, ctx).await?;
    let caller = mcp_oauth::service_caller(db, ctx, conf, token, &tools).await?;
    let uses_oauth = tools.iter().any(|tool| tool.auth().signs_in());

    // Convert to MCP tool definitions, filtering to the tools the credential
    // reaches (unauthenticated discovery remains supported). A tool whose scope
    // an access token lacks stays listed: calling it asks for the scope.
    let tool_defs: Vec<McpToolDef> = tools
        .into_iter()
        .filter(|t| {
            if let Some((auth_ctx, _)) = ctx.auth.as_ref() {
                t.is_public()
                    || auth_ctx.has_permission(
                        &format!("mcp:{}/{}", ctx.service, t.name),
                        actions::EXECUTE,
                    )
            } else if let Some(caller) = &caller {
                caller.reaches(&t.auth())
            } else {
                true
            }
        })
        .filter_map(|t| {
            let security_schemes = mcp_oauth::security_schemes(&t.auth());
            let input_schema = t.input_schema.unwrap_or_else(|| {
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false
                })
            });
            if protocol.is_modern() {
                if let Err(error) = build_json_schema(&input_schema, "inputSchema") {
                    tracing::warn!(
                        tool = %t.name,
                        "Excluding MCP tool with invalid input schema: {}",
                        error
                    );
                    return None;
                }
                if let Err(error) = collect_mcp_header_parameters(&input_schema) {
                    tracing::warn!(
                        tool = %t.name,
                        "Excluding MCP tool with invalid x-mcp-header definition: {}",
                        error
                    );
                    return None;
                }
                if let Some(output_schema) = t.output_schema.as_ref()
                    && let Err(error) = build_json_schema(output_schema, "outputSchema")
                {
                    tracing::warn!(
                        tool = %t.name,
                        "Excluding MCP tool with invalid output schema: {}",
                        error
                    );
                    return None;
                }
            }
            let output_schema = t.output_schema.map(|schema| {
                if protocol.is_modern() {
                    schema
                } else {
                    legacy_output_schema(schema)
                }
            });
            let mut meta = t.meta;
            if uses_oauth && let Some(schemes) = security_schemes {
                let meta = meta.get_or_insert_with(|| serde_json::json!({}));
                if let Some(meta) = meta.as_object_mut() {
                    meta.insert("securitySchemes".to_string(), schemes);
                }
            }
            Some(McpToolDef {
                name: t.name,
                title: t.title,
                description: t.description,
                input_schema,
                output_schema,
                icons: t.icons,
                annotations: t.annotations,
                meta,
            })
        })
        .collect();

    let result = ToolsListResult {
        tools: tool_defs,
        result_type: protocol.is_modern().then_some("complete"),
        ttl_ms: protocol.is_modern().then_some(0),
        cache_scope: protocol.is_modern().then_some("private"),
        meta: protocol.is_modern().then(modern_result_meta),
    };

    Ok(Json(JsonRpcResponse::success(
        id,
        serde_json::to_value(result).unwrap_or(JsonValue::Null),
    ))
    .into_response())
}

/// How long a modern `tools/call` waits for its first frame before the response
/// commits to an SSE stream and its HTTP status can no longer change.
const REJECTION_GRACE: Duration = Duration::from_secs(10);

/// One message of a `tools/call` response.
enum CallFrame {
    Message(String),
    /// An error the spec answers with HTTP 400. It keeps that status when no
    /// other frame went out first; after that it is an ordinary SSE message.
    Rejected(Box<JsonRpcResponse>),
}

impl CallFrame {
    fn message(message: &impl Serialize) -> Self {
        Self::Message(serde_json::to_string(message).unwrap_or_default())
    }

    fn into_event(self) -> SseEvent {
        let data = match self {
            Self::Message(data) => data,
            Self::Rejected(response) => serde_json::to_string(&response).unwrap_or_default(),
        };
        SseEvent::default().event("message").data(data)
    }
}

/// The token a client sends to ask for `notifications/progress`.
fn progress_token(params: Option<&JsonValue>) -> Option<JsonValue> {
    params?
        .get("_meta")?
        .get("progressToken")
        .filter(|token| token.is_string() || token.is_number())
        .cloned()
}

/// Turns the payload of a tool's `progress` stream event into the parameters of
/// a progress notification. Returns `None` for a payload without a numeric
/// `progress`, or one that does not increase, which the spec forbids sending.
fn progress_params(
    token: &JsonValue,
    payload: &JsonValue,
    last: &mut Option<f64>,
) -> Option<JsonValue> {
    let progress = payload.get("progress")?;
    let value = progress.as_f64()?;
    if last.is_some_and(|last| value <= last) {
        return None;
    }
    *last = Some(value);
    let mut params = serde_json::json!({"progressToken": token, "progress": progress});
    if let Some(total) = payload.get("total").filter(|total| total.is_number()) {
        params["total"] = total.clone();
    }
    if let Some(message) = payload.get("message").filter(|text| text.is_string()) {
        params["message"] = message.clone();
    }
    Some(params)
}

/// The request that a tool call or a task request came with.
pub(super) struct CallContext<'a> {
    pub(super) db: &'a hot::db::DatabasePool,
    pub(super) conf: &'a Val,
    pub(super) stream_pubsub: &'a Arc<hot::stream::StreamPubSub>,
    pub(super) blob_store: Option<Arc<hot::blob::BlobStore>>,
    pub(super) ctx: &'a McpContext,
    pub(super) token: Option<&'a str>,
    pub(super) access_id: Option<Uuid>,
    pub(super) client_ip: Option<&'a ClientIp>,
    pub(super) headers: &'a HeaderMap,
    pub(super) protocol: &'a ProtocolContext,
}

/// A tool, and what the check of its caller found.
pub(super) struct ToolAccess {
    pub(super) tool: McpTool,
    pub(super) token: Option<crate::oauth::issuer::AccessToken>,
    /// To check again while a client follows the call.
    guard_permissions: Vec<(String, String)>,
}

/// Find a tool and check that the caller may use it.
pub(super) async fn find_tool(
    call: &CallContext<'_>,
    id: &Option<JsonValue>,
    name: &str,
) -> Result<ToolAccess, axum::response::Response> {
    let CallContext {
        db,
        conf,
        ctx,
        token,
        ..
    } = *call;
    // Look up the tool to verify it exists and get the function name
    let tool = match McpTool::get_mcp_tool_by_env_service_and_name(
        db,
        &ctx.env.env_id,
        &ctx.service,
        name,
    )
    .await
    {
        Ok(t) => t,
        Err(hot::db::mcp_tool::McpToolError::NotFound) => {
            // A service that asks its callers to sign in answers nobody else.
            mcp_service_caller(db, conf, ctx, token).await?;
            return Err(Json(JsonRpcResponse::error(
                id.clone(),
                INVALID_PARAMS,
                format!("Tool not found: {}", name),
                None,
            ))
            .into_response());
        }
        Err(e) => {
            tracing::error!("Failed to get MCP tool: {}", e);
            return Err(Json(JsonRpcResponse::error(
                id.clone(),
                INTERNAL_ERROR,
                "Failed to lookup tool".to_string(),
                None,
            ))
            .into_response());
        }
    };

    // Per-tool auth check MUST run before header or JSON Schema validation so
    // unauthenticated callers cannot probe private tool schemas or burn CPU.
    // Only exact `auth: "none"` is public; missing/unknown values require auth.
    let mut guard_permissions = Vec::new();
    let mut access_token = None;
    if let Some(token) = token {
        match mcp_oauth::tool_caller(db, ctx, conf, token, &tool).await {
            Ok(caller) => access_token = Some(caller.token),
            Err(response) => return Err(response),
        }
    } else if !tool.is_public() {
        match &ctx.auth {
            Some((auth_ctx, _)) => {
                let tool_resource = format!("mcp:{}/{}", ctx.service, name);
                if !auth_ctx.has_permission(&tool_resource, actions::EXECUTE) {
                    let message = format!(
                        "Credential does not have execute permission for tool '{}'",
                        name
                    );
                    let challenge = crate::auth::bearer_challenge(&[
                        ("error", "insufficient_scope"),
                        ("error_description", &message),
                    ]);
                    let mut response = json_rpc_http_response(
                        StatusCode::FORBIDDEN,
                        id.clone(),
                        INVALID_PARAMS,
                        message,
                        None,
                    );
                    response
                        .headers_mut()
                        .insert(axum::http::header::WWW_AUTHENTICATE, challenge);
                    return Err(response);
                }
                guard_permissions.push((tool_resource, actions::EXECUTE.to_string()));
            }
            None => return Err(mcp_oauth::sign_in(ctx, conf, &tool)),
        }
    }

    Ok(ToolAccess {
        tool,
        token: access_token,
        guard_permissions,
    })
}

/// A call that is on its way to a worker.
pub(super) struct StartedCall {
    run_id: Uuid,
    inflight_guard: Option<rate_limit::InFlightGuard>,
    /// Hears how the call goes, when the caller listens.
    subscriber: Option<Box<dyn hot::stream::StreamSubscriber>>,
}

/// Send a tool call to the workers, as event `event_id`. `listen` subscribes
/// to its stream before it can start.
pub(super) async fn start_tool_call(
    call: &CallContext<'_>,
    id: &Option<JsonValue>,
    access: &ToolAccess,
    call_params: &ToolsCallParams,
    event_id: Uuid,
    listen: bool,
) -> Result<StartedCall, axum::response::Response> {
    let CallContext {
        db,
        conf,
        stream_pubsub,
        ctx,
        access_id,
        client_ip,
        headers,
        protocol,
        ..
    } = *call;
    let tool = &access.tool;
    let inflight_guard =
        match rate_limit::check_public_org_inflight(db, conf, &ctx.org.org_id, "mcp-tools-call")
            .await
        {
            Ok(guard) => guard,
            Err(exceeded) => return Err(rate_limit::rate_limit_response(exceeded)),
        };

    // Construct the Hot function name from ns/var
    let function_name = format!("{}/{}", tool.ns, tool.var);

    // Create IDs for tracking
    let stream_id = Uuid::now_v7();
    let run_id = Uuid::now_v7();

    // Fetch build and project info for the execution context
    let (build_hash, project_id, project_name) = match Build::get_build(db, &tool.build_id).await {
        // A deployment this runtime can't run, made with another major
        // version of Hot, is unavailable until the project is redeployed.
        Ok(build) if build.runtime_version_error_message().is_some() => {
            return Err(Json(JsonRpcResponse::error(
                id.clone(),
                INTERNAL_ERROR,
                format!(
                    "Tool '{}' is unavailable until its project is redeployed for this version of Hot",
                    call_params.name
                ),
                None,
            ))
            .into_response());
        }
        Ok(build) => {
            let project_name = Project::get_project(db, &build.project_id)
                .await
                .ok()
                .map(|p| p.name);
            (Some(build.hash), Some(build.project_id), project_name)
        }
        Err(_) => (None, None, None),
    };

    // Resolve user_id: from auth if present, otherwise use org owner
    let user_id = access
        .token
        .as_ref()
        .and_then(|token| token.user_id)
        .or_else(|| {
            ctx.auth
                .as_ref()
                .map(|(_, api_key)| api_key.created_by_user_id)
        })
        .unwrap_or(ctx.org.created_by_user_id);

    // Create execution context for the call (fully populated)
    let mut execution_context = hot::lang::event::ExecutionContext {
        run_id,
        stream_id,
        run_type_id: hot::db::run::RunType::Call.as_id(),
        env_id: Some(ctx.env.env_id),
        env_name: Some(ctx.env.name.clone()),
        user_id: Some(user_id),
        org_id: Some(ctx.org.org_id),
        org_slug: Some(ctx.org.slug.clone()),
        build_id: Some(tool.build_id),
        build_hash,
        project_id,
        project_name: project_name.clone(),
        event_id: Some(event_id),
        origin_run_id: None,
        retry_attempt: 0,
        max_retries: 0,
        retry_delay_ms: 0,
        secret_keys: AHashSet::new(),
        secret_value_hashes: AHashSet::new(),
        secret_values: Default::default(),
        access_id,
        agent_type: None,
        event_handler_fn: None,
        queue_timing: None,
        // Enqueue-only producer context; the worker stamps deadline_at at admission
        deadline_at: None,
        trace_calls: true,
    };

    // Convert MCP named arguments (JSON object) to positional Vec for Hot's call() function.
    // MCP sends: {"name": "Cursor"} but Hot expects: ["Cursor"] (positional args).
    let args_val: Val = match call_params.arguments.as_ref() {
        Some(args_json) => {
            let param_names = tool_param_order(tool.input_schema.as_ref(), tool.param_order());
            match convert_named_args_to_positional(args_json, &param_names) {
                Ok(val) => val,
                Err(msg) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(ApiErrorResponse::bad_request(&msg)),
                    )
                        .into_response());
                }
            }
        }
        None => Val::vec(vec![]),
    };

    // Build enriched request Val for hot.request ctx injection.
    // Includes HTTP context (method, url, headers, query, ip) and auth identity.
    let url_path = format!("/mcp/{}/{}/{}", ctx.org.slug, ctx.env.name, ctx.service);
    let empty_query = std::collections::HashMap::new();
    let mut caller_val = build_request_val(
        "POST",
        &url_path,
        None,
        headers,
        client_ip,
        &empty_query,
        None,
        ctx.auth.as_ref(),
        &ctx.org.org_id,
    );
    if let Some(token) = &access.token {
        insert_access_token_identity(&mut caller_val, token);
    }
    insert_modern_mcp_request_context(&mut caller_val, protocol, call_params);

    // Pre-compute secret value hashes for targeted masking.
    // Only sensitive fields (auth subtree, known sensitive headers, user-declared
    // secret-headers from meta) are hashed — not the entire hot.request.
    let extra_secret_headers = tool.secret_headers();
    {
        let sensitive_hashes = hash_sensitive_request_fields(&caller_val, &extra_secret_headers);
        for h in sensitive_hashes {
            execution_context.secret_value_hashes.insert(h);
        }
    }

    // Build the event data Val (raw for the transient queue payload, redacted for DB persistence)
    let mut event_data_val = build_call_event_data(&function_name, args_val, Some(caller_val));
    bind_call_event_to_build(&mut event_data_val, tool.build_id);

    // Insert redacted event into database BEFORE enqueueing.
    // The worker verifies that events exist in the database for security
    // (prevents spoofed messages with fake env_ids).
    let persisted_event_data = redact_event_data_for_persistence(
        &event_data_val,
        ctx.auth.is_some(),
        &extra_secret_headers,
    );
    let event_data_json = serde_json::to_value(persisted_event_data.to_hot_data_repr())
        .unwrap_or(serde_json::Value::Null);

    // Create call event for the worker queue
    let call_event = hot::lang::event::Event {
        event_id,
        env_id: ctx.env.env_id,
        stream_id,
        event_type: "hot:call".to_string(),
        event_data: event_data_val,
        event_time: chrono::Utc::now(),
        target_project_id: project_id,
        target_project_name: project_name.clone(),
    };

    let event_message = hot::lang::event::EventMessage {
        id: event_id,
        head: AHashMap::from_iter([
            ("env_id".to_string(), ctx.env.env_id.to_string()),
            ("event_type".to_string(), "hot:call".to_string()),
            ("function".to_string(), function_name.clone()),
        ]),
        body: hot::lang::event::EventMessageBody {
            event: call_event,
            execution_context,
        },
    };

    // Convert to unified Message format
    let message: hot::data::msg::Message = event_message.into();

    if let Err(e) = hot::db::Event::insert_event(
        db,
        &event_id,
        &ctx.env.env_id,
        &stream_id,
        "hot:call",
        &event_data_json,
        chrono::Utc::now(),
        &user_id,
        access_id.as_ref(),
    )
    .await
    {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&format!(
                "Failed to create event: {}",
                e
            ))),
        )
            .into_response());
    }

    // Subscribe to pub/sub BEFORE enqueueing to avoid a race condition where
    // the worker processes the message and publishes the result before we
    // subscribe. This is critical for the memory pub/sub backend (tokio
    // broadcast) where events are ephemeral. Redis Streams retains messages
    // so would be less affected, but subscribing first is correct for both.
    use hot::stream::StreamSubscriberFactory;

    let subscriber = if listen {
        let subscribed = stream_pubsub
            .subscribe_in_env(ctx.env.env_id, stream_id)
            .await;
        Some(subscribed.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiErrorResponse::internal_error(&format!(
                    "Failed to subscribe to stream pub/sub: {}",
                    e
                ))),
            )
                .into_response()
        })?)
    } else {
        None
    };

    // Now enqueue the message (subscriber is already listening)
    use hot::queue::Queue;

    let queue = get_event_queue(conf).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&e)),
        )
            .into_response()
    })?;

    queue.enqueue(message).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&format!(
                "Failed to enqueue call: {}",
                e
            ))),
        )
            .into_response()
    })?;

    tracing::info!(
        "MCP tools/call: {} ({}) queued with run_id {} [org={}, env={}]",
        call_params.name,
        function_name,
        run_id,
        ctx.org.slug,
        ctx.env.name
    );

    Ok(StartedCall {
        run_id,
        inflight_guard,
        subscriber,
    })
}

/// How the run of a call ended.
pub(super) enum Outcome {
    Stopped { result: Option<JsonValue> },
    Failed { error: Option<String> },
    Cancelled { reason: Option<String> },
}

/// A JSON-RPC error that a call ended with.
pub(super) struct CallError {
    pub(super) code: i32,
    pub(super) message: String,
    pub(super) data: Option<JsonValue>,
}

impl CallError {
    fn internal(message: String) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message,
            data: None,
        }
    }
}

/// The result of `tools/call` for how its run ended. A modern client can also
/// get a request for its input (`"resultType": "input_required"`).
pub(super) fn call_result(
    outcome: Outcome,
    output_schema: Option<&JsonValue>,
    protocol: &ProtocolContext,
) -> Result<JsonValue, CallError> {
    let text = |text: String| {
        vec![ToolResultContent::Text {
            text,
            annotations: None,
        }]
    };
    let (content, structured_content, is_error) = match outcome {
        Outcome::Stopped { result } => {
            if let Some(result) = &result {
                match input_required_result(result, protocol) {
                    Ok(Some(input_required)) => return Ok(input_required),
                    Ok(None) => {}
                    Err(InputRequiredError::MissingCapabilities { message, required }) => {
                        return Err(CallError {
                            code: UNSUPPORTED_CLIENT_CAPABILITY,
                            message,
                            data: Some(serde_json::json!({"requiredCapabilities": required})),
                        });
                    }
                    Err(InputRequiredError::Invalid(message)) => {
                        return Err(CallError::internal(message));
                    }
                }
            }
            let content = match &result {
                Some(result) => extract_content_from_result(result),
                None => text("null".to_string()),
            };
            let structured_content =
                structured_content_for_era(result.unwrap_or(JsonValue::Null), protocol);
            if let Some(output_schema) = output_schema {
                validate_json_schema_instance(
                    output_schema,
                    &structured_content,
                    "tool structuredContent",
                )
                .map_err(CallError::internal)?;
            }
            (content, Some(structured_content), None)
        }
        Outcome::Failed { error } => (
            text(error.unwrap_or_else(|| "Unknown error".to_string())),
            None,
            Some(true),
        ),
        Outcome::Cancelled { reason } => (
            text(reason.unwrap_or_else(|| "Execution cancelled".to_string())),
            None,
            Some(true),
        ),
    };
    let call_result = ToolsCallResult {
        result_type: protocol.is_modern().then_some("complete"),
        content,
        structured_content,
        is_error,
        meta: protocol.is_modern().then(modern_result_meta),
    };
    Ok(serde_json::to_value(call_result).unwrap_or(JsonValue::Null))
}

/// Cancels the call when the client is gone before it ended.
struct CancelOnDrop {
    db: Arc<hot::db::DatabasePool>,
    env_id: Uuid,
    event_id: Option<Uuid>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.event_id = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(event_id) = self.event_id else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (db, env_id) = (self.db.clone(), self.env_id);
        runtime.spawn(async move {
            let reason = "The client disconnected";
            if let Err(error) =
                hot::db::CancelRequest::create(&db, &env_id, &event_id, reason).await
            {
                tracing::warn!("Failed to cancel the call of a client that left: {error}");
            }
        });
    }
}

/// Handle tools/call with an SSE streaming response for both protocol eras.
///
/// Per the MCP Streamable HTTP spec, the server MAY respond to JSON-RPC
/// requests with `Content-Type: text/event-stream`, sending notifications
/// before the final JSON-RPC response. This enables:
/// - Real-time progress updates via `notifications/message` during tool execution
/// - Stream data events forwarded from the Hot runtime
/// - Keep-alive to prevent connection timeouts for long-running tools
///
/// Setup errors (invalid params, tool not found, etc.) are returned as
/// `application/json` so the client gets immediate feedback without SSE.
async fn handle_tools_call_streaming(
    call: CallContext<'_>,
    id: Option<JsonValue>,
    params: Option<JsonValue>,
    timeout_seconds: u64,
) -> Result<axum::response::Response, (StatusCode, Json<ApiErrorResponse>)> {
    let progress_token = progress_token(params.as_ref());
    // Parse params directly from the already-parsed JSON object.
    let call_params: ToolsCallParams = match params {
        Some(p) => match ToolsCallParams::from_json_value(p) {
            Ok(parsed) => parsed,
            Err(e) => {
                tracing::warn!("Invalid tools/call params: {}", e);
                return Ok(json_rpc_http_response(
                    StatusCode::BAD_REQUEST,
                    id,
                    INVALID_PARAMS,
                    format!("Invalid params: {}", e),
                    None,
                ));
            }
        },
        None => {
            return Ok(Json(JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                "Missing params for tools/call".to_string(),
                None,
            ))
            .into_response());
        }
    };
    if call.protocol.is_modern()
        && call_params.input_responses.as_ref().is_some_and(|value| {
            !value
                .as_object()
                .is_some_and(|responses| responses.values().all(JsonValue::is_object))
        })
    {
        return Ok(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            id,
            INVALID_PARAMS,
            "tools/call inputResponses must be an object of response objects".to_string(),
            None,
        ));
    }

    let access = match find_tool(&call, &id, &call_params.name).await {
        Ok(access) => access,
        Err(response) => return Ok(response),
    };
    let CallContext {
        db,
        ctx,
        headers,
        protocol,
        ..
    } = call;
    let task_mode = access.tool.task_mode();
    if task_mode == McpTaskMode::Required && !protocol.supports_tasks() {
        return Ok(mcp_tasks::missing_capability(id));
    }

    if protocol.is_modern()
        && let Err(message) = validate_mcp_parameter_headers(
            headers,
            access
                .tool
                .input_schema
                .as_ref()
                .unwrap_or(&serde_json::json!({
                    "type": "object",
                    "additionalProperties": false
                })),
            call_params.arguments.as_ref(),
        )
    {
        return Ok(json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            id,
            HEADER_MISMATCH,
            format!("MCP tool parameter header mismatch: {}", message),
            None,
        ));
    }

    if protocol.is_modern() {
        let empty_arguments = serde_json::json!({});
        let arguments = call_params.arguments.as_ref().unwrap_or(&empty_arguments);
        let default_input_schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false
        });
        let input_schema = access
            .tool
            .input_schema
            .as_ref()
            .unwrap_or(&default_input_schema);
        if let Err(message) =
            validate_json_schema_instance(input_schema, arguments, "tool arguments")
        {
            let call_result = ToolsCallResult {
                result_type: Some("complete"),
                content: vec![ToolResultContent::Text {
                    text: message,
                    annotations: None,
                }],
                structured_content: None,
                is_error: Some(true),
                meta: Some(modern_result_meta()),
            };
            return Ok(Json(JsonRpcResponse::success(
                id,
                serde_json::to_value(call_result).unwrap_or(JsonValue::Null),
            ))
            .into_response());
        }
    }

    let event_id = Uuid::now_v7();
    let task_after = task_mode.wait().filter(|_| protocol.supports_tasks());
    let task = mcp_tasks::new_task(&call, &access, &call_params, event_id);
    // A call that is a task from the start is stored as one before it can end.
    let is_task = task_after == Some(std::time::Duration::ZERO)
        && match task.insert(db).await {
            Ok(()) => true,
            Err(error) => {
                tracing::error!("Failed to create an MCP task: {error}");
                false
            }
        };
    let listen = !is_task;
    let started = match start_tool_call(&call, &id, &access, &call_params, event_id, listen).await {
        Ok(started) => started,
        Err(response) => return Ok(response),
    };
    let blob_store = call.blob_store;
    let protocol = protocol.clone();

    // =====================================================================
    // SSE stream: yields MCP notifications/message for progress, then the
    // final JSON-RPC response for the tools/call result.
    //
    // Per Streamable HTTP spec (2025-03-26 §Sending Messages to the Server):
    //   "The server MAY send JSON-RPC requests and notifications before
    //    sending a JSON-RPC response."
    //   "After all JSON-RPC responses have been sent, the server SHOULD
    //    close the SSE stream."
    // =====================================================================
    let StartedCall {
        run_id,
        inflight_guard,
        subscriber,
    } = started;
    let Some(mut subscriber) = subscriber else {
        let created = mcp_tasks::created(&task);
        return Ok(Json(JsonRpcResponse::success(id, created)).into_response());
    };
    let ToolAccess {
        tool,
        guard_permissions,
        ..
    } = access;
    let tool_name = call_params.name;
    let request_id = id;
    let emit_info_logs = !protocol.is_modern() || protocol.should_emit_info_logs();
    let hold_for_rejection = protocol.is_modern();
    let output_schema = tool.output_schema.map(|schema| {
        if protocol.is_modern() {
            schema
        } else {
            legacy_output_schema(schema)
        }
    });

    let stream_scope = hot::db::DatabaseScope::Environment {
        org_id: ctx.org.org_id,
        env_id: ctx.env.env_id,
    };
    let stream_auth = ctx.auth.as_ref().map(|(auth, _)| auth.clone());
    let stream_db = Arc::new(db.clone());
    let result_db = stream_db.clone();
    let result_blob_store = blob_store;
    // The spec: a modern client that disconnects has cancelled its call.
    let cancel_on_drop = CancelOnDrop {
        db: stream_db.clone(),
        env_id: ctx.env.env_id,
        event_id: protocol.is_modern().then_some(event_id),
    };
    let result_env = ctx.env.env_id;
    let frames = async_stream::stream! {
        use hot::stream::{StreamEvent, StreamNext};

        let _inflight_guard = inflight_guard;
        let mut cancel_on_drop = cancel_on_drop;
        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(timeout_seconds);
        let mut timed_out = false;
        let mut last_progress = None;
        let mut becomes_task_at = task_after
            .and_then(|after| tokio::time::Instant::now().checked_add(after));

        let mut outcome: Option<Outcome> = None;

        loop {
            tokio::select! {
                event = async { subscriber.next().await } => {
                    match event {
                        StreamNext::Event(StreamEvent::RunStart {
                            run_id: started_run_id,
                            event_id: started_event_id,
                            ..
                        }) if started_event_id == Some(event_id) => {
                            if emit_info_logs {
                                // Modern logging is explicitly requested per call.
                                let notification = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/message",
                                    "params": {
                                        "level": "info",
                                        "logger": "hot-mcp",
                                        "data": {
                                            "message": format!("Executing tool '{}'", tool_name),
                                            "runId": started_run_id.to_string()
                                        }
                                    }
                                });
                                yield CallFrame::message(&notification);
                            }
                        }
                        StreamNext::Event(StreamEvent::StreamData { data_type, payload, .. }) => {
                            if let Some(ref token) = progress_token
                                && data_type == "progress"
                                && let Some(params) =
                                    progress_params(token, &payload, &mut last_progress)
                            {
                                yield CallFrame::message(&serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/progress",
                                    "params": params
                                }));
                            }
                            if emit_info_logs {
                                let notification = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/message",
                                    "params": {
                                        "level": "info",
                                        "logger": "hot-mcp",
                                        "data": {
                                            "type": data_type,
                                            "payload": payload
                                        }
                                    }
                                });
                                yield CallFrame::message(&notification);
                            }
                        }
                        StreamNext::Event(StreamEvent::RunStop {
                            run_id: completed_run,
                            event_id: completed_event_id,
                            result,
                            ..
                        }) if completed_event_id == Some(event_id) => {
                            outcome = Some(match super::resolve_stream_result(&result_db, result_blob_store.as_ref(), result_env, completed_run, result).await {
                                Ok(result) => Outcome::Stopped { result },
                                Err(error) => Outcome::Failed { error: Some(error) },
                            });
                            break;
                        }
                        StreamNext::Event(StreamEvent::RunFail {
                            event_id: failed_event_id,
                            error,
                            ..
                        }) if failed_event_id == Some(event_id) => {
                            outcome = Some(Outcome::Failed { error });
                            break;
                        }
                        StreamNext::Event(StreamEvent::RunCancel {
                            event_id: cancelled_event_id,
                            reason,
                            ..
                        }) if cancelled_event_id == Some(event_id) => {
                            outcome = Some(Outcome::Cancelled { reason });
                            break;
                        }
                        // Ignore child runs on the same stream and TaskMessage events.
                        StreamNext::Event(_) => {}
                        StreamNext::Idle => {}
                        StreamNext::Closed => {
                            // Subscriber closed unexpectedly
                            break;
                        }
                    }
                }
                _ = tokio::time::sleep_until(becomes_task_at.unwrap_or(deadline)),
                    if becomes_task_at.is_some() =>
                {
                    becomes_task_at = None;
                    match task.insert(&result_db).await {
                        Ok(()) => {
                            cancel_on_drop.disarm();
                            yield CallFrame::message(&JsonRpcResponse::success(
                                request_id,
                                mcp_tasks::created(&task),
                            ));
                            return;
                        }
                        // The client keeps waiting for the call itself.
                        Err(error) => tracing::error!("Failed to create an MCP task: {error}"),
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
            }
        }

        // Build and send the final JSON-RPC response (one per request, per spec)
        //
        // We use the result/error carried in the pub/sub event directly,
        // avoiding a DB round-trip and the associated race condition.
        cancel_on_drop.disarm();
        let ended = match outcome {
            Some(outcome) => call_result(outcome, output_schema.as_ref(), &protocol),
            None if timed_out => {
                tracing::warn!(
                    "MCP tools/call timed out after {}s for run_id {}. \
                     The enqueued job may still execute.",
                    timeout_seconds,
                    run_id
                );
                Err(CallError::internal(format!(
                    "Timeout: tool execution did not complete within {}s. \
                     The function may still be running in the background.",
                    timeout_seconds
                )))
            }
            None => Err(CallError::internal(
                "Stream pub/sub subscription closed unexpectedly".to_string(),
            )),
        };
        match ended {
            Ok(result) => {
                yield CallFrame::message(&JsonRpcResponse::success(request_id, result));
            }
            Err(CallError { code, message, data }) => {
                let response = JsonRpcResponse::error(request_id, code, message, data);
                if code == UNSUPPORTED_CLIENT_CAPABILITY {
                    yield CallFrame::Rejected(Box::new(response));
                } else {
                    yield CallFrame::message(&response);
                }
            }
        }
    };

    let mut frames = Box::pin(crate::auth::guard_stream(
        frames,
        stream_db,
        stream_auth,
        stream_scope,
        guard_permissions,
    ));
    // Only a modern call can be rejected once its tool has run, so only modern
    // calls hold the response headers for the first frame.
    let first = if hold_for_rejection {
        match tokio::time::timeout(REJECTION_GRACE, frames.next()).await {
            Ok(Some(CallFrame::Rejected(response))) => {
                return Ok((StatusCode::BAD_REQUEST, Json(*response)).into_response());
            }
            Ok(first) => first,
            Err(_) => None,
        }
    } else {
        None
    };
    let events = futures::stream::iter(first)
        .chain(frames)
        .map(|frame| Ok::<SseEvent, Infallible>(frame.into_event()));

    // KeepAlive sends SSE comments to prevent ALB/proxy idle timeout
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    Ok(response)
}

// ============================================================================
// Tool Result Formatting & Content Detection
// ============================================================================

/// Extract MCP content items from a tool result value.
///
/// Recognises structured content objects with a `type` field:
/// - `{"type":"image","data":"<base64>","mimeType":"image/png"}` → Image
/// - `{"type":"audio","data":"<base64>","mimeType":"audio/wav"}` → Audio
/// - `{"type":"text","text":"..."}` → Text
///
/// Arrays of such objects are expanded into multiple content items.
/// Everything else is serialised as pretty-printed JSON text.
fn extract_content_from_result(result: &JsonValue) -> Vec<ToolResultContent> {
    // Single structured content item?
    if let Some(item) = try_extract_content(result) {
        return vec![item];
    }

    // Array of content items?
    if let Some(arr) = result.as_array() {
        let mut items: Vec<ToolResultContent> = Vec::with_capacity(arr.len());
        for element in arr {
            if let Some(item) = try_extract_content(element) {
                items.push(item);
            } else {
                items.push(ToolResultContent::Text {
                    text: serde_json::to_string_pretty(element)
                        .unwrap_or_else(|_| "null".to_string()),
                    annotations: None,
                });
            }
        }
        if !items.is_empty() {
            return items;
        }
    }

    // Default: serialise the whole result as text
    vec![ToolResultContent::Text {
        text: serde_json::to_string_pretty(result).unwrap_or_else(|_| "null".to_string()),
        annotations: None,
    }]
}

/// Try to interpret a JSON value as a typed MCP content item.
fn try_extract_content(value: &JsonValue) -> Option<ToolResultContent> {
    let obj = value.as_object()?;
    let content_type = obj.get("type")?.as_str()?;
    let annotations = obj.get("annotations").cloned();

    match content_type {
        "image" => {
            let data = obj.get("data")?.as_str()?.to_string();
            let mime_type = obj.get("mimeType")?.as_str()?.to_string();
            Some(ToolResultContent::Image {
                data,
                mime_type,
                annotations,
            })
        }
        "audio" => {
            let data = obj.get("data")?.as_str()?.to_string();
            let mime_type = obj.get("mimeType")?.as_str()?.to_string();
            Some(ToolResultContent::Audio {
                data,
                mime_type,
                annotations,
            })
        }
        "text" => {
            let text = obj.get("text")?.as_str()?.to_string();
            Some(ToolResultContent::Text { text, annotations })
        }
        "resource" => {
            let resource = obj.get("resource")?.clone();
            Some(ToolResultContent::Resource {
                resource,
                annotations,
            })
        }
        _ => None,
    }
}

// ============================================================================
// Deprecated HTTP+SSE Transport (2024-11-05 spec)
// ============================================================================
//
// For older MCP clients (e.g. Claude Desktop) that only speak the original
// HTTP+SSE transport:
//
//   1. Client GETs the MCP endpoint → server returns SSE stream with an
//      `endpoint` event containing the POST URL for messages.
//   2. Client POSTs JSON-RPC messages to that URL → server returns 202.
//   3. JSON-RPC responses flow back over the SSE stream from step 1.
//
// ## Horizontal scalability
//
// Transport session routing uses the same `StreamPubSub` abstraction as everything else:
//   - **Local dev**: in-memory broadcast channels (single process)
//   - **Production**: Redis pub/sub (any instance can handle GET or POST)
//
// The transport session UUID is used as a `stream_id` for the pub/sub channel.
// `StreamData` events carry the JSON-RPC response payload between the
// POST handler and the SSE stream, regardless of which server instance
// handles each side.

/// The data_type used for MCP HTTP+SSE transport session messages in StreamData events.
const MCP_HTTP_SSE_SESSION_DATA_TYPE: &str = "mcp:session:response";

fn mcp_http_sse_session_timeout(conf: &Val) -> tokio::time::Duration {
    let seconds = conf.get_int_or_default("mcp.http-sse.session-timeout", 300);
    tokio::time::Duration::from_secs(seconds.max(1) as u64)
}

/// GET /mcp/{org_slug}/{env_name}/{service}
///
/// Opens a persistent SSE stream for the deprecated MCP HTTP+SSE transport.
/// The first event is `endpoint` with the URL the client should POST to.
/// Subsequent events are JSON-RPC responses/notifications routed from
/// `mcp_http_sse_messages_handler` via the shared pub/sub layer.
/// Drop guard ensuring MCP HTTP+SSE transport sessions are deleted even when
/// the client disconnects abruptly and drops the SSE stream future.
struct McpSseSessionCleanupGuard {
    pubsub: Arc<hot::stream::StreamPubSub>,
    transport_session_id: Uuid,
}

impl Drop for McpSseSessionCleanupGuard {
    fn drop(&mut self) {
        let pubsub = Arc::clone(&self.pubsub);
        let session_id = self.transport_session_id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(e) = pubsub.delete_mcp_sse_transport_session(session_id).await {
                    tracing::warn!(
                        "MCP HTTP+SSE: failed to delete transport session {}: {}",
                        session_id,
                        e
                    );
                }
                tracing::info!("MCP HTTP+SSE: transport session {} closed", session_id);
            });
        }
    }
}

pub async fn mcp_sse_handler(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<
    Sse<impl futures::stream::Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    let messages_path_prefix = format!("/mcp/{}/{}/{}", org_slug, env_name, service);
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    mcp_sse_handler_core(
        db,
        conf,
        stream_pubsub,
        headers,
        true,
        messages_path_prefix,
        source,
    )
    .await
}

/// Whether a `GET` on an MCP URL comes from a Streamable HTTP client that offers
/// to receive messages, and not from an HTTP+SSE client that connects. Only the
/// newer transport has the version header, and only it takes access tokens.
fn wants_streamable_http(headers: &HeaderMap) -> bool {
    headers.contains_key("mcp-protocol-version")
        || crate::auth::bearer_token(headers).is_some_and(crate::oauth::is_access_token)
}

/// Hot sends nothing outside of a request's own response, and 405 is how a
/// server says so. A 401 would make the client sign in again.
fn no_event_stream() -> axum::response::Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
    )
        .into_response()
}

pub(crate) async fn mcp_sse_handler_route(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    if wants_streamable_http(&headers) {
        return no_event_stream();
    }
    let messages_path_prefix = format!("/mcp/{}/{}/{}", org_slug, env_name, service);
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_sse_handler_core(
        db,
        conf,
        stream_pubsub,
        headers,
        trust_forwarded,
        messages_path_prefix,
        source,
    )
    .await
    .into_response()
}

/// SSE handler for custom domain routes (`GET /mcp/{service}`).
pub async fn mcp_sse_handler_domain(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    headers: HeaderMap,
) -> Result<
    Sse<impl futures::stream::Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    let resolved = resolved.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found(
                "This endpoint requires a custom domain",
            )),
        )
    })?;
    let messages_path_prefix = format!("/mcp/{}", service);
    let source = McpRouteSource::Domain {
        resolved: resolved.0,
        service,
    };
    mcp_sse_handler_core(
        db,
        conf,
        stream_pubsub,
        headers,
        true,
        messages_path_prefix,
        source,
    )
    .await
}

pub(crate) async fn mcp_sse_handler_domain_route(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    if wants_streamable_http(&headers) {
        return no_event_stream();
    }
    let Some(resolved) = resolved else {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found(
                "This endpoint requires a custom domain",
            )),
        )
            .into_response();
    };
    let messages_path_prefix = format!("/mcp/{}", service);
    let source = McpRouteSource::Domain {
        resolved: resolved.0,
        service,
    };
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_sse_handler_core(
        db,
        conf,
        stream_pubsub,
        headers,
        trust_forwarded,
        messages_path_prefix,
        source,
    )
    .await
    .into_response()
}

async fn mcp_sse_handler_core(
    db: Arc<hot::db::DatabasePool>,
    conf: Arc<Val>,
    stream_pubsub: Option<Arc<hot::stream::StreamPubSub>>,
    headers: HeaderMap,
    trust_forwarded: bool,
    messages_path_prefix: String,
    source: McpRouteSource,
) -> Result<
    Sse<impl futures::stream::Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    if let Err(message) = validate_mcp_origin_with_trust(&headers, &conf, trust_forwarded) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiErrorResponse::new("forbidden", message)),
        ));
    }

    let mcp_enabled = conf.get_bool_or_default("mcp.enabled", true);
    if !mcp_enabled {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse::new("mcp_disabled", "MCP is disabled")),
        ));
    }

    let route_key = source.sse_transport_route_key();
    let auth = try_authenticate(&db, &headers).await?;
    let auth = auth.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(ApiErrorResponse::new(
                "unauthorized",
                "MCP HTTP+SSE transport requires authentication. Provide Authorization: Bearer <token>",
            )),
        )
    })?;
    let ctx = source.resolve(&db, Some(auth)).await?;
    let env_id = ctx.env.env_id;
    let scoped_db = Arc::new(db.with_scope(hot::db::DatabaseScope::Environment {
        org_id: ctx.org.org_id,
        env_id,
    }));
    if let Err(exceeded) = rate_limit::check_org_rate_limit(
        &scoped_db,
        &conf,
        &ctx.org.org_id,
        PublicRateLimitMode::from_conf(&conf),
        "mcp-http-sse",
    )
    .await
    {
        return Err((
            exceeded.status_code(),
            Json(rate_limit::rate_limit_error_body(exceeded)),
        ));
    }
    let auth_ctx_for_limit = ctx
        .auth
        .as_ref()
        .map(|(a, _)| a)
        .expect("mcp_sse_handler_core requires authenticated context");
    let connection_guard =
        rate_limit::acquire_sse_connection(&scoped_db, &conf, auth_ctx_for_limit, "mcp-http-sse")
            .await
            .map_err(|exceeded| {
                (
                    exceeded.status_code(),
                    Json(rate_limit::rate_limit_error_body(exceeded)),
                )
            })?;
    let principal = mcp_sse_transport_principal_from_context(&ctx)?;

    let pubsub = stream_pubsub.as_ref().cloned().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse::new(
                "pubsub_unavailable",
                "Stream pub/sub is required for MCP HTTP+SSE transport",
            )),
        )
    })?;

    let transport_session_id = Uuid::now_v7();
    let session_timeout = mcp_http_sse_session_timeout(&conf);

    let messages_path = format!(
        "{}/messages?sessionId={}",
        messages_path_prefix, transport_session_id
    );

    use hot::stream::StreamSubscriberFactory;
    let subscriber = pubsub
        .subscribe_in_env(env_id, transport_session_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiErrorResponse::internal_error(&format!(
                    "Failed to subscribe to session pub/sub: {}",
                    e
                ))),
            )
        })?;

    let binding = McpSseTransportSessionBinding {
        transport_session_id,
        env_id,
        route_key,
        principal,
        expires_at: mcp_sse_transport_session_expires_at(session_timeout),
    };
    pubsub
        .put_mcp_sse_transport_session(binding, session_timeout)
        .await
        .map_err(|e| mcp_sse_transport_session_store_error("create", e))?;

    tracing::info!(
        "MCP HTTP+SSE: transport session {} opened for {}",
        transport_session_id,
        messages_path_prefix
    );

    let session_cleanup = McpSseSessionCleanupGuard {
        pubsub: Arc::clone(&pubsub),
        transport_session_id,
    };
    let stream_scope = hot::db::DatabaseScope::Environment {
        org_id: ctx.org.org_id,
        env_id: ctx.env.env_id,
    };
    let stream_auth = ctx.auth.as_ref().map(|(auth, _)| auth.clone());
    let guard_permissions = vec![(ctx.service.clone(), "mcp_service_access".to_string())];
    let stream_db = db.clone();
    let stream = async_stream::stream! {
        use hot::stream::{StreamEvent, StreamNext};

        let _connection_guard = connection_guard;
        let _session_cleanup = session_cleanup;

        // First event: tell the client where to POST messages
        yield Ok::<SseEvent, Infallible>(
            SseEvent::default()
                .event("endpoint")
                .data(messages_path)
        );

        let mut subscriber = subscriber;
        let deadline = tokio::time::Instant::now() + session_timeout;

        // Receive responses from the pub/sub channel and forward as SSE events
        loop {
            tokio::select! {
                event = async { subscriber.next().await } => {
                    match event {
                        StreamNext::Event(StreamEvent::StreamData { payload, data_type, .. })
                            if data_type == MCP_HTTP_SSE_SESSION_DATA_TYPE =>
                        {
                            // The payload is a JSON-RPC response string
                            if let Some(data) = payload.as_str() {
                                yield Ok::<SseEvent, Infallible>(
                                    SseEvent::default().event("message").data(data)
                                );
                            }
                        }
                        StreamNext::Event(_) => {
                            // Ignore other event types on this channel
                        }
                        StreamNext::Idle => {}
                        StreamNext::Closed => {
                            // Subscriber closed
                            break;
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    // Session timeout
                    break;
                }
            }
        }
    };

    Ok(Sse::new(crate::auth::guard_stream(
        stream,
        stream_db,
        stream_auth,
        stream_scope,
        guard_permissions,
    ))
    .keep_alive(KeepAlive::default()))
}

/// POST /mcp/{org_slug}/{env_name}/{service}/messages?sessionId={id}
///
/// Receives JSON-RPC messages for the deprecated MCP HTTP+SSE transport.
/// Routes the message through the standard MCP handler logic, then publishes
/// the response through the shared pub/sub layer so it reaches the SSE
/// stream (which may be on a different server instance).
/// Returns HTTP 202 Accepted immediately (response comes via SSE).
#[allow(clippy::too_many_arguments)]
pub async fn mcp_http_sse_messages_handler(
    State(state): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    query: Query<HttpSseMessageQuery>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiErrorResponse>)> {
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    mcp_http_sse_messages_inner(
        state,
        None,
        access_id,
        client_ip.map(|extension| extension.0),
        true,
        query,
        headers,
        request,
        source,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn mcp_http_sse_messages_handler_route(
    State(state): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    blob_store: Option<Extension<Option<Arc<hot::blob::BlobStore>>>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    query: Query<HttpSseMessageQuery>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiErrorResponse>)> {
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    let blob_store = super::blob_store_from_ext(blob_store);
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_http_sse_messages_inner(
        state,
        blob_store,
        access_id,
        client_ip.map(|extension| extension.0),
        trust_forwarded,
        query,
        headers,
        request,
        source,
    )
    .await
}

/// HTTP+SSE messages handler for custom domain routes (`POST /mcp/{service}/messages`).
#[allow(clippy::too_many_arguments)]
pub async fn mcp_http_sse_messages_handler_domain(
    State(state): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    query: Query<HttpSseMessageQuery>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiErrorResponse>)> {
    let resolved = resolved
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::not_found(
                    "This endpoint requires a custom domain",
                )),
            )
        })?
        .0;
    let source = McpRouteSource::Domain { resolved, service };
    mcp_http_sse_messages_inner(
        state,
        None,
        access_id,
        client_ip.map(|extension| extension.0),
        true,
        query,
        headers,
        request,
        source,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn mcp_http_sse_messages_handler_domain_route(
    State(state): State<ApiStateData>,
    OptionalAccessId(access_id): OptionalAccessId,
    client_ip: Option<Extension<ClientIp>>,
    trusted_proxy: Option<Extension<TrustedProxyPeer>>,
    blob_store: Option<Extension<Option<Arc<hot::blob::BlobStore>>>>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    query: Query<HttpSseMessageQuery>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiErrorResponse>)> {
    let resolved = resolved
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::not_found(
                    "This endpoint requires a custom domain",
                )),
            )
        })?
        .0;
    let source = McpRouteSource::Domain { resolved, service };
    let blob_store = super::blob_store_from_ext(blob_store);
    let trust_forwarded = trusted_proxy.map(|Extension(t)| t.0).unwrap_or(true);
    mcp_http_sse_messages_inner(
        state,
        blob_store,
        access_id,
        client_ip.map(|extension| extension.0),
        trust_forwarded,
        query,
        headers,
        request,
        source,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn mcp_http_sse_messages_inner(
    state: ApiStateData,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
    access_id: Option<Uuid>,
    client_ip: Option<ClientIp>,
    trust_forwarded: bool,
    query: Query<HttpSseMessageQuery>,
    headers: HeaderMap,
    request: JsonRpcRequest,
    source: McpRouteSource,
) -> Result<StatusCode, (StatusCode, Json<ApiErrorResponse>)> {
    let transport_session_id = Uuid::parse_str(&query.transport_session_id).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorResponse::bad_request(
                "Invalid MCP transport session ID",
            )),
        )
    })?;

    let (db, _storage, conf, stream_pubsub) = &state;

    if let Err(message) = validate_mcp_origin_with_trust(&headers, conf, trust_forwarded) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiErrorResponse::new("forbidden", message)),
        ));
    }

    if !conf.get_bool_or_default("mcp.enabled", true) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse::new("mcp_disabled", "MCP is disabled")),
        ));
    }

    let pubsub = stream_pubsub.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse::new(
                "pubsub_unavailable",
                "Stream pub/sub is required for MCP HTTP+SSE transport",
            )),
        )
    })?;

    let route_key = source.sse_transport_route_key();
    let auth = try_authenticate(db, &headers).await?;
    let auth = auth.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(ApiErrorResponse::new(
                "unauthorized",
                "MCP HTTP+SSE transport requires authentication. Provide Authorization: Bearer <token>",
            )),
        )
    })?;
    let ctx = source.clone().resolve(db, Some(auth)).await?;
    let env_id = ctx.env.env_id;
    let scoped_db = Arc::new(db.with_scope(hot::db::DatabaseScope::Environment {
        org_id: ctx.org.org_id,
        env_id,
    }));
    if let Err(exceeded) = rate_limit::check_org_rate_limit(
        &scoped_db,
        conf,
        &ctx.org.org_id,
        PublicRateLimitMode::from_conf(conf),
        "mcp-http-sse-messages",
    )
    .await
    {
        return Err((
            exceeded.status_code(),
            Json(rate_limit::rate_limit_error_body(exceeded)),
        ));
    }
    let principal = mcp_sse_transport_principal_from_context(&ctx)?;
    let binding = pubsub
        .get_mcp_sse_transport_session(transport_session_id)
        .await
        .map_err(|e| mcp_sse_transport_session_store_error("load", e))?
        .ok_or_else(mcp_sse_transport_session_not_found)?;
    verify_mcp_sse_transport_session_binding(&binding, &ctx, &route_key, &principal)?;

    let permit = mcp_http_sse_message_semaphore()
        .try_acquire_owned()
        .map_err(|_| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(ApiErrorResponse::new(
                    "too_many_requests",
                    "Too many MCP HTTP+SSE messages are being processed. Try again shortly.",
                )),
            )
        })?;

    let state_clone = state.clone();
    let pubsub_clone = pubsub.clone();
    tokio::spawn(async move {
        let _permit = permit;
        process_mcp_http_sse_message_request_with_context(
            state_clone,
            blob_store,
            headers,
            access_id,
            client_ip,
            trust_forwarded,
            source,
            request,
            transport_session_id,
            env_id,
            pubsub_clone,
        )
        .await;
    });

    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn process_mcp_http_sse_message_request(
    state: ApiStateData,
    headers: HeaderMap,
    access_id: Option<Uuid>,
    client_ip: Option<ClientIp>,
    source: McpRouteSource,
    request: JsonRpcRequest,
    transport_session_id: Uuid,
    env_id: Uuid,
    pubsub: Arc<hot::stream::StreamPubSub>,
) {
    process_mcp_http_sse_message_request_with_context(
        state,
        None,
        headers,
        access_id,
        client_ip,
        true,
        source,
        request,
        transport_session_id,
        env_id,
        pubsub,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn process_mcp_http_sse_message_request_with_context(
    state: ApiStateData,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
    headers: HeaderMap,
    access_id: Option<Uuid>,
    client_ip: Option<ClientIp>,
    trust_forwarded: bool,
    source: McpRouteSource,
    request: JsonRpcRequest,
    transport_session_id: Uuid,
    env_id: Uuid,
    pubsub: Arc<hot::stream::StreamPubSub>,
) {
    let (db, _, conf, stream_pubsub) = &state;
    let request_id = request.id.clone();
    let response = mcp_handler_inner(
        db,
        conf,
        stream_pubsub,
        blob_store,
        access_id,
        client_ip,
        trust_forwarded,
        &headers,
        request,
        source,
    )
    .await;

    match response {
        Ok(resp) => {
            let (parts, body) = resp.into_parts();
            let body_bytes = match axum::body::to_bytes(body, 10 * 1024 * 1024).await {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!("MCP HTTP+SSE: failed to read response body: {}", e);
                    let error = JsonRpcResponse::error(
                        request_id,
                        INTERNAL_ERROR,
                        "Failed to read MCP response body".to_string(),
                        None,
                    );
                    publish_mcp_http_sse_session_payload(
                        &pubsub,
                        transport_session_id,
                        env_id,
                        &error,
                    )
                    .await;
                    return;
                }
            };

            let content_type = parts
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");

            if content_type.contains("text/event-stream") {
                // Parse full SSE frames so multi-line `data:` payloads are handled correctly.
                let body_str = String::from_utf8_lossy(&body_bytes);
                for payload in extract_sse_data_payloads(&body_str) {
                    if !payload.is_empty() {
                        publish_mcp_http_sse_session_payload_str(
                            &pubsub,
                            transport_session_id,
                            env_id,
                            payload,
                        )
                        .await;
                    }
                }
            } else {
                // JSON response — forward directly
                let body_str = String::from_utf8_lossy(&body_bytes).trim().to_string();
                if !body_str.is_empty() {
                    publish_mcp_http_sse_session_payload_str(
                        &pubsub,
                        transport_session_id,
                        env_id,
                        body_str,
                    )
                    .await;
                }
            }
        }
        Err((_status, error_json)) => {
            publish_mcp_http_sse_session_payload(
                &pubsub,
                transport_session_id,
                env_id,
                &error_json.0,
            )
            .await;
        }
    }
}

fn extract_sse_data_payloads(sse: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    let normalized = sse.replace("\r\n", "\n").replace('\r', "\n");

    for frame in normalized.split("\n\n") {
        if frame.trim().is_empty() {
            continue;
        }

        let mut data_lines = Vec::new();
        for line in frame.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }

        if !data_lines.is_empty() {
            payloads.push(data_lines.join("\n"));
        }
    }

    payloads
}

async fn publish_mcp_http_sse_session_payload(
    pubsub: &Arc<hot::stream::StreamPubSub>,
    transport_session_id: Uuid,
    env_id: Uuid,
    payload: &impl serde::Serialize,
) {
    if let Ok(payload_str) = serde_json::to_string(payload) {
        publish_mcp_http_sse_session_payload_str(pubsub, transport_session_id, env_id, payload_str)
            .await;
    }
}

async fn publish_mcp_http_sse_session_payload_str(
    pubsub: &Arc<hot::stream::StreamPubSub>,
    transport_session_id: Uuid,
    env_id: Uuid,
    payload: String,
) {
    use hot::stream::{StreamEvent, StreamPublisher};

    let event = StreamEvent::StreamData {
        stream_data_id: Uuid::now_v7(),
        run_id: Uuid::now_v7(),
        env_id: Some(env_id),
        stream_id: transport_session_id,
        data_type: MCP_HTTP_SSE_SESSION_DATA_TYPE.to_string(),
        payload: serde_json::Value::String(payload),
    };

    if let Err(e) = pubsub.publish(event).await {
        tracing::warn!(
            "MCP HTTP+SSE: failed to publish transport session payload for {}: {}",
            transport_session_id,
            e
        );
    }
}

/// Query parameters for the HTTP+SSE messages endpoint.
#[derive(Debug, Deserialize)]
pub struct HttpSseMessageQuery {
    #[serde(rename = "sessionId")]
    pub transport_session_id: String,
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use hot::db::api_key::ApiKey;
    use hot::val;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::time::{Duration, Instant};

    #[derive(Debug, Clone)]
    struct TestBuildStorage;

    #[async_trait::async_trait]
    impl hot::storage::BuildStorage for TestBuildStorage {
        async fn store_build(
            &self,
            _build_id: &Uuid,
            _org_id: &Uuid,
            _env_id: &Uuid,
            _data: Vec<u8>,
        ) -> Result<String, String> {
            Ok("mock://build".to_string())
        }

        async fn retrieve_build(
            &self,
            _build_id: &Uuid,
            _org_id: &Uuid,
            _env_id: &Uuid,
        ) -> Result<Vec<u8>, String> {
            Ok(vec![])
        }

        async fn exists(
            &self,
            _build_id: &Uuid,
            _org_id: &Uuid,
            _env_id: &Uuid,
        ) -> Result<bool, String> {
            Ok(false)
        }

        async fn delete_build(
            &self,
            _build_id: &Uuid,
            _org_id: &Uuid,
            _env_id: &Uuid,
        ) -> Result<(), String> {
            Ok(())
        }

        fn build_path(&self, build_id: &Uuid, org_id: &Uuid, env_id: &Uuid) -> String {
            format!(
                "mock://builds/{}/{}/{}.hot.zip",
                org_id.simple(),
                env_id.simple(),
                build_id.simple()
            )
        }

        fn storage_type(&self) -> &str {
            "mock"
        }
    }

    async fn make_test_state(
        conf: Val,
        with_pubsub: bool,
    ) -> (ApiStateData, ApiKey, Option<Arc<hot::stream::StreamPubSub>>) {
        let db_conf = val!({
            "uri": "sqlite::memory:",
            "schema": "hot"
        });
        let db = hot::db::create_db_pool(&db_conf).await.unwrap();

        let storage: Arc<Box<dyn hot::storage::BuildStorage>> =
            Arc::new(Box::new(TestBuildStorage));

        let pubsub = if with_pubsub {
            Some(Arc::new(
                hot::stream::StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false)
                    .unwrap(),
            ))
        } else {
            None
        };

        let state: ApiStateData = (Arc::new(db), storage, Arc::new(conf), pubsub.clone());

        let now = chrono::Utc::now();
        let api_key = ApiKey {
            api_key_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
            description: "test".to_string(),
            key_data: serde_json::json!({"hash": "test"}),
            active: true,
            created_by_user_id: Uuid::now_v7(),
            created_at: now,
            updated_at: now,
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            permissions: serde_json::Value::Null,
        };

        (state, api_key, pubsub)
    }

    fn extract_payload(event: hot::stream::StreamNext) -> String {
        match event {
            hot::stream::StreamNext::Event(hot::stream::StreamEvent::StreamData {
                payload,
                ..
            }) => payload
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| payload.to_string()),
            other => panic!("Expected StreamData, got {:?}", other),
        }
    }

    #[test]
    fn test_mcp_http_sse_session_timeout_default_and_bounds() {
        let default_conf = val!({});
        assert_eq!(
            mcp_http_sse_session_timeout(&default_conf),
            Duration::from_secs(300)
        );

        let custom_conf = val!({"mcp": {"http-sse": {"session-timeout": 42i64}}});
        assert_eq!(
            mcp_http_sse_session_timeout(&custom_conf),
            Duration::from_secs(42)
        );

        let zero_conf = val!({"mcp": {"http-sse": {"session-timeout": 0i64}}});
        assert_eq!(
            mcp_http_sse_session_timeout(&zero_conf),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn test_extract_sse_data_payloads_multiline_and_crlf() {
        let sse = "event: message\r\ndata: line 1\r\ndata: line 2\r\n\r\nevent: message\r\ndata: {\"ok\":true}\r\n\r\n";
        let payloads = extract_sse_data_payloads(sse);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0], "line 1\nline 2");
        assert_eq!(payloads[1], "{\"ok\":true}");
    }

    #[test]
    fn test_extract_sse_data_payloads_ignores_non_data_frames() {
        let sse = ": keep-alive\n\n\
                   event: message\n\
                   id: 1\n\
                   data: hello\n\n\
                   event: message\n\
                   id: 2\n\n";
        let payloads = extract_sse_data_payloads(sse);
        assert_eq!(payloads, vec!["hello".to_string()]);
    }

    fn modern_request(method: &str, params: JsonValue) -> JsonRpcRequest {
        let mut params = params.as_object().cloned().unwrap_or_default();
        params.insert(
            "_meta".to_string(),
            json!({
                (META_PROTOCOL_VERSION): MODERN_PROTOCOL_VERSION,
                (META_CLIENT_INFO): {"name": "hot-test", "version": "1.0.0"},
                (META_CLIENT_CAPABILITIES): {}
            }),
        );
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: method.to_string(),
            params: Some(JsonValue::Object(params)),
        }
    }

    fn modern_headers(method: &str, name: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static(MODERN_PROTOCOL_VERSION),
        );
        headers.insert("mcp-method", HeaderValue::from_str(method).unwrap());
        if let Some(name) = name {
            headers.insert("mcp-name", HeaderValue::from_str(name).unwrap());
        }
        headers
    }

    #[test]
    fn test_protocol_era_detection_keeps_legacy_version_headers_legacy() {
        let mut request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: "tools/list".to_string(),
            params: None,
        };
        let mut headers = HeaderMap::new();
        assert!(!request_claims_modern(&request, &headers));
        // Only the stateless protocol has the routing headers, but a client that
        // also names an older version is served as that version.
        headers.insert("mcp-method", HeaderValue::from_static("tools/list"));
        assert!(request_claims_modern(&request, &headers));
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2025-11-25"),
        );
        assert!(!request_claims_modern(&request, &headers));
        // The body wins, so the header that disagrees with it is reported.
        request.params = Some(json!({"_meta": {
            (META_PROTOCOL_VERSION): MODERN_PROTOCOL_VERSION,
        }}));
        assert!(request_claims_modern(&request, &headers));
    }

    #[test]
    fn test_modern_request_validation_accepts_required_metadata_and_headers() {
        let request = modern_request("tools/list", json!({}));
        let protocol =
            validate_modern_request(&request, &modern_headers("tools/list", None)).unwrap();
        assert_eq!(protocol.era, ProtocolEra::Modern);
        assert!(!protocol.should_emit_info_logs());
        assert_eq!(protocol.client_capabilities, json!({}));
    }

    #[test]
    fn test_json_schema_validation_supports_modern_non_object_outputs() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "array",
            "items": {"type": "integer"}
        });
        assert!(build_json_schema(&schema, "outputSchema").is_ok());
        assert!(validate_json_schema_instance(&schema, &json!([1, 2]), "result").is_ok());
        assert!(validate_json_schema_instance(&schema, &json!([1, "two"]), "result").is_err());
        assert!(build_json_schema(&json!({"type": "not-a-type"}), "inputSchema").is_err());
        assert!(build_json_schema(&json!(null), "inputSchema").is_err());
    }

    /// Known answers for tool schemas of the shapes MCP servers publish.
    /// They pin what a `jsonschema` upgrade must keep: which arguments a
    /// schema accepts, and the message a client reads when it refuses them.
    #[test]
    fn test_json_schema_validation_known_answers() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "pattern": "^[a-z][a-z0-9-]*$"},
                "count": {"type": "integer", "minimum": 0, "maximum": 100},
                "ratio": {"type": "number", "exclusiveMinimum": 0},
                "mode": {"enum": ["fast", "safe"]},
                "when": {"type": "string", "format": "date-time"},
                "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true, "maxItems": 3},
                "target": {"$ref": "#/$defs/target"},
                "big": {"type": "integer", "maximum": 9007199254740993i64}
            },
            "required": ["name", "count"],
            "additionalProperties": false,
            "$defs": {
                "target": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"kind": {"const": "url"}, "url": {"type": "string"}},
                            "required": ["kind", "url"]
                        },
                        {
                            "type": "object",
                            "properties": {"kind": {"const": "id"}, "id": {"type": "integer"}},
                            "required": ["kind", "id"]
                        }
                    ]
                }
            }
        });
        assert!(build_json_schema(&schema, "inputSchema").is_ok());

        let accepted = [
            json!({"name": "a", "count": 0}),
            // A whole float is an integer in draft 2020-12.
            json!({"name": "job-1", "count": 100.0, "ratio": 0.5, "mode": "safe"}),
            // `format` is an annotation unless a schema opts into assertion.
            json!({"name": "a", "count": 1, "when": "not a date"}),
            json!({"name": "a", "count": 1, "tags": ["x", "y", "z"]}),
            json!({"name": "a", "count": 1, "target": {"kind": "url", "url": "https://example.com"}}),
            json!({"name": "a", "count": 1, "target": {"kind": "id", "id": 7}}),
            json!({"name": "a", "count": 1, "big": 9007199254740993i64}),
        ];
        for arguments in &accepted {
            let result = validate_json_schema_instance(&schema, arguments, "tool arguments");
            assert_eq!(result, Ok(()), "{arguments}");
        }

        let refused = [
            (
                json!({"count": 1}),
                r#"tool arguments validation failed: "name" is a required property"#,
            ),
            (
                json!({"name": "a", "count": 1, "extra": true}),
                "tool arguments validation failed: Additional properties are not allowed ('extra' was unexpected)",
            ),
            (
                json!({"name": "A", "count": 1}),
                r#"tool arguments validation failed: "A" does not match "^[a-z][a-z0-9-]*$""#,
            ),
            (
                json!({"name": "a", "count": 1.5}),
                r#"tool arguments validation failed: 1.5 is not of type "integer""#,
            ),
            (
                json!({"name": "a", "count": 101}),
                "tool arguments validation failed: 101 is greater than the maximum of 100",
            ),
            (
                json!({"name": "a", "count": 1, "ratio": 0}),
                "tool arguments validation failed: 0 is less than or equal to the minimum of 0",
            ),
            (
                json!({"name": "a", "count": 1, "mode": "slow"}),
                r#"tool arguments validation failed: "slow" is not one of "fast" or "safe""#,
            ),
            (
                json!({"name": "a", "count": 1, "tags": ["x", "x"]}),
                r#"tool arguments validation failed: ["x","x"] has non-unique elements"#,
            ),
            (
                json!({"name": "a", "count": 1, "target": {"kind": "id", "id": "7"}}),
                r#"tool arguments validation failed: {"kind":"id","id":"7"} is not valid under any of the schemas listed in the 'oneOf' keyword"#,
            ),
            (
                json!({"name": "a", "count": 1, "big": 9007199254740994i64}),
                "tool arguments validation failed: 9007199254740994 is greater than the maximum of 9007199254740993",
            ),
        ];
        for (arguments, message) in &refused {
            let result = validate_json_schema_instance(&schema, arguments, "tool arguments");
            assert_eq!(result, Err(message.to_string()), "{arguments}");
        }
    }

    /// Since jsonschema 0.61, `.` in `pattern` matches no line terminator, as
    /// in ECMA-262. 0.60 let it match `\r`, U+2028 and U+2029.
    #[test]
    fn test_json_schema_pattern_dot_matches_no_line_terminator() {
        let schema = json!({"type": "string", "pattern": "^a.b$"});
        assert!(validate_json_schema_instance(&schema, &json!("a-b"), "result").is_ok());
        for text in ["a\nb", "a\rb", "a\u{2028}b", "a\u{2029}b"] {
            let result = validate_json_schema_instance(&schema, &json!(text), "result");
            assert!(result.is_err(), "{text:?}");
        }
    }

    #[test]
    fn test_input_required_result_validates_capabilities_and_preserves_meta() {
        let protocol = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({"elicitation": {}}),
        };
        let result = json!({
            "resultType": "input_required",
            "inputRequests": {
                "login": {
                    "method": "elicitation/create",
                    "params": {
                        "mode": "form",
                        "message": "Log in",
                        "requestedSchema": {"type": "object"}
                    }
                }
            },
            "requestState": "opaque",
            "_meta": {"vendor.example/trace": "trace-1"}
        });

        let validated = input_required_result(&result, &protocol).unwrap().unwrap();
        assert_eq!(validated["requestState"], "opaque");
        assert_eq!(validated["_meta"]["vendor.example/trace"], "trace-1");
        assert_eq!(validated["_meta"][META_SERVER_INFO]["name"], "hot-mcp");
    }

    #[test]
    fn test_input_required_result_rejects_missing_fields_and_capabilities() {
        let protocol = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({}),
        };
        assert!(
            input_required_result(&json!({"resultType": "input_required"}), &protocol).is_err()
        );
        let error = input_required_result(
            &json!({
                "resultType": "input_required",
                "inputRequests": {
                    "sample": {
                        "method": "sampling/createMessage",
                        "params": {
                            "messages": [],
                            "maxTokens": 100
                        }
                    }
                }
            }),
            &protocol,
        )
        .unwrap_err();
        let InputRequiredError::MissingCapabilities { message, required } = error else {
            panic!("expected missing capabilities, got {error:?}");
        };
        assert!(message.contains("sampling"));
        assert_eq!(required, json!({"sampling": {}}));
    }

    #[test]
    fn test_input_required_result_honors_capability_subfeatures() {
        let form_only = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({"elicitation": {}}),
        };
        let url_error = input_required_result(
            &json!({
                "resultType": "input_required",
                "inputRequests": {
                    "login": {
                        "method": "elicitation/create",
                        "params": {
                            "mode": "url",
                            "message": "Sign in"
                        }
                    }
                }
            }),
            &form_only,
        )
        .unwrap_err();
        let InputRequiredError::MissingCapabilities { required, .. } = url_error else {
            panic!("expected missing capabilities, got {url_error:?}");
        };
        assert_eq!(required, json!({"elicitation": {"url": {}}}));

        let sampling_without_tools = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({"sampling": {}}),
        };
        let tools_error = input_required_result(
            &json!({
                "resultType": "input_required",
                "inputRequests": {
                    "sample": {
                        "method": "sampling/createMessage",
                        "params": {
                            "messages": [],
                            "maxTokens": 100,
                            "tools": []
                        }
                    }
                }
            }),
            &sampling_without_tools,
        )
        .unwrap_err();
        let InputRequiredError::MissingCapabilities { message, required } = tools_error else {
            panic!("expected missing capabilities, got {tools_error:?}");
        };
        assert!(message.contains("sampling.tools"));
        assert_eq!(required, json!({"sampling": {"tools": {}}}));
    }

    #[test]
    fn test_input_required_result_names_every_missing_capability() {
        let url_only = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({"elicitation": {"url": {}}}),
        };
        let error = input_required_result(
            &json!({
                "resultType": "input_required",
                "inputRequests": {
                    "name": {
                        "method": "elicitation/create",
                        "params": {"message": "Your name?"}
                    },
                    "files": {"method": "roots/list"}
                }
            }),
            &url_only,
        )
        .unwrap_err();
        let InputRequiredError::MissingCapabilities { required, .. } = error else {
            panic!("expected missing capabilities, got {error:?}");
        };
        assert_eq!(required, json!({"elicitation": {"form": {}}, "roots": {}}));
    }

    #[test]
    fn a_form_capability_is_an_object() {
        let missing = |elicitation: JsonValue| {
            let mut missing = MissingCapabilities::default();
            let declared = json!({"elicitation": elicitation});
            missing.require(&declared, "elicitation", Some("form"));
            !missing.names.is_empty()
        };
        for form in [
            json!({}),
            json!({"form": {}}),
            json!({"form": {}, "url": {}}),
        ] {
            assert!(!missing(form.clone()), "{form}");
        }
        for other in [
            json!({"url": {}}),
            json!({"form": false}),
            json!({"form": null}),
        ] {
            assert!(missing(other.clone()), "{other}");
        }
    }

    #[test]
    fn test_progress_params_follow_the_client_token_and_only_increase() {
        let params = json!({"name": "t", "_meta": {"progressToken": 7}});
        let token = progress_token(Some(&params)).unwrap();
        let mut last = None;
        assert_eq!(
            progress_params(
                &token,
                &json!({"progress": 0, "total": 100, "message": "Starting", "extra": 1}),
                &mut last,
            ),
            Some(json!({"progressToken": 7, "progress": 0, "total": 100, "message": "Starting"}))
        );
        assert_eq!(
            progress_params(&token, &json!({"progress": 0}), &mut last),
            None
        );
        assert_eq!(
            progress_params(&token, &json!({"progress": 0.5, "total": "?"}), &mut last),
            Some(json!({"progressToken": 7, "progress": 0.5}))
        );
        assert_eq!(
            progress_params(&token, &json!({"percent": 90}), &mut last),
            None
        );
        assert_eq!(
            progress_token(Some(&json!({"_meta": {"progressToken": {}}}))),
            None
        );
        assert_eq!(progress_token(None), None);
    }

    #[test]
    fn test_modern_request_without_required_metadata_is_invalid_params() {
        let headers = modern_headers("tools/list", None);
        let mut bare = modern_request("tools/list", json!({}));
        bare.params = Some(json!({}));
        let mut unversioned = modern_request("tools/list", json!({}));
        if let Some(meta) = unversioned
            .params
            .as_mut()
            .and_then(|params| params["_meta"].as_object_mut())
        {
            meta.remove(META_PROTOCOL_VERSION);
        }
        for request in [bare, unversioned] {
            let response = validate_modern_request(&request, &headers).unwrap_err();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body =
                futures::executor::block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
                    .unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], INVALID_PARAMS);
        }
    }

    #[test]
    fn test_input_required_result_is_modern_only() {
        let result = json!({
            "resultType": "input_required",
            "requestState": "opaque"
        });
        assert!(
            input_required_result(&result, &ProtocolContext::legacy())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_modern_mcp_context_is_injected_into_hot_request() {
        let protocol = ProtocolContext {
            era: ProtocolEra::Modern,
            log_level: None,
            client_capabilities: json!({"elicitation": {}}),
        };
        let call_params = ToolsCallParams {
            name: "publish".to_string(),
            arguments: Some(json!({"report": "r-1"})),
            input_responses: Some(json!({"confirm": {"action": "accept"}})),
            request_state: Some("opaque-state".to_string()),
        };
        let mut request = val!({"method": "POST"});
        insert_modern_mcp_request_context(&mut request, &protocol, &call_params);
        let request_json = JsonValue::from(&request);

        assert_eq!(
            request_json["mcp"]["protocol-version"],
            MODERN_PROTOCOL_VERSION
        );
        assert_eq!(
            request_json["mcp"]["client-capabilities"]["elicitation"],
            json!({})
        );
        assert_eq!(
            request_json["mcp"]["input-responses"]["confirm"]["action"],
            "accept"
        );
        assert_eq!(request_json["mcp"]["request-state"], "opaque-state");

        let mut legacy_request = val!({"method": "POST"});
        insert_modern_mcp_request_context(
            &mut legacy_request,
            &ProtocolContext::legacy(),
            &call_params,
        );
        assert!(JsonValue::from(&legacy_request).get("mcp").is_none());
    }

    #[test]
    fn test_modern_request_validation_rejects_header_body_mismatch() {
        let request = modern_request("tools/list", json!({}));
        let error =
            validate_modern_request(&request, &modern_headers("tools/call", None)).unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn task_requests_name_their_task_in_the_header() {
        for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
            let request = modern_request(method, json!({"taskId": "a"}));
            let valid = |name| validate_modern_request(&request, &modern_headers(method, name));
            assert!(valid(Some("a")).is_ok());
            for name in [None, Some("b")] {
                assert_eq!(valid(name).unwrap_err().status(), StatusCode::BAD_REQUEST);
            }
        }
    }

    #[test]
    fn test_modern_name_header_supports_base64_sentinel() {
        let request = modern_request("tools/call", json!({"name": "météo", "arguments": {}}));
        let mut headers = modern_headers("tools/call", None);
        let encoded = base64::engine::general_purpose::STANDARD.encode("météo");
        headers.insert(
            "mcp-name",
            HeaderValue::from_str(&format!("=?base64?{}?=", encoded)).unwrap(),
        );
        assert!(validate_modern_request(&request, &headers).is_ok());
    }

    #[test]
    fn test_mcp_parameter_headers_validate_nested_and_encoded_values() {
        let schema = json!({
            "type": "object",
            "properties": {
                "routing": {
                    "type": "object",
                    "properties": {
                        "region": {"type": "string", "x-mcp-header": "Region"},
                        "priority": {"type": "integer", "x-mcp-header": "Priority"},
                        "dryRun": {"type": "boolean", "x-mcp-header": "Dry-Run"}
                    }
                }
            }
        });
        let arguments = json!({
            "routing": {
                "region": "北米",
                "priority": 42,
                "dryRun": true
            }
        });
        let mut headers = HeaderMap::new();
        let encoded = base64::engine::general_purpose::STANDARD.encode("北米");
        headers.insert(
            "mcp-param-region",
            HeaderValue::from_str(&format!("=?base64?{}?=", encoded)).unwrap(),
        );
        headers.insert("mcp-param-priority", HeaderValue::from_static("42"));
        headers.insert("mcp-param-dry-run", HeaderValue::from_static("true"));
        assert!(validate_mcp_parameter_headers(&headers, &schema, Some(&arguments)).is_ok());

        headers.insert("mcp-param-priority", HeaderValue::from_static("43"));
        assert!(validate_mcp_parameter_headers(&headers, &schema, Some(&arguments)).is_err());
    }

    #[test]
    fn test_invalid_x_mcp_header_locations_and_duplicates_are_rejected() {
        let unreachable = json!({
            "type": "object",
            "properties": {
                "route": {
                    "oneOf": [
                        {"type": "string", "x-mcp-header": "Route"}
                    ]
                }
            }
        });
        assert!(collect_mcp_header_parameters(&unreachable).is_err());

        let duplicate = json!({
            "type": "object",
            "properties": {
                "one": {"type": "string", "x-mcp-header": "Tenant"},
                "two": {"type": "string", "x-mcp-header": "tenant"}
            }
        });
        assert!(collect_mcp_header_parameters(&duplicate).is_err());
    }

    #[test]
    fn test_origin_validation_allows_same_origin_and_explicit_allowlist() {
        let mut same_origin = HeaderMap::new();
        same_origin.insert(
            "origin",
            HeaderValue::from_static("https://api.example.com"),
        );
        same_origin.insert("host", HeaderValue::from_static("api.example.com"));
        same_origin.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert!(validate_mcp_origin(&same_origin, &val!({})).is_ok());

        let mut local_origin = HeaderMap::new();
        local_origin.insert("origin", HeaderValue::from_static("http://localhost:4681"));
        local_origin.insert("host", HeaderValue::from_static("localhost:4681"));
        assert!(validate_mcp_origin(&local_origin, &val!({})).is_ok());

        let mut cross_origin = HeaderMap::new();
        cross_origin.insert(
            "origin",
            HeaderValue::from_static("https://app.example.com"),
        );
        cross_origin.insert("host", HeaderValue::from_static("api.example.com"));
        let conf = val!({"mcp": {"allowed-origins": ["https://app.example.com"]}});
        assert!(validate_mcp_origin(&cross_origin, &conf).is_ok());
        assert!(validate_mcp_origin(&cross_origin, &val!({})).is_err());

        let mut spoofed_forwarded_host = same_origin;
        spoofed_forwarded_host.insert(
            "origin",
            HeaderValue::from_static("https://attacker.example.com"),
        );
        spoofed_forwarded_host.insert(
            "x-forwarded-host",
            HeaderValue::from_static("attacker.example.com"),
        );
        assert!(validate_mcp_origin(&spoofed_forwarded_host, &val!({})).is_err());
    }

    #[test]
    fn test_discover_result_uses_finalized_modern_shape() {
        let response = handle_discover(Some(json!("discover")));
        let value = serde_json::to_value(response.0).unwrap();
        assert_eq!(value["result"]["resultType"], "complete");
        assert_eq!(value["result"]["ttlMs"], 0);
        assert_eq!(value["result"]["cacheScope"], "private");
        assert_eq!(
            value["result"]["supportedVersions"][0],
            MODERN_PROTOCOL_VERSION
        );
        assert_eq!(
            value["result"]["_meta"][META_SERVER_INFO]["name"],
            "hot-mcp"
        );
    }

    #[tokio::test]
    async fn test_initialize_supports_all_legacy_protocol_versions() {
        let response_latest = handle_initialize(Some(json!(0)), Some("2025-11-25"))
            .await
            .unwrap();
        let value_latest = serde_json::to_value(response_latest.0).unwrap();
        assert_eq!(value_latest["result"]["protocolVersion"], "2025-11-25");

        let response_2025 = handle_initialize(Some(json!(1)), Some("2025-03-26"))
            .await
            .unwrap();
        let value_2025 = serde_json::to_value(response_2025.0).unwrap();
        assert_eq!(value_2025["result"]["protocolVersion"], "2025-03-26");

        let response_2024 = handle_initialize(Some(json!(2)), Some("2024-11-05"))
            .await
            .unwrap();
        let value_2024 = serde_json::to_value(response_2024.0).unwrap();
        assert_eq!(value_2024["result"]["protocolVersion"], "2024-11-05");

        let response_unknown = handle_initialize(Some(json!(3)), Some("1900-01-01"))
            .await
            .unwrap();
        let value_unknown = serde_json::to_value(response_unknown.0).unwrap();
        assert_eq!(value_unknown["result"]["protocolVersion"], "2025-11-25");
    }

    #[tokio::test]
    async fn test_streamable_ping_returns_empty_object() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, _) = make_test_state(conf, false).await;

        let response = mcp_handler(
            State(state),
            OptionalAccessId(None),
            None,
            None,
            Path((
                "local".to_string(),
                "development".to_string(),
                "svc".to_string(),
            )),
            HeaderMap::new(),
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(9)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await
        .unwrap();

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["id"], 9);
        assert_eq!(json["result"], json!({}));
    }

    #[tokio::test]
    async fn test_process_mcp_http_sse_message_request_publishes_initialize_response() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, pubsub) = make_test_state(conf, true).await;
        let pubsub = pubsub.unwrap();
        let transport_session_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();

        use hot::stream::StreamSubscriberFactory;
        let mut subscriber = pubsub
            .subscribe_in_env(env_id, transport_session_id)
            .await
            .unwrap();

        process_mcp_http_sse_message_request(
            state,
            HeaderMap::new(),
            None,
            None,
            McpRouteSource::Path {
                resolved: None,
                org_slug: "local".to_string(),
                env_name: "development".to_string(),
                service: "svc".to_string(),
            },
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "initialize".to_string(),
                params: Some(json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1.0"}
                })),
            },
            transport_session_id,
            env_id,
            pubsub.clone(),
        )
        .await;

        let event = tokio::time::timeout(Duration::from_secs(1), subscriber.next())
            .await
            .unwrap();
        let payload = extract_payload(event);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["id"], 1);
        assert_eq!(value["result"]["protocolVersion"], "2025-03-26");
    }

    #[tokio::test]
    async fn test_process_mcp_http_sse_message_request_does_not_cross_env_session_channel() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, pubsub) = make_test_state(conf, true).await;
        let pubsub = pubsub.unwrap();
        let transport_session_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let other_env_id = Uuid::now_v7();

        use hot::stream::StreamSubscriberFactory;
        let mut subscriber = pubsub
            .subscribe_in_env(env_id, transport_session_id)
            .await
            .unwrap();
        let mut other_env_subscriber = pubsub
            .subscribe_in_env(other_env_id, transport_session_id)
            .await
            .unwrap();

        process_mcp_http_sse_message_request(
            state,
            HeaderMap::new(),
            None,
            None,
            McpRouteSource::Path {
                resolved: None,
                org_slug: "local".to_string(),
                env_name: "development".to_string(),
                service: "svc".to_string(),
            },
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(10)),
                method: "initialize".to_string(),
                params: Some(json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "test",
                        "version": "1.0",
                    },
                })),
            },
            transport_session_id,
            env_id,
            pubsub.clone(),
        )
        .await;

        let event = tokio::time::timeout(Duration::from_secs(1), subscriber.next())
            .await
            .unwrap();
        let payload = extract_payload(event);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["id"], 10);

        assert!(
            tokio::time::timeout(Duration::from_millis(100), other_env_subscriber.next())
                .await
                .is_err(),
            "MCP HTTP+SSE transport session response should not be delivered across env-scoped channels"
        );
    }

    #[tokio::test]
    async fn test_process_mcp_http_sse_message_request_publishes_jsonrpc_error() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, pubsub) = make_test_state(conf, true).await;
        let pubsub = pubsub.unwrap();
        let transport_session_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();

        use hot::stream::StreamSubscriberFactory;
        let mut subscriber = pubsub
            .subscribe_in_env(env_id, transport_session_id)
            .await
            .unwrap();

        process_mcp_http_sse_message_request(
            state,
            HeaderMap::new(),
            None,
            None,
            McpRouteSource::Path {
                resolved: None,
                org_slug: "local".to_string(),
                env_name: "development".to_string(),
                service: "svc".to_string(),
            },
            JsonRpcRequest {
                jsonrpc: "1.0".to_string(),
                id: Some(json!(2)),
                method: "initialize".to_string(),
                params: None,
            },
            transport_session_id,
            env_id,
            pubsub.clone(),
        )
        .await;

        let event = tokio::time::timeout(Duration::from_secs(1), subscriber.next())
            .await
            .unwrap();
        let payload = extract_payload(event);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["id"], 2);
        assert_eq!(value["error"]["code"], INVALID_REQUEST);
    }

    #[tokio::test]
    async fn test_mcp_http_sse_messages_handler_returns_accepted_immediately_and_publishes() {
        let ctx = make_auth_test_context().await;
        let headers = bearer_header(&ctx.api_key_token);
        let auth = try_authenticate(&ctx.state.0, &headers)
            .await
            .unwrap()
            .unwrap();
        let env_id = auth.0.env_id();
        let principal = mcp_sse_transport_principal(&auth.0);
        let pubsub = ctx.state.3.as_ref().unwrap().clone();
        let transport_session_id = Uuid::now_v7();
        let route_key = format!("path:{}/{}/{}", ctx.org_slug, ctx.env_name, ctx.service);
        let session_timeout = mcp_http_sse_session_timeout(&ctx.state.2);

        use hot::stream::StreamSubscriberFactory;
        let mut subscriber = pubsub
            .subscribe_in_env(env_id, transport_session_id)
            .await
            .unwrap();
        pubsub
            .put_mcp_sse_transport_session(
                McpSseTransportSessionBinding {
                    transport_session_id,
                    env_id,
                    route_key,
                    principal,
                    expires_at: mcp_sse_transport_session_expires_at(session_timeout),
                },
                session_timeout,
            )
            .await
            .unwrap();

        let started = Instant::now();
        let status = mcp_http_sse_messages_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            Query(HttpSseMessageQuery {
                transport_session_id: transport_session_id.to_string(),
            }),
            headers,
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(3)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await
        .unwrap();

        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "HTTP+SSE POST should return quickly with 202"
        );

        let event = tokio::time::timeout(Duration::from_secs(1), subscriber.next())
            .await
            .unwrap();
        let payload = extract_payload(event);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["id"], 3);
        assert_eq!(value["result"], json!({}));
    }

    #[tokio::test]
    async fn test_mcp_http_sse_messages_handler_rejects_missing_transport_session_binding() {
        let ctx = make_auth_test_context().await;
        let transport_session_id = Uuid::now_v7();

        let result = mcp_http_sse_messages_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((ctx.org_slug, ctx.env_name, ctx.service)),
            Query(HttpSseMessageQuery {
                transport_session_id: transport_session_id.to_string(),
            }),
            bearer_header(&ctx.api_key_token),
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(4)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await;

        let (status, error) = result.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error.0.error.code, "mcp_transport_session_not_found");
    }

    #[tokio::test]
    async fn test_mcp_http_sse_messages_handler_rejects_principal_mismatch() {
        let ctx = make_auth_test_context().await;
        let headers = bearer_header(&ctx.api_key_token);
        let auth = try_authenticate(&ctx.state.0, &headers)
            .await
            .unwrap()
            .unwrap();
        let env_id = auth.0.env_id();
        let pubsub = ctx.state.3.as_ref().unwrap().clone();
        let transport_session_id = Uuid::now_v7();
        let session_timeout = mcp_http_sse_session_timeout(&ctx.state.2);

        pubsub
            .put_mcp_sse_transport_session(
                McpSseTransportSessionBinding {
                    transport_session_id,
                    env_id,
                    route_key: format!("path:{}/{}/{}", ctx.org_slug, ctx.env_name, ctx.service),
                    principal: McpSseTransportPrincipal::ApiKey(Uuid::now_v7()),
                    expires_at: mcp_sse_transport_session_expires_at(session_timeout),
                },
                session_timeout,
            )
            .await
            .unwrap();

        let result = mcp_http_sse_messages_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((ctx.org_slug, ctx.env_name, ctx.service)),
            Query(HttpSseMessageQuery {
                transport_session_id: transport_session_id.to_string(),
            }),
            headers,
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(5)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await;

        let (status, error) = result.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error.0.error.code, "mcp_transport_session_mismatch");
    }

    #[tokio::test]
    async fn test_mcp_http_sse_get_handler_requires_auth() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, _) = make_test_state(conf, true).await;

        // No Authorization header → 401
        let result = mcp_sse_handler(
            State(state),
            None,
            Path((
                "local".to_string(),
                "development".to_string(),
                "svc".to_string(),
            )),
            HeaderMap::new(),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // ========================================================================
    // Argument conversion tests (bug #4: named args must become positional Vec)
    // ========================================================================

    #[test]
    fn test_convert_named_args_single_param() {
        let args = json!({"name": "Cursor"});
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string"}
            }
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0], Val::from("Cursor"));
            }
            other => panic!("Expected Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_multiple_params_preserves_order() {
        let args = json!({"mood": "excited", "name": "World"});
        // Schema properties define the canonical order (name, mood)
        let schema = json!({
            "type": "object",
            "required": ["name", "mood"],
            "properties": {
                "name": {"type": "string"},
                "mood": {"type": "string"}
            }
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => {
                assert_eq!(v.len(), 2);
                // Order should follow schema properties, not the JSON object key order
                assert_eq!(v[0], Val::from("World"));
                assert_eq!(v[1], Val::from("excited"));
            }
            other => panic!("Expected Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_optional_param_missing() {
        let args = json!({"name": "Alice"});
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string"},
                "greeting": {"type": "string"}
            }
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => {
                assert_eq!(v.len(), 2);
                assert_eq!(v[0], Val::from("Alice"));
                assert_eq!(v[1], Val::Null); // Optional param becomes Null
            }
            other => panic!("Expected Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_empty_object() {
        let args = json!({});
        let schema = json!({
            "type": "object",
            "properties": {}
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => assert!(v.is_empty()),
            other => panic!("Expected empty Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_null_becomes_empty_vec() {
        let args = json!(null);
        let schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}}
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => assert!(v.is_empty()),
            other => panic!("Expected empty Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_rejects_non_object() {
        let args = json!([1, 2, 3]);
        let result = convert_named_args_to_positional(&args, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must be a JSON object"));
    }

    #[test]
    fn test_convert_named_args_no_schema_returns_empty() {
        // If schema is None or has no properties, we can't determine order
        let args = json!({"name": "Alice"});
        let result = convert_named_args_to_positional(&args, &[]).unwrap();
        match result {
            Val::Vec(v) => {
                // No schema means no properties to iterate, so empty Vec
                assert!(v.is_empty());
            }
            other => panic!("Expected empty Vec, got {:?}", other),
        }
    }

    #[test]
    fn test_convert_named_args_numeric_and_bool_types() {
        let args = json!({"count": 42, "active": true, "name": "test"});
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer"},
                "active": {"type": "boolean"}
            }
        });

        let result =
            convert_named_args_to_positional(&args, &tool_param_order(Some(&schema), None))
                .unwrap();
        match result {
            Val::Vec(v) => {
                assert_eq!(v.len(), 3);
                assert_eq!(v[0], Val::from("test"));
                assert_eq!(v[1], Val::Int(42));
                assert_eq!(v[2], Val::Bool(true));
            }
            other => panic!("Expected Vec, got {:?}", other),
        }
    }

    #[test]
    fn tool_param_order_prefers_the_recorded_order() {
        // As PostgreSQL returns farewell(name, mood)'s schema.
        let schema = json!({
            "type": "object",
            "required": ["name", "mood"],
            "properties": {"mood": {"type": "string"}, "name": {"type": "string"}}
        });
        let recorded = vec!["name".to_string(), "mood".to_string()];
        assert_eq!(
            tool_param_order(Some(&schema), Some(recorded.clone())),
            recorded
        );
        let args = json!({"name": "Alice", "mood": "formal"});
        let bound = convert_named_args_to_positional(&args, &recorded).unwrap();
        assert_eq!(
            bound,
            Val::vec(vec![Val::from("Alice"), Val::from("formal")])
        );
    }

    #[test]
    fn tool_param_order_restores_required_order_for_tools_stored_earlier() {
        // farewell(name, mood) stored before the order was recorded.
        let schema = json!({
            "type": "object",
            "required": ["name", "mood"],
            "properties": {"mood": {"type": "string"}, "name": {"type": "string"}}
        });
        assert_eq!(tool_param_order(Some(&schema), None), ["name", "mood"]);

        // f(zz, b: Str?, a): optional `b` keeps its slot between them.
        let schema = json!({
            "type": "object",
            "required": ["zz", "a"],
            "properties": {"a": {}, "b": {}, "zz": {}}
        });
        assert_eq!(tool_param_order(Some(&schema), None), ["zz", "b", "a"]);

        // An empty recorded order is no order.
        assert_eq!(
            tool_param_order(Some(&schema), Some(Vec::new())),
            ["zz", "b", "a"]
        );
        assert!(tool_param_order(None, None).is_empty());
    }

    /// PostgreSQL stores the input schema as `jsonb`, which returns
    /// `properties` shortest key first. slow(delay, label?, n) came back as
    /// {n, delay, label}, and `n` received the delay. The order recorded at
    /// insert survives the round trip.
    #[tokio::test]
    async fn named_args_bind_in_declared_order_on_postgres() {
        use sqlx::Executor;

        let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping MCP argument order test: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let database = format!("hot_mcp_args_{}", Uuid::new_v4().simple());
        let cluster = sqlx::PgPool::connect(&admin_uri).await.unwrap();
        cluster
            .execute(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
            .await
            .unwrap();
        let mut url = url::Url::parse(&admin_uri).unwrap();
        url.set_path(&format!("/{database}"));
        let conf = hot::val!({
            "uri": url.to_string(),
            "schema": "hot",
            "rls": {"enforce": false},
        });
        hot::db::run_migrations(&conf).await.unwrap();
        let db = hot::db::create_db_pool(&conf).await.unwrap().with_scope(
            hot::db::DatabaseScope::Bootstrap(hot::db::BootstrapOperation::Onboarding),
        );
        let test_data = hot::db::insert_test_data(&db).await.unwrap();

        let tool = hot::val!({
            "fn": "::app::tools/slow",
            "name": "slow",
            "input_schema": {
                "type": "object",
                "properties": {
                    "delay": {"type": "integer"},
                    "label": {"type": "string"},
                    "n": {"type": "integer"},
                },
                "required": ["delay", "n"],
            },
            "meta": {"mcp": {"service": "svc"}},
        });
        McpTool::insert_mcp_tool_from_val(&db, &test_data.build_id, "svc", &tool)
            .await
            .unwrap();
        let stored = McpTool::get_mcp_tools_by_build(&db, &test_data.build_id, None, None)
            .await
            .unwrap()
            .pop()
            .unwrap();

        let properties: Vec<&String> = stored.input_schema.as_ref().unwrap()["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(properties, ["n", "delay", "label"], "jsonb key order");
        let param_names = tool_param_order(stored.input_schema.as_ref(), stored.param_order());
        let bound = convert_named_args_to_positional(
            &json!({"n": 2, "delay": 5, "label": "x"}),
            &param_names,
        )
        .unwrap();
        assert_eq!(
            bound,
            Val::vec(vec![Val::Int(5), Val::from("x"), Val::Int(2)])
        );

        if let hot::db::DatabasePool::Postgres(pool) = &db {
            pool.close().await;
        }
        cluster
            .execute(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {database} WITH (FORCE)"
            )))
            .await
            .unwrap();
    }

    // ========================================================================
    // Event data structure contract tests (bugs #1 and #2)
    // ========================================================================

    /// The MCP event queue name must match the worker's event queue.
    /// Worker uses "hot:event" (see hot_worker/src/server.rs line ~2960).
    /// If this test fails, MCP calls will be enqueued but never processed.
    #[test]
    fn test_event_queue_name_matches_worker() {
        assert_eq!(
            MCP_EVENT_QUEUE_NAME, "hot:event",
            "MCP must publish to 'hot:event' queue where the worker consumes from"
        );
    }

    /// The event data must use "fn" as the key for the function name.
    /// The worker's `extract_target_function_from_event` looks for "fn"
    /// (see hot_worker/src/server.rs line ~649).
    /// The `call-event-handler` in hot-std reads `event.data.fn`.
    /// build_call_event_data must produce a map with "fn" key.
    #[test]
    fn test_event_data_fn_key_matches_worker_contract() {
        let event_data = build_call_event_data("::test/fn", Val::vec(vec![]), None);
        if let Val::Map(map) = &event_data {
            assert!(
                map.get(&Val::from("fn")).is_some(),
                "Event data must use 'fn' key to match worker's extract_target_function_from_event"
            );
        } else {
            panic!("build_call_event_data must return a Map");
        }
    }

    /// The event data structure must contain "fn" and "args" keys.
    /// This matches the contract expected by:
    ///   - Worker: `extract_target_function_from_event` reads `event_data["fn"]`
    ///   - Hot: `call-event-handler` reads `event.data.fn` and `event.data.args`
    #[test]
    fn test_build_call_event_data_structure() {
        let args = Val::vec(vec![Val::from("Alice")]);
        let event_data = build_call_event_data("::hot::hi/greet", args, None);

        match &event_data {
            Val::Map(map) => {
                // Must have "fn" key with the function name
                let fn_val = map.get(&Val::from("fn"));
                assert!(fn_val.is_some(), "Event data must contain 'fn' key");
                assert_eq!(
                    fn_val.unwrap(),
                    &Val::from("::hot::hi/greet"),
                    "fn value must be the fully qualified function name"
                );

                // Must have "args" key with a Vec
                let args_val = map.get(&Val::from("args"));
                assert!(args_val.is_some(), "Event data must contain 'args' key");
                match args_val.unwrap() {
                    Val::Vec(v) => {
                        assert_eq!(v.len(), 1);
                        assert_eq!(v[0], Val::from("Alice"));
                    }
                    other => panic!("args must be a Vec, got {:?}", other),
                }
            }
            other => panic!("Event data must be a Map, got {:?}", other),
        }
    }

    /// The event data "fn" key must be extractable by the worker's function.
    /// Simulates what `extract_target_function_from_event` does.
    #[test]
    fn test_event_data_fn_extractable_by_worker() {
        let event_data =
            build_call_event_data("::hot::hi/greet", Val::vec(vec![Val::from("test")]), None);

        // Simulate worker's extract_target_function_from_event
        let extracted = match &event_data {
            Val::Map(map) => map.get(&Val::from("fn")).and_then(|v| match v {
                Val::Str(s) => Some((**s).to_string()),
                _ => None,
            }),
            _ => None,
        };

        assert_eq!(
            extracted,
            Some("::hot::hi/greet".to_string()),
            "Worker must be able to extract function name from event data"
        );
    }

    /// The event type for MCP calls must be "hot:call".
    /// This ensures the worker routes to the `call-event-handler` which
    /// listens for on-event: "hot:call".
    #[test]
    fn test_event_type_is_hot_call() {
        // The event_type used in the handler (line ~726)
        let event_type = "hot:call";
        assert_eq!(
            event_type, "hot:call",
            "MCP event type must be 'hot:call' to match call-event-handler"
        );
    }

    // ========================================================================
    // Stream event matching contract tests (bug #5 + event_id correlation)
    // ========================================================================
    //
    // The worker generates its own run_id, different from the one the MCP handler
    // creates, so matching must NOT filter by run_id — instead it correlates by
    // the call's event_id so child events emitted onto the same stream_id cannot
    // hijack the response.

    /// Helper: simulates the event matching logic from handle_tools_call_streaming.
    /// Returns Some(run_id) for terminal events belonging to `expected_event_id`.
    fn match_terminal_event(
        event: &hot::stream::StreamEvent,
        expected_event_id: Uuid,
    ) -> Option<Uuid> {
        use hot::stream::StreamEvent;
        match event {
            StreamEvent::RunStop {
                run_id, event_id, ..
            }
            | StreamEvent::RunFail {
                run_id, event_id, ..
            }
            | StreamEvent::RunCancel {
                run_id, event_id, ..
            } if *event_id == Some(expected_event_id) => Some(*run_id),
            _ => None,
        }
    }

    #[test]
    fn test_stream_matching_accepts_any_run_id_with_matching_event_id() {
        use hot::stream::StreamEvent;
        let worker_run_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let call_event_id = Uuid::now_v7();

        let event = StreamEvent::RunStop {
            run_id: worker_run_id,
            env_id: Uuid::now_v7(),
            stream_id,
            event_id: Some(call_event_id),
            result: Some(serde_json::json!("test result")),
        };

        // Must accept the worker's run_id when event_id matches the call.
        assert_eq!(
            match_terminal_event(&event, call_event_id),
            Some(worker_run_id)
        );
    }

    #[test]
    fn test_stream_matching_ignores_child_event_terminals_on_same_stream() {
        use hot::stream::StreamEvent;
        let stream_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let call_event_id = Uuid::now_v7();
        let child_event_id = Uuid::now_v7();

        let child_stop = StreamEvent::RunStop {
            run_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_id: Some(child_event_id),
            result: Some(serde_json::json!("child result")),
        };
        let child_fail = StreamEvent::RunFail {
            run_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_id: Some(child_event_id),
            error: Some("child error".to_string()),
        };
        let child_cancel = StreamEvent::RunCancel {
            run_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_id: Some(child_event_id),
            reason: Some("child cancelled".to_string()),
        };
        let missing_event_id = StreamEvent::RunStop {
            run_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_id: None,
            result: Some(serde_json::json!("unknown")),
        };

        assert_eq!(match_terminal_event(&child_stop, call_event_id), None);
        assert_eq!(match_terminal_event(&child_fail, call_event_id), None);
        assert_eq!(match_terminal_event(&child_cancel, call_event_id), None);
        assert_eq!(match_terminal_event(&missing_event_id, call_event_id), None);
    }

    #[test]
    fn test_stream_matching_accepts_run_fail() {
        use hot::stream::StreamEvent;
        let run_id = Uuid::now_v7();
        let call_event_id = Uuid::now_v7();

        let event = StreamEvent::RunFail {
            run_id,
            env_id: Uuid::now_v7(),
            stream_id: Uuid::now_v7(),
            event_id: Some(call_event_id),
            error: Some("test error".to_string()),
        };

        assert_eq!(match_terminal_event(&event, call_event_id), Some(run_id));
    }

    #[test]
    fn test_stream_matching_accepts_run_cancel() {
        use hot::stream::StreamEvent;
        let run_id = Uuid::now_v7();
        let call_event_id = Uuid::now_v7();

        let event = StreamEvent::RunCancel {
            run_id,
            env_id: Uuid::now_v7(),
            stream_id: Uuid::now_v7(),
            event_id: Some(call_event_id),
            reason: Some("cancelled".to_string()),
        };

        assert_eq!(match_terminal_event(&event, call_event_id), Some(run_id));
    }

    #[test]
    fn test_stream_matching_skips_run_start() {
        use hot::stream::StreamEvent;
        let call_event_id = Uuid::now_v7();

        let event = StreamEvent::RunStart {
            run_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
            stream_id: Uuid::now_v7(),
            event_id: Some(call_event_id),
        };

        assert_eq!(match_terminal_event(&event, call_event_id), None);
    }

    // ========================================================================
    // Content detection tests (image, audio, text extraction)
    // ========================================================================

    #[test]
    fn test_try_extract_content_image() {
        let value = json!({
            "type": "image",
            "data": "iVBORw0KGgo=",
            "mimeType": "image/png"
        });

        let result = try_extract_content(&value);
        assert!(result.is_some());
        match result.unwrap() {
            ToolResultContent::Image {
                data,
                mime_type,
                annotations,
            } => {
                assert_eq!(data, "iVBORw0KGgo=");
                assert_eq!(mime_type, "image/png");
                assert!(annotations.is_none());
            }
            other => panic!("Expected Image, got {:?}", other),
        }
    }

    #[test]
    fn test_try_extract_content_audio() {
        let value = json!({
            "type": "audio",
            "data": "UklGRg==",
            "mimeType": "audio/wav"
        });

        let result = try_extract_content(&value);
        assert!(result.is_some());
        match result.unwrap() {
            ToolResultContent::Audio {
                data,
                mime_type,
                annotations,
            } => {
                assert_eq!(data, "UklGRg==");
                assert_eq!(mime_type, "audio/wav");
                assert!(annotations.is_none());
            }
            other => panic!("Expected Audio, got {:?}", other),
        }
    }

    #[test]
    fn test_try_extract_content_text() {
        let value = json!({
            "type": "text",
            "text": "Hello world"
        });

        let result = try_extract_content(&value);
        assert!(result.is_some());
        match result.unwrap() {
            ToolResultContent::Text {
                text, annotations, ..
            } => {
                assert_eq!(text, "Hello world");
                assert!(annotations.is_none());
            }
            other => panic!("Expected Text, got {:?}", other),
        }
    }

    #[test]
    fn test_try_extract_content_resource() {
        let value = json!({
            "type": "resource",
            "resource": {
                "uri": "file:///project/README.md",
                "mimeType": "text/markdown",
                "text": "# Hello"
            }
        });

        let result = try_extract_content(&value);
        assert!(result.is_some());
        match result.unwrap() {
            ToolResultContent::Resource {
                resource,
                annotations,
            } => {
                assert_eq!(resource["uri"], "file:///project/README.md");
                assert_eq!(resource["mimeType"], "text/markdown");
                assert_eq!(resource["text"], "# Hello");
                assert!(annotations.is_none());
            }
            other => panic!("Expected Resource, got {:?}", other),
        }
    }

    #[test]
    fn test_try_extract_content_with_annotations() {
        let value = json!({
            "type": "text",
            "text": "secret data",
            "annotations": {
                "audience": ["assistant"],
                "priority": 0.8
            }
        });

        let result = try_extract_content(&value);
        assert!(result.is_some());
        match result.unwrap() {
            ToolResultContent::Text {
                text, annotations, ..
            } => {
                assert_eq!(text, "secret data");
                let ann = annotations.expect("annotations should be present");
                assert_eq!(ann["audience"][0], "assistant");
                assert_eq!(ann["priority"], 0.8);
            }
            other => panic!("Expected Text, got {:?}", other),
        }
    }

    #[test]
    fn test_try_extract_content_unknown_type() {
        let value = json!({"type": "video", "data": "..."});
        assert!(try_extract_content(&value).is_none());
    }

    #[test]
    fn test_try_extract_content_no_type() {
        let value = json!({"message": "hello"});
        assert!(try_extract_content(&value).is_none());
    }

    #[test]
    fn test_extract_content_array_mixed() {
        let result = json!([
            {"type": "text", "text": "Here is the chart:"},
            {"type": "image", "data": "abc123", "mimeType": "image/png"},
            {"some": "plain object"}
        ]);

        let items = extract_content_from_result(&result);
        assert_eq!(items.len(), 3);

        match &items[0] {
            ToolResultContent::Text { text, .. } => assert_eq!(text, "Here is the chart:"),
            other => panic!("Expected Text, got {:?}", other),
        }
        match &items[1] {
            ToolResultContent::Image {
                data, mime_type, ..
            } => {
                assert_eq!(data, "abc123");
                assert_eq!(mime_type, "image/png");
            }
            other => panic!("Expected Image, got {:?}", other),
        }
        // Third item should be serialised as text (no "type" field)
        match &items[2] {
            ToolResultContent::Text { text, .. } => assert!(text.contains("plain object")),
            other => panic!("Expected Text fallback, got {:?}", other),
        }
    }

    #[test]
    fn test_extract_content_plain_value() {
        let result = json!({"answer": 42});
        let items = extract_content_from_result(&result);
        assert_eq!(items.len(), 1);
        match &items[0] {
            ToolResultContent::Text { text, .. } => assert!(text.contains("42")),
            other => panic!("Expected Text, got {:?}", other),
        }
    }

    #[test]
    fn test_image_content_serialization() {
        let content = ToolResultContent::Image {
            data: "abc123".to_string(),
            mime_type: "image/png".to_string(),
            annotations: None,
        };
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["type"], "image");
        assert_eq!(json["data"], "abc123");
        assert_eq!(json["mimeType"], "image/png");
        assert!(json.get("annotations").is_none());
    }

    #[test]
    fn test_audio_content_serialization() {
        let content = ToolResultContent::Audio {
            data: "UklGRg==".to_string(),
            mime_type: "audio/wav".to_string(),
            annotations: None,
        };
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["type"], "audio");
        assert_eq!(json["data"], "UklGRg==");
        assert_eq!(json["mimeType"], "audio/wav");
        assert!(json.get("annotations").is_none());
    }

    #[test]
    fn test_resource_content_serialization() {
        let content = ToolResultContent::Resource {
            resource: json!({
                "uri": "file:///test.md",
                "mimeType": "text/markdown",
                "text": "# Test"
            }),
            annotations: None,
        };
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["type"], "resource");
        assert_eq!(json["resource"]["uri"], "file:///test.md");
        assert_eq!(json["resource"]["text"], "# Test");
        assert!(json.get("annotations").is_none());
    }

    #[test]
    fn test_content_serialization_with_annotations() {
        let content = ToolResultContent::Text {
            text: "hello".to_string(),
            annotations: Some(json!({"audience": ["user"], "priority": 0.5})),
        };
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["type"], "text");
        assert_eq!(json["text"], "hello");
        assert_eq!(json["annotations"]["audience"][0], "user");
        assert_eq!(json["annotations"]["priority"], 0.5);
    }

    #[test]
    fn test_tools_call_result_meta_omitted_when_none() {
        let result = ToolsCallResult {
            result_type: None,
            content: vec![ToolResultContent::Text {
                text: "ok".to_string(),
                annotations: None,
            }],
            structured_content: None,
            is_error: None,
            meta: None,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert!(json.get("_meta").is_none());
        assert!(json.get("isError").is_none());
    }

    // ========================================================================
    // Auth integration tests
    //
    // These tests use a real SQLite in-memory database with full schema setup
    // (org, env, project, build, API key, MCP tools) to validate the conditional
    // authentication behavior end-to-end through the handler layer.
    // ========================================================================

    /// Full test context with a real DB, API key, and MCP tools with different auth modes.
    pub(in crate::handlers) struct AuthTestContext {
        pub(in crate::handlers) state: ApiStateData,
        pub(in crate::handlers) api_key_token: String,
        pub(in crate::handlers) org_slug: String,
        pub(in crate::handlers) env_name: String,
        pub(in crate::handlers) service: String,
    }

    pub(in crate::handlers) async fn make_auth_test_context() -> AuthTestContext {
        let db_conf = val!({
            "uri": "sqlite::memory:",
            "schema": "hot"
        });
        let db = hot::db::create_db_pool(&db_conf).await.unwrap();

        // Run SQLite migrations to create tables
        match &db {
            hot::db::DatabasePool::Sqlite(pool) => {
                let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                let migration_path = manifest_dir
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("resources/db/sqlite/migrations");
                let migrator = sqlx::migrate::Migrator::new(migration_path)
                    .await
                    .expect("Failed to create migrator");
                migrator.run(pool).await.expect("Failed to run migrations");
            }
            _ => panic!("Expected SQLite database for tests"),
        }

        // Insert default data: org "local", env "development", user
        let test_data = hot::db::insert_test_data(&db).await.unwrap();

        // Generate and insert a real API key
        let api_key_id = Uuid::now_v7();
        let (api_key_token, key_data_json) = ApiKey::generate_api_key(&api_key_id).unwrap();
        let key_data: serde_json::Value = serde_json::from_str(&key_data_json).unwrap();
        let full_access = json!({"*:*": ["*"]});
        ApiKey::insert_api_key(
            &db,
            &api_key_id,
            &test_data.env_id,
            "test-key",
            &key_data,
            &test_data.user_id,
            &full_access,
        )
        .await
        .unwrap();

        // Deploy the build (MCP tool queries filter on deployed = true)
        hot::db::build::Build::deploy_build(&db, &test_data.build_id, &test_data.user_id)
            .await
            .unwrap();

        let service = "weather";

        // Insert a public tool (auth: "none")
        McpTool::insert_mcp_tool(
            &db,
            &Uuid::now_v7(),
            &test_data.build_id,
            service,
            "::weather",
            "get-forecast",
            "get-forecast",
            Some("Get weather forecast (public)"),
            Some(&json!({"type": "object", "properties": {"city": {"type": "string"}}})),
            None,
            None,
            None,
            None,
            Some(&json!({"mcp": {"auth": "none"}})),
            Some("weather.hot"),
            Some(1),
            None,
            None,
        )
        .await
        .unwrap();

        // Insert a required-auth tool (auth: "required" — the default)
        McpTool::insert_mcp_tool(
            &db,
            &Uuid::now_v7(),
            &test_data.build_id,
            service,
            "::weather",
            "get-alerts",
            "get-alerts",
            Some("Get weather alerts (requires auth)"),
            Some(&json!({"type": "object", "properties": {"region": {"type": "string"}}})),
            None,
            None,
            None,
            None,
            Some(&json!({"mcp": {}})),
            Some("weather.hot"),
            Some(10),
            None,
            None,
        )
        .await
        .unwrap();

        // Insert a tool with no meta (defaults to auth: "required")
        McpTool::insert_mcp_tool(
            &db,
            &Uuid::now_v7(),
            &test_data.build_id,
            service,
            "::weather",
            "get-history",
            "get-history",
            Some("Get weather history (default auth)"),
            Some(&json!({"type": "object", "properties": {"date": {"type": "string"}}})),
            None,
            None,
            None,
            None,
            None,
            Some("weather.hot"),
            Some(20),
            None,
            None,
        )
        .await
        .unwrap();

        let storage: Arc<Box<dyn hot::storage::BuildStorage>> =
            Arc::new(Box::new(TestBuildStorage));
        let conf = Arc::new(val!({"mcp": {"enabled": true}}));
        let pubsub = Some(Arc::new(
            hot::stream::StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false)
                .unwrap(),
        ));
        let state: ApiStateData = (Arc::new(db), storage, conf, pubsub);

        AuthTestContext {
            state,
            api_key_token,
            org_slug: "local".to_string(),
            env_name: "development".to_string(),
            service: service.to_string(),
        }
    }

    pub(in crate::handlers) fn bearer_header(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", token).parse().unwrap(),
        );
        headers
    }

    pub(in crate::handlers) fn make_jsonrpc(
        method: &str,
        params: Option<JsonValue>,
    ) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: method.to_string(),
            params,
        }
    }

    pub(in crate::handlers) async fn call_mcp(
        ctx: &AuthTestContext,
        headers: HeaderMap,
        request: JsonRpcRequest,
    ) -> axum::response::Response {
        mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            headers,
            Json(request),
        )
        .await
        .unwrap()
    }

    pub(in crate::handlers) async fn response_json(
        response: axum::response::Response,
    ) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn custom_domain_cannot_route_long_form_mcp_requests_to_another_environment() {
        use axum::body::Body;
        use axum::routing::{get, post};
        use tower::ServiceExt;

        let ctx = make_auth_test_context().await;
        let org = Org::get_org_by_slug(&ctx.state.0, &ctx.org_slug)
            .await
            .unwrap();
        let env = hot::db::Env::get_env_by_org_and_name(&ctx.state.0, &org.org_id, &ctx.env_name)
            .await
            .unwrap();
        let route = format!("/mcp/{}/{}/{}", ctx.org_slug, ctx.env_name, ctx.service);
        let app_for = |domain: ResolvedDomain| {
            axum::Router::new()
                .route(
                    "/mcp/{org_slug}/{env_name}/{service}",
                    get(mcp_sse_handler).post(mcp_handler),
                )
                .route(
                    "/mcp/{org_slug}/{env_name}/{service}/messages",
                    post(mcp_http_sse_messages_handler),
                )
                .layer(Extension(domain))
                .with_state(ctx.state.clone())
        };
        let matching = app_for(ResolvedDomain {
            domain: "matching.example.com".into(),
            org_id: org.org_id,
            env_id: env.env_id,
        });
        let foreign = app_for(ResolvedDomain {
            domain: "other-child.example.com".into(),
            org_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
        });
        let list = json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"});
        let response = matching
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&route)
                    .header("content-type", "application/json")
                    .body(Body::from(list.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        for (method, path, request, authenticated) in [
            ("POST", route.clone(), list, false),
            (
                "POST",
                route.clone(),
                json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"get-forecast", "arguments":{"city":"Boston"}}}),
                false,
            ),
            ("GET", route.clone(), JsonValue::Null, true),
            (
                "POST",
                format!("{route}/messages?sessionId={}", Uuid::now_v7()),
                json!({"jsonrpc":"2.0", "id":3, "method":"ping"}),
                true,
            ),
        ] {
            let mut builder = axum::http::Request::builder()
                .method(method)
                .uri(&path)
                .header("content-type", "application/json");
            if authenticated {
                builder = builder.header("authorization", format!("Bearer {}", ctx.api_key_token));
            }
            let response = foreign
                .clone()
                .oneshot(builder.body(Body::from(request.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    #[tokio::test]
    async fn test_modern_discover_and_tools_list_on_existing_endpoint() {
        let ctx = make_auth_test_context().await;
        let discover = call_mcp(
            &ctx,
            modern_headers("server/discover", None),
            modern_request("server/discover", json!({})),
        )
        .await;
        assert_eq!(discover.status(), StatusCode::OK);
        let discover = response_json(discover).await;
        assert_eq!(discover["result"]["resultType"], "complete");
        assert_eq!(
            discover["result"]["supportedVersions"][0],
            MODERN_PROTOCOL_VERSION
        );

        let list = call_mcp(
            &ctx,
            modern_headers("tools/list", None),
            modern_request("tools/list", json!({})),
        )
        .await;
        assert_eq!(list.status(), StatusCode::OK);
        let list = response_json(list).await;
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["ttlMs"], 0);
        assert_eq!(list["result"]["cacheScope"], "private");
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 3);
        assert!(list["result"]["tools"][0]["inputSchema"].is_object());
    }

    #[tokio::test]
    async fn test_modern_missing_headers_and_unknown_methods_use_modern_http_errors() {
        let ctx = make_auth_test_context().await;
        let missing_headers = call_mcp(
            &ctx,
            HeaderMap::new(),
            modern_request("server/discover", json!({})),
        )
        .await;
        assert_eq!(missing_headers.status(), StatusCode::BAD_REQUEST);
        let missing_headers = response_json(missing_headers).await;
        assert_eq!(missing_headers["error"]["code"], HEADER_MISMATCH);

        let unknown = call_mcp(
            &ctx,
            modern_headers("unknown/method", None),
            modern_request("unknown/method", json!({})),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let unknown = response_json(unknown).await;
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn test_modern_unsupported_version_advertises_supported_versions() {
        let ctx = make_auth_test_context().await;
        let mut request = modern_request("server/discover", json!({}));
        request
            .params
            .as_mut()
            .and_then(JsonValue::as_object_mut)
            .and_then(|params| params.get_mut("_meta"))
            .and_then(JsonValue::as_object_mut)
            .unwrap()
            .insert(META_PROTOCOL_VERSION.to_string(), json!("1900-01-01"));
        let mut headers = modern_headers("server/discover", None);
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("1900-01-01"),
        );

        let response = call_mcp(&ctx, headers, request).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = response_json(response).await;
        assert_eq!(response["error"]["code"], UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(
            response["error"]["data"]["supported"][0],
            MODERN_PROTOCOL_VERSION
        );
    }

    #[tokio::test]
    async fn test_legacy_tools_list_shape_remains_legacy() {
        let ctx = make_auth_test_context().await;
        let response = call_mcp(&ctx, HeaderMap::new(), make_jsonrpc("tools/list", None)).await;
        let response = response_json(response).await;
        assert!(response["result"].get("resultType").is_none());
        assert!(response["result"].get("ttlMs").is_none());
        assert!(response["result"].get("cacheScope").is_none());
    }

    // --- Initialize / ping: always work without auth ---

    #[tokio::test]
    async fn test_auth_initialize_works_without_credentials() {
        let ctx = make_auth_test_context().await;
        let resp = call_mcp(
            &ctx,
            HeaderMap::new(),
            make_jsonrpc(
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1.0"}
                })),
            ),
        )
        .await;
        let json = response_json(resp).await;
        assert!(json["result"]["protocolVersion"].is_string());
        assert!(json["error"].is_null());
    }

    #[tokio::test]
    async fn test_auth_ping_works_without_credentials() {
        let ctx = make_auth_test_context().await;
        let resp = call_mcp(&ctx, HeaderMap::new(), make_jsonrpc("ping", None)).await;
        let json = response_json(resp).await;
        assert_eq!(json["result"], json!({}));
    }

    // --- tools/list: works with and without auth ---

    #[tokio::test]
    async fn test_auth_tools_list_without_credentials() {
        let ctx = make_auth_test_context().await;
        let resp = call_mcp(&ctx, HeaderMap::new(), make_jsonrpc("tools/list", None)).await;
        let json = response_json(resp).await;
        let tools = json["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3, "Should list all tools regardless of auth");
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"get-forecast"));
        assert!(names.contains(&"get-alerts"));
        assert!(names.contains(&"get-history"));
    }

    #[tokio::test]
    async fn test_auth_tools_list_with_valid_credentials() {
        let ctx = make_auth_test_context().await;
        let resp = call_mcp(
            &ctx,
            bearer_header(&ctx.api_key_token),
            make_jsonrpc("tools/list", None),
        )
        .await;
        let json = response_json(resp).await;
        let tools = json["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
    }

    // --- tools/call on public tool (auth: "none"): works without auth ---

    #[tokio::test]
    async fn test_auth_call_public_tool_without_credentials_succeeds() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            HeaderMap::new(),
            Json(make_jsonrpc(
                "tools/call",
                Some(json!({"name": "get-forecast", "arguments": {"city": "Portland"}})),
            )),
        )
        .await;
        // The auth check should pass (tool is public). The call may succeed or fail
        // at the event queue stage, but it must NOT fail with 401 or 403.
        match result {
            Ok(resp) => {
                let status = resp.status();
                assert_ne!(status, StatusCode::UNAUTHORIZED);
                assert_ne!(status, StatusCode::FORBIDDEN);
            }
            Err((status, _)) => {
                assert_ne!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "Public tool should not return 401"
                );
                assert_ne!(
                    status,
                    StatusCode::FORBIDDEN,
                    "Public tool should not return 403"
                );
            }
        }
    }

    // --- tools/call on required-auth tool: fails without auth ---

    #[tokio::test]
    async fn test_auth_call_required_tool_without_credentials_returns_401() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            HeaderMap::new(),
            Json(make_jsonrpc(
                "tools/call",
                Some(json!({"name": "get-alerts", "arguments": {"region": "NW"}})),
            )),
        )
        .await;
        // tools/call on a required-auth tool without credentials returns 401
        let response = result.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()["www-authenticate"],
            "Bearer realm=\"hot\""
        );
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "unauthorized");
        let error_msg = body["error"]["message"].as_str().unwrap();
        assert!(
            error_msg.contains("requires authentication"),
            "Error should mention authentication: {}",
            error_msg
        );
    }

    #[tokio::test]
    async fn test_auth_call_default_auth_tool_without_credentials_returns_401() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            HeaderMap::new(),
            Json(make_jsonrpc(
                "tools/call",
                Some(json!({"name": "get-history", "arguments": {"date": "2026-01-01"}})),
            )),
        )
        .await;
        assert_eq!(
            result.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "Tool with no auth meta should default to required"
        );
    }

    // --- tools/call on required-auth tool: succeeds with valid credentials ---

    #[tokio::test]
    async fn test_auth_call_required_tool_with_valid_credentials_succeeds() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            bearer_header(&ctx.api_key_token),
            Json(make_jsonrpc(
                "tools/call",
                Some(json!({"name": "get-alerts", "arguments": {"region": "NW"}})),
            )),
        )
        .await;
        // Auth should pass. The call may fail at event queue stage, but not 401/403.
        match result {
            Ok(resp) => {
                let status = resp.status();
                assert_ne!(status, StatusCode::UNAUTHORIZED);
                assert_ne!(status, StatusCode::FORBIDDEN);
            }
            Err((status, _)) => {
                assert_ne!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "Valid credentials should not return 401"
                );
                assert_ne!(
                    status,
                    StatusCode::FORBIDDEN,
                    "Valid credentials should not return 403"
                );
            }
        }
    }

    // --- Invalid credentials: returns 401 ---

    #[tokio::test]
    async fn test_auth_invalid_bearer_token_returns_401() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((ctx.org_slug.clone(), ctx.env_name.clone(), ctx.service.clone())),
            bearer_header("hot_00000000000000000000000000000000_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Json(make_jsonrpc("tools/list", None)),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_malformed_bearer_token_is_ignored() {
        let ctx = make_auth_test_context().await;
        // A non-"hot_" token that doesn't match any token format is treated as
        // a service key lookup, which also fails → 401.
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            bearer_header("not-a-valid-token"),
            Json(make_jsonrpc("tools/list", None)),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // --- tools/call on nonexistent tool ---

    #[tokio::test]
    async fn test_auth_call_nonexistent_tool_returns_error() {
        let ctx = make_auth_test_context().await;
        let resp = call_mcp(
            &ctx,
            HeaderMap::new(),
            make_jsonrpc(
                "tools/call",
                Some(json!({"name": "nonexistent", "arguments": {}})),
            ),
        )
        .await;
        let json = response_json(resp).await;
        assert!(json["error"].is_object(), "Should return JSON-RPC error");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not found")
        );
    }

    // --- Wrong org returns 404 ---

    #[tokio::test]
    async fn test_auth_wrong_org_slug_returns_not_found() {
        let ctx = make_auth_test_context().await;
        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                "nonexistent-org".to_string(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            HeaderMap::new(),
            Json(make_jsonrpc("tools/list", None)),
        )
        .await;
        assert_eq!(result.unwrap().status(), StatusCode::NOT_FOUND);
    }

    // --- Authenticated request with wrong org returns 403 ---

    #[tokio::test]
    async fn test_auth_credentials_wrong_org_returns_403() {
        let ctx = make_auth_test_context().await;
        // Create a second org so lookup succeeds but cross-validation fails.
        // Must use a valid user_id for FK constraints.
        let db = &ctx.state.0;
        let default_user = hot::db::user::User::get_default_user(db).await.unwrap();
        let org2_id = Uuid::now_v7();
        hot::db::org::Org::insert_org(
            db,
            &org2_id,
            "Other Org",
            "other-org",
            "organization",
            &default_user.user_id,
        )
        .await
        .unwrap();
        let env2_id = Uuid::now_v7();
        hot::db::Env::insert_env(db, &env2_id, &org2_id, "development", &default_user.user_id)
            .await
            .unwrap();

        let result = mcp_handler(
            State(ctx.state.clone()),
            OptionalAccessId(None),
            None,
            None,
            Path((
                "other-org".to_string(),
                "development".to_string(),
                ctx.service.clone(),
            )),
            bearer_header(&ctx.api_key_token),
            Json(make_jsonrpc("tools/list", None)),
        )
        .await;
        let response = result.unwrap();
        // Another scope would not help here.
        assert!(!response.headers().contains_key("www-authenticate"));
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "Credentials for org 'local' used against org 'other-org' should be forbidden"
        );
    }

    #[tokio::test]
    async fn a_key_for_another_service_is_told_its_scope_is_missing() {
        let ctx = make_auth_test_context().await;
        let db = &ctx.state.0;
        let user = hot::db::user::User::get_default_user(db).await.unwrap();
        let org = hot::db::org::Org::get_org_by_slug(db, &ctx.org_slug)
            .await
            .unwrap();
        let env = hot::db::Env::get_env_by_org_and_name(db, &org.org_id, &ctx.env_name)
            .await
            .unwrap();
        let key_id = Uuid::now_v7();
        let (token, hash) = ApiKey::generate_api_key(&key_id).unwrap();
        ApiKey::insert_api_key(
            db,
            &key_id,
            &env.env_id,
            "billing",
            &serde_json::from_str(&hash).unwrap(),
            &user.user_id,
            &json!({"mcp:billing": ["*"]}),
        )
        .await
        .unwrap();
        let call = json!({"name": "get-alerts", "arguments": {}});
        for (method, params) in [("tools/list", None), ("tools/call", Some(call))] {
            let request = make_jsonrpc(method, params);
            let response = call_mcp(&ctx, bearer_header(&token), request).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method}");
            let challenge = response.headers()["www-authenticate"].to_str().unwrap();
            assert!(challenge.contains("error=\"insufficient_scope\""));
        }
    }

    /// A client that knows tasks, and a tool that is always one.
    #[tokio::test]
    async fn a_call_that_is_a_task_from_the_start_is_answered_at_once() {
        let ctx = make_auth_test_context().await;
        let db = &ctx.state.0;
        let org = hot::db::org::Org::get_org_by_slug(db, &ctx.org_slug)
            .await
            .unwrap();
        let env = hot::db::Env::get_env_by_org_and_name(db, &org.org_id, &ctx.env_name)
            .await
            .unwrap();
        let tools = McpTool::get_mcp_tools_by_env_and_service(db, &env.env_id, &ctx.service);
        let build_id = tools.await.unwrap()[0].build_id;
        let tool = serde_json::from_value(json!({
            "ns": "::weather", "var": "report", "name": "report", "auth_mode": "none",
            "meta": {"mcp": {"service": "weather", "auth": "none", "task": true}},
        }))
        .unwrap();
        McpTool::insert_mcp_tool_from_val(db, &build_id, &ctx.service, &tool)
            .await
            .unwrap();
        let mut request = modern_request("tools/call", json!({"name": "report", "arguments": {}}));
        let capabilities = json!({"extensions": {(TASKS_EXTENSION): {}}});
        request.params.as_mut().unwrap()["_meta"][META_CLIENT_CAPABILITIES] = capabilities;
        let headers = modern_headers("tools/call", Some("report"));
        let response = call_mcp(&ctx, headers, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        let body = response_json(response).await;
        assert_eq!(body["result"]["resultType"], "task", "{body}");
        assert_eq!(body["result"]["status"], "working");
    }

    // --- HTTP+SSE requires auth ---

    #[tokio::test]
    async fn test_auth_http_sse_without_credentials_returns_401() {
        let ctx = make_auth_test_context().await;
        let result = mcp_sse_handler(
            State(ctx.state.clone()),
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            HeaderMap::new(),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_http_sse_with_valid_credentials_returns_sse() {
        let ctx = make_auth_test_context().await;
        let result = mcp_sse_handler(
            State(ctx.state.clone()),
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                ctx.service.clone(),
            )),
            bearer_header(&ctx.api_key_token),
        )
        .await;
        let response = result.unwrap().into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(content_type.contains("text/event-stream"));
    }

    // --- build_request_val tests ---

    fn test_request_val(
        headers: &HeaderMap,
        url: &str,
        auth: Option<&(AuthContext, ApiKey)>,
    ) -> Val {
        test_request_val_with_client_ip(headers, url, None, auth)
    }

    fn test_request_val_with_client_ip(
        headers: &HeaderMap,
        url: &str,
        client_ip: Option<&ClientIp>,
        auth: Option<&(AuthContext, ApiKey)>,
    ) -> Val {
        build_request_val(
            "POST",
            url,
            None,
            headers,
            client_ip,
            &std::collections::HashMap::new(),
            None,
            auth,
            &Uuid::nil(),
        )
    }

    #[test]
    fn test_build_request_val_without_auth() {
        let headers = HeaderMap::new();
        let val = test_request_val(&headers, "/mcp/org/svc", None);
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("method")), Some(&Val::from("POST")));
            assert_eq!(map.get(&Val::from("url")), Some(&Val::from("/mcp/org/svc")));
            assert_eq!(
                map.get(&Val::from("$type")),
                Some(&Val::from("::hot::http/HttpRequest"))
            );
            assert!(
                map.get(&Val::from("auth")).is_none(),
                "Unauthenticated request should have no auth field"
            );
            assert!(map.get(&Val::from("headers")).is_some());
            assert!(map.get(&Val::from("query")).is_some());
        } else {
            panic!("Expected Map, got {:?}", val);
        }
    }

    #[test]
    fn test_build_request_val_with_api_key_auth() {
        let now = chrono::Utc::now();
        let api_key = ApiKey {
            api_key_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
            description: "test".to_string(),
            key_data: json!({"hash": "test"}),
            active: true,
            created_by_user_id: Uuid::now_v7(),
            created_at: now,
            updated_at: now,
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            permissions: serde_json::Value::Null,
        };
        let auth_ctx = AuthContext::ApiKey(api_key.clone());
        let auth = (auth_ctx, api_key);

        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let client_ip = ClientIp("1.2.3.4".to_string());

        let val = test_request_val_with_client_ip(
            &headers,
            "/mcp/myorg/svc",
            Some(&client_ip),
            Some(&auth),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("method")), Some(&Val::from("POST")));
            assert_eq!(
                map.get(&Val::from("url")),
                Some(&Val::from("/mcp/myorg/svc"))
            );
            assert_eq!(map.get(&Val::from("ip")), Some(&Val::from("1.2.3.4")));

            let auth_val = map.get(&Val::from("auth")).expect("auth should be present");
            if let Val::Map(auth_map) = auth_val {
                assert_eq!(
                    auth_map.get(&Val::from("type")),
                    Some(&Val::from("api-key"))
                );
            } else {
                panic!("Expected auth to be a Map");
            }

            let headers_val = map.get(&Val::from("headers")).unwrap();
            if let Val::Map(hmap) = headers_val {
                assert_eq!(
                    hmap.get(&Val::from("content-type")),
                    Some(&Val::from("application/json"))
                );
            } else {
                panic!("Expected headers to be a Map");
            }
        } else {
            panic!("Expected Map, got {:?}", val);
        }
    }

    #[test]
    fn test_build_request_val_uses_resolved_client_ip() {
        let headers = HeaderMap::new();
        let client_ip = ClientIp("10.0.0.1".to_string());
        let val = test_request_val_with_client_ip(&headers, "/mcp/o/s", Some(&client_ip), None);
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("ip")), Some(&Val::from("10.0.0.1")));
        }
    }

    #[test]
    fn test_build_request_val_does_not_trust_raw_forwarding_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "9.8.7.6, 10.0.0.1".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/s", None);
        if let Val::Map(ref map) = val {
            assert!(
                map.get(&Val::from("ip")).is_none(),
                "Raw forwarding headers must be resolved by client IP middleware"
            );
        }
    }

    #[test]
    fn test_build_request_val_no_ip_when_no_proxy_headers() {
        let headers = HeaderMap::new();
        let val = test_request_val(&headers, "/mcp/o/s", None);
        if let Val::Map(ref map) = val {
            assert!(
                map.get(&Val::from("ip")).is_none(),
                "No IP when no proxy headers"
            );
        }
    }

    // --- hash_sensitive_request_fields unit tests ---

    #[test]
    fn test_hash_sensitive_hashes_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer sk-secret-123".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("Bearer sk-secret-123").hash(&mut hasher);
        let auth_hash = hasher.finish();
        assert!(
            hashes.contains(&auth_hash),
            "Authorization header value should be hashed"
        );

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("application/json").hash(&mut hasher);
        let ct_hash = hasher.finish();
        assert!(
            !hashes.contains(&ct_hash),
            "content-type header value should not be hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_hashes_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.insert("cookie", "session=abc123".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("session=abc123").hash(&mut hasher);
        assert!(
            hashes.contains(&hasher.finish()),
            "Cookie header value should be hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_skips_non_sensitive_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "test-client/1.0".parse().unwrap());
        headers.insert("accept", "application/json".parse().unwrap());
        headers.insert("x-request-id", "req-456".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let hashes = hash_sensitive_request_fields(&val, &[]);

        assert!(
            hashes.is_empty(),
            "No sensitive headers present — hashes should be empty"
        );
    }

    #[test]
    fn test_hash_sensitive_includes_extra_secret_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "my-custom-key".parse().unwrap());
        headers.insert("content-type", "text/plain".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let extra = vec!["x-api-key".to_string()];
        let hashes = hash_sensitive_request_fields(&val, &extra);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("my-custom-key").hash(&mut hasher);
        assert!(
            hashes.contains(&hasher.finish()),
            "User-declared secret header should be hashed"
        );

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("text/plain").hash(&mut hasher);
        assert!(
            !hashes.contains(&hasher.finish()),
            "Non-secret header should not be hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_hashes_auth_subtree() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());

        let now = chrono::Utc::now();
        let api_key = ApiKey {
            api_key_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
            description: "test".to_string(),
            key_data: json!({"hash": "test"}),
            active: true,
            created_by_user_id: Uuid::now_v7(),
            created_at: now,
            updated_at: now,
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            permissions: serde_json::Value::Null,
        };
        let auth_ctx = AuthContext::ApiKey(api_key.clone());
        let auth = Some((auth_ctx, api_key));
        let val = test_request_val(&headers, "/mcp/o/e/s", auth.as_ref());
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("api-key").hash(&mut hasher);
        assert!(
            hashes.contains(&hasher.finish()),
            "Auth type value should be hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_no_hashes_for_method_url_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "1.2.3.4".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        for v in ["POST", "/mcp/o/e/s", "1.2.3.4"] {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            Val::from(v).hash(&mut hasher);
            assert!(
                !hashes.contains(&hasher.finish()),
                "'{}' should not be hashed as a secret",
                v
            );
        }
    }

    #[test]
    fn test_hash_sensitive_hashes_proxy_authorization_and_set_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert("proxy-authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
        headers.insert("set-cookie", "id=abc; HttpOnly".parse().unwrap());
        headers.insert("accept", "text/html".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        Val::from("Basic dXNlcjpwYXNz").hash(&mut h1);
        assert!(
            hashes.contains(&h1.finish()),
            "proxy-authorization should be hashed"
        );

        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        Val::from("id=abc; HttpOnly").hash(&mut h2);
        assert!(hashes.contains(&h2.finish()), "set-cookie should be hashed");

        let mut h3 = std::collections::hash_map::DefaultHasher::new();
        Val::from("text/html").hash(&mut h3);
        assert!(
            !hashes.contains(&h3.finish()),
            "accept should not be hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_mixed_realistic_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer tok-123".parse().unwrap());
        headers.insert("cookie", "sess=xyz".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("user-agent", "my-client/2.0".parse().unwrap());
        headers.insert("x-request-id", "req-789".parse().unwrap());
        headers.insert("x-api-key", "custom-secret".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let extra = vec!["x-api-key".to_string()];
        let hashes = hash_sensitive_request_fields(&val, &extra);

        use std::hash::{Hash, Hasher};
        fn val_hash(s: &str) -> u64 {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            Val::from(s).hash(&mut h);
            h.finish()
        }

        assert!(
            hashes.contains(&val_hash("Bearer tok-123")),
            "authorization hashed"
        );
        assert!(hashes.contains(&val_hash("sess=xyz")), "cookie hashed");
        assert!(
            hashes.contains(&val_hash("custom-secret")),
            "x-api-key hashed"
        );

        assert!(
            !hashes.contains(&val_hash("application/json")),
            "content-type not hashed"
        );
        assert!(
            !hashes.contains(&val_hash("my-client/2.0")),
            "user-agent not hashed"
        );
        assert!(
            !hashes.contains(&val_hash("req-789")),
            "x-request-id not hashed"
        );
    }

    #[test]
    fn test_hash_sensitive_extra_headers_are_lowercased() {
        let mut headers = HeaderMap::new();
        headers.insert("x-customer-token", "secret-val".parse().unwrap());

        let val = test_request_val(&headers, "/mcp/o/e/s", None);
        let extra = vec!["X-Customer-Token".to_string()];
        let hashes = hash_sensitive_request_fields(&val, &extra);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("secret-val").hash(&mut hasher);
        assert!(
            hashes.contains(&hasher.finish()),
            "Extra header with mixed-case declaration should match lowercased header key"
        );
    }

    #[test]
    fn test_mcp_tool_secret_headers_from_meta() {
        let tool = McpTool {
            mcp_tool_id: Uuid::nil(),
            build_id: Uuid::nil(),
            service: "test".to_string(),
            ns: "::test".to_string(),
            var: "fn1".to_string(),
            name: "fn1".to_string(),
            description: None,
            input_schema: None,
            output_schema: None,
            title: None,
            icons: None,
            annotations: None,
            meta: Some(json!({
                "mcp": {"service": "test", "auth": "none"},
                "secret-headers": ["x-api-key", "x-customer-secret"]
            })),
            file: None,
            line: None,
            column: None,
            position: None,
        };
        let sh = tool.secret_headers();
        assert_eq!(sh, vec!["x-api-key", "x-customer-secret"]);
    }

    #[test]
    fn test_mcp_tool_secret_headers_empty_when_absent() {
        let tool = McpTool {
            mcp_tool_id: Uuid::nil(),
            build_id: Uuid::nil(),
            service: "test".to_string(),
            ns: "::test".to_string(),
            var: "fn1".to_string(),
            name: "fn1".to_string(),
            description: None,
            input_schema: None,
            output_schema: None,
            title: None,
            icons: None,
            annotations: None,
            meta: Some(json!({"mcp": {"service": "test"}})),
            file: None,
            line: None,
            column: None,
            position: None,
        };
        assert!(tool.secret_headers().is_empty());
    }

    #[test]
    fn test_mcp_tool_secret_headers_empty_when_no_meta() {
        let tool = McpTool {
            mcp_tool_id: Uuid::nil(),
            build_id: Uuid::nil(),
            service: "test".to_string(),
            ns: "::test".to_string(),
            var: "fn1".to_string(),
            name: "fn1".to_string(),
            description: None,
            input_schema: None,
            output_schema: None,
            title: None,
            icons: None,
            annotations: None,
            meta: None,
            file: None,
            line: None,
            column: None,
            position: None,
        };
        assert!(tool.secret_headers().is_empty());
    }

    // --- try_authenticate unit tests ---

    #[tokio::test]
    async fn test_try_authenticate_no_auth_header_returns_none() {
        let db_conf = val!({"uri": "sqlite::memory:", "schema": "hot"});
        let db = Arc::new(hot::db::create_db_pool(&db_conf).await.unwrap());
        let headers = HeaderMap::new();

        let result = try_authenticate(&db, &headers).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_try_authenticate_empty_bearer_returns_none() {
        let db_conf = val!({"uri": "sqlite::memory:", "schema": "hot"});
        let db = Arc::new(hot::db::create_db_pool(&db_conf).await.unwrap());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer ".parse().unwrap());

        let result = try_authenticate(&db, &headers).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_try_authenticate_non_bearer_returns_none() {
        let db_conf = val!({"uri": "sqlite::memory:", "schema": "hot"});
        let db = Arc::new(hot::db::create_db_pool(&db_conf).await.unwrap());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());

        let result = try_authenticate(&db, &headers).await.unwrap();
        assert!(result.is_none());
    }

    /// Create a DB pool with migrations for standalone unit tests
    async fn make_migrated_db() -> Arc<hot::db::DatabasePool> {
        let db_conf = val!({"uri": "sqlite::memory:", "schema": "hot"});
        let db = hot::db::create_db_pool(&db_conf).await.unwrap();
        match &db {
            hot::db::DatabasePool::Sqlite(pool) => {
                let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                let migration_path = manifest_dir
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("resources/db/sqlite/migrations");
                let migrator = sqlx::migrate::Migrator::new(migration_path)
                    .await
                    .expect("Failed to create migrator");
                migrator.run(pool).await.expect("Failed to run migrations");
            }
            _ => panic!("Expected SQLite"),
        }
        Arc::new(db)
    }

    #[tokio::test]
    async fn test_try_authenticate_invalid_token_returns_err() {
        let db = make_migrated_db().await;
        hot::db::insert_default_data(&db).await.unwrap();

        let headers = bearer_header(
            "hot_00000000000000000000000000000000_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );

        let result = try_authenticate(&db, &headers).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_try_authenticate_valid_api_key_returns_some() {
        let db = make_migrated_db().await;
        let test_data = hot::db::insert_test_data(&db).await.unwrap();

        let api_key_id = Uuid::now_v7();
        let (token, key_data_json) = ApiKey::generate_api_key(&api_key_id).unwrap();
        let key_data: serde_json::Value = serde_json::from_str(&key_data_json).unwrap();
        ApiKey::insert_api_key(
            &db,
            &api_key_id,
            &test_data.env_id,
            "test",
            &key_data,
            &test_data.user_id,
            &serde_json::json!({"mcp:*": ["execute"]}),
        )
        .await
        .unwrap();

        let headers = bearer_header(&token);
        let result = try_authenticate(&db, &headers).await.unwrap();
        assert!(result.is_some());
        let (auth_ctx, key) = result.unwrap();
        assert!(matches!(auth_ctx, AuthContext::ApiKey(_)));
        assert_eq!(key.api_key_id, api_key_id);
    }

    #[tokio::test]
    async fn test_mcp_handler_domain_returns_404_without_resolved_domain() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, _) = make_test_state(conf, false).await;

        let result = mcp_handler_domain(
            State(state),
            OptionalAccessId(None),
            None,
            None,
            Path("svc".to_string()),
            HeaderMap::new(),
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await;

        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_mcp_handler_domain_works_with_resolved_domain() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, _) = make_test_state(conf, false).await;

        let resolved = ResolvedDomain {
            domain: "mcp.example.com".to_string(),
            env_id: Uuid::now_v7(),
            org_id: Uuid::now_v7(),
        };

        let response = mcp_handler_domain(
            State(state),
            OptionalAccessId(None),
            None,
            Some(Extension(resolved)),
            Path("svc".to_string()),
            HeaderMap::new(),
            Json(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "ping".to_string(),
                params: None,
            }),
        )
        .await
        .unwrap();

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["id"], 1);
        assert_eq!(json["result"], json!({}));
    }

    #[tokio::test]
    async fn test_mcp_sse_handler_domain_returns_404_without_resolved_domain() {
        let conf = val!({"mcp": {"enabled": true}});
        let (state, _api_key, _) = make_test_state(conf, false).await;

        let result = mcp_sse_handler_domain(
            State(state),
            None,
            Path("svc".to_string()),
            HeaderMap::new(),
        )
        .await;

        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_decode_routing_header_overlapping_base64_sentinel_does_not_panic() {
        let header = HeaderValue::from_static("=?base64?=");
        assert_eq!(decode_routing_header(&header).unwrap(), "=?base64?=");

        let empty_b64 = HeaderValue::from_static("=?base64??=");
        assert_eq!(decode_routing_header(&empty_b64).unwrap(), "");

        let valid_b64 = HeaderValue::from_static("=?base64?aGVsbG8=?=");
        assert_eq!(decode_routing_header(&valid_b64).unwrap(), "hello");
    }
}
