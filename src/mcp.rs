//! MCP endpoint (Streamable HTTP, plain JSON responses, no session).
//!
//! Two generations coexist: 2026-07-28 (version in `_meta` on every request) and the older
//! versions with an `initialize` handshake. The presence of `_meta…protocolVersion` tells them apart.
use crate::{App, MAX_BODY, read_body, store::Connection, tools, util::one_line};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::Arc;

const MODERN: &str = "2026-07-28";
/// Newest to oldest.
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const TOOLS_TTL_MS: u64 = 300_000;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

fn server_info() -> Value {
    json!({ "name": "proust-brain", "title": "Proust Brain", "version": env!("CARGO_PKG_VERSION") })
}

fn fail(status: StatusCode, id: &Value, code: i64, message: &str) -> Response {
    (status, Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))).into_response()
}

fn unauthorized(app: &App) -> Response {
    let challenge = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"{}\"",
        app.public_url,
        crate::oauth::SCOPE
    );
    (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, challenge)], "Missing, invalid or expired token.").into_response()
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

pub async fn endpoint(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    if headers.contains_key(header::ORIGIN) && !text(&headers, "origin").is_some_and(|o| app.origins.iter().any(|a| a == o)) {
        return (StatusCode::FORBIDDEN, "Origin not allowed.").into_response();
    }
    let token = text(&headers, "authorization")
        .and_then(|a| a.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim());
    // The body is not read until the token is accepted.
    let Some(who) = token.and_then(|t| app.store.authenticate(t)) else { return unauthorized(&app) };
    let body = match read_body(body, MAX_BODY).await {
        Ok(body) => body,
        Err(response) => return response,
    };

    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return fail(StatusCode::BAD_REQUEST, &Value::Null, PARSE_ERROR, "Invalid JSON");
    };
    let id = request["id"].clone();
    let Some(method) = request["method"].as_str().filter(|_| request["jsonrpc"] == "2.0") else {
        return fail(StatusCode::BAD_REQUEST, &id, INVALID_REQUEST, "Expected a single JSON-RPC 2.0 request");
    };
    if request.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let params = &request["params"];
    match generation(&headers, &id, method, params) {
        Ok(true) => modern(&app, who, &id, method, params).await,
        Ok(false) => legacy(&app, who, &id, method, params).await,
        Err(response) => response,
    }
}

/// `Ok(true)`: 2026-07-28 request with consistent headers. `Ok(false)`: older client.
fn generation(headers: &HeaderMap, id: &Value, method: &str, params: &Value) -> Result<bool, Response> {
    let mismatch = |what: &str| fail(StatusCode::BAD_REQUEST, id, HEADER_MISMATCH, &format!("Header mismatch: {what}"));
    let header_version = text(headers, "mcp-protocol-version");
    let meta_version = params["_meta"][META_VERSION].as_str();
    let version = match (header_version, meta_version) {
        (None, None) => return Ok(false),
        (Some(h), None) if LEGACY.contains(&h) => return Ok(false),
        // Classic negotiation: an older client may announce a version we do not know.
        (Some(_), None) if method == "initialize" => return Ok(false),
        (Some(MODERN), None) => return Err(mismatch("missing _meta protocolVersion")),
        (Some(h), None) => h,
        (h, Some(m)) if h != Some(m) => return Err(mismatch("MCP-Protocol-Version")),
        (_, Some(m)) => m,
    };
    if version != MODERN {
        let supported: Vec<&str> = std::iter::once(MODERN).chain(LEGACY).collect();
        let error = json!({ "code": UNSUPPORTED_VERSION, "message": "Unsupported protocol version",
            "data": { "supported": supported, "requested": version } });
        return Err((StatusCode::BAD_REQUEST, Json(json!({ "jsonrpc": "2.0", "id": id, "error": error }))).into_response());
    }
    if text(headers, "mcp-method") != Some(method) {
        return Err(mismatch("Mcp-Method"));
    }
    if method == "tools/call" && text(headers, "mcp-name").and_then(decode_header).as_deref() != params["name"].as_str() {
        return Err(mismatch("Mcp-Name"));
    }
    Ok(true)
}

fn decode_header(value: &str) -> Option<String> {
    match value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) {
        Some(encoded) => String::from_utf8(STANDARD.decode(encoded).ok()?).ok(),
        None => Some(value.to_string()),
    }
}

fn reply(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

async fn legacy(app: &Arc<App>, who: Connection, id: &Value, method: &str, params: &Value) -> Response {
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = LEGACY.into_iter().find(|v| *v == asked).unwrap_or(LEGACY[0]);
            reply(id, json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": server_info(),
                "instructions": tools::instructions(who.can_write),
            }))
        }
        "ping" => reply(id, json!({})),
        "tools/list" => reply(id, json!({ "tools": tools::definitions(who.can_write) })),
        "tools/call" => match call(app, who, params).await {
            Some(result) => reply(id, result),
            None => fail(StatusCode::OK, id, INVALID_PARAMS, "Unknown tool"),
        },
        _ => fail(StatusCode::OK, id, METHOD_NOT_FOUND, "Method not found"),
    }
}

async fn modern(app: &Arc<App>, who: Connection, id: &Value, method: &str, params: &Value) -> Response {
    let mut result = match method {
        "server/discover" => json!({
            "supportedVersions": std::iter::once(MODERN).chain(LEGACY).collect::<Vec<_>>(),
            "capabilities": { "tools": {} },
            "instructions": tools::instructions(who.can_write),
            "ttlMs": TOOLS_TTL_MS,
            "cacheScope": "private",
        }),
        "tools/list" => json!({ "tools": tools::definitions(who.can_write), "ttlMs": TOOLS_TTL_MS, "cacheScope": "private" }),
        "tools/call" => match call(app, who, params).await {
            Some(result) => result,
            None => return fail(StatusCode::OK, id, INVALID_PARAMS, "Unknown tool"),
        },
        _ => return fail(StatusCode::NOT_FOUND, id, METHOD_NOT_FOUND, "Method not found"),
    };
    result["resultType"] = json!("complete");
    result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": server_info() });
    reply(id, result)
}

async fn call(app: &Arc<App>, who: Connection, params: &Value) -> Option<Value> {
    let (app, name, args) = (app.clone(), params["name"].as_str()?.to_string(), params["arguments"].clone());
    // Off the event loop, and run to completion even if the client disconnects.
    let work = move || {
        let outcome = tools::call(&app, &who, &name, &args)?;
        // Content-free trace: who, which tool, which note.
        let path = one_line(args["path"].as_str().unwrap_or("-"), 200);
        eprintln!("{} | {name} | {path} | {}", who.name, if outcome.is_ok() { "ok" } else { "refused" });
        Some(outcome)
    };
    let outcome = tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| Some(Err("Internal server error.".into())))?;
    let is_error = outcome.is_err();
    let text = outcome.unwrap_or_else(|e| e);
    Some(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
}
