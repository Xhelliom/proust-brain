//! OAuth 2.1 authorization server, public side: discovery (RFC 9728, 8414),
//! dynamic registration (RFC 7591), authorization with PKCE S256, tokens.
//!
//! The `client_id` is the client's record signed by us: nothing to store or clean up.
//! Until the client and redirect URI are validated, errors are displayed,
//! never redirected.
use crate::{App, store::{ACCESS_TTL, Tokens}, util::{b64, now, one_line, same, sha256_b64, sign, unb64}};
use axum::{
    Json,
    extract::{Form, RawQuery, State},
    http::{HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use url::Url;

pub const SCOPE: &str = "notes";
const MAX_REDIRECTS: usize = 5;
const MAX_URI: usize = 512;
const NO_STORE: [(HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

pub type Params = HashMap<String, String>;

#[derive(Serialize, Deserialize)]
pub struct Client {
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "r")]
    redirects: Vec<String>,
}

pub struct AuthRequest {
    pub client_id: String,
    pub client: Client,
    pub redirect_uri: String,
    pub challenge: String,
    pub state: Option<String>,
}

pub enum AuthError {
    Show(&'static str),
    Redirect(String),
}

pub async fn resource_metadata(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!({
        "resource": app.resource(),
        "authorization_servers": [app.public_url],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [SCOPE],
        "resource_name": "Proust Brain",
    }))
}

pub async fn server_metadata(State(app): State<Arc<App>>) -> Json<Value> {
    let base = &app.public_url;
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

fn error(status: StatusCode, code: &str, description: &str) -> Response {
    (status, NO_STORE, Json(json!({ "error": code, "error_description": description }))).into_response()
}

fn loopback(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))).then_some(url)
}

/// `https`, or `http` on loopback for command-line agents (RFC 8252).
fn acceptable_redirect(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else { return false };
    raw.len() <= MAX_URI
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && (url.scheme() == "https" || loopback(raw).is_some())
}

pub async fn register(State(app): State<Arc<App>>, Json(meta): Json<Value>) -> Response {
    let redirects: Vec<String> = meta["redirect_uris"]
        .as_array()
        .map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if redirects.is_empty() || redirects.len() > MAX_REDIRECTS || !redirects.iter().all(|u| acceptable_redirect(u)) {
        return error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", "1 to 5 https URIs, or http://localhost.");
    }
    let name = one_line(meta["client_name"].as_str().unwrap_or(""), 60);
    let client = Client { name: if name.is_empty() { "Agent".into() } else { name }, redirects };
    let payload = b64(&serde_json::to_vec(&client).expect("client record"));
    let client_id = format!("{payload}.{}", sign(&app.store.key, "client", &payload));
    let body = json!({
        "client_id": client_id,
        "client_id_issued_at": now(),
        "client_name": client.name,
        "redirect_uris": client.redirects,
        // Public clients only: the PKCE proof replaces the secret, whatever the client asks for.
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
    });
    (StatusCode::CREATED, NO_STORE, Json(body)).into_response()
}

fn resolve_client(app: &App, client_id: &str) -> Option<Client> {
    let (payload, mac) = client_id.split_once('.')?;
    if !same(mac, &sign(&app.store.key, "client", payload)) {
        return None;
    }
    serde_json::from_slice(&unb64(payload)?).ok()
}

/// Exact comparison; only the port may vary on loopback (RFC 8252 §7.3).
fn redirect_registered(client: &Client, asked: &str) -> bool {
    if client.redirects.iter().any(|r| r == asked) {
        return true;
    }
    let Some(asked) = loopback(asked).filter(|_| acceptable_redirect(asked)) else { return false };
    client.redirects.iter().filter_map(|r| loopback(r)).any(|r| {
        r.host_str() == asked.host_str() && r.path() == asked.path() && r.query() == asked.query()
    })
}

fn our_resource(app: &App, params: &Params) -> bool {
    params.get("resource").is_none_or(|r| r.is_empty() || r.trim_end_matches('/') == app.resource())
}

pub fn parse_query(raw: &str) -> Params {
    url::form_urlencoded::parse(raw.as_bytes()).into_owned().collect()
}

/// Validated on arrival, then again at consent: the browser is not trusted.
pub fn parse_request(app: &App, raw: &str) -> Result<AuthRequest, AuthError> {
    let params = parse_query(raw);
    let get = |k: &str| params.get(k).filter(|v| !v.is_empty()).cloned();
    let client_id = get("client_id").unwrap_or_default();
    let client = resolve_client(app, &client_id)
        .ok_or(AuthError::Show("Unknown application. Remove the connector from the agent, then add it again."))?;
    let redirect_uri = get("redirect_uri")
        .or_else(|| (client.redirects.len() == 1).then(|| client.redirects[0].clone()))
        .filter(|u| redirect_registered(&client, u))
        .ok_or(AuthError::Show("Redirect URI not registered for this application."))?;
    let state = get("state");
    let fail = |code: &str, text: &str| {
        let extra = [("error", Some(code)), ("error_description", Some(text)), ("state", state.as_deref())];
        AuthError::Redirect(redirect_url(app, &redirect_uri, &extra))
    };
    if get("response_type").as_deref() != Some("code") {
        return Err(fail("unsupported_response_type", "expected response_type=code"));
    }
    let challenge = get("code_challenge")
        .filter(|c| c.len() == 43 && unb64(c).is_some() && params.get("code_challenge_method").is_some_and(|m| m == "S256"))
        .ok_or_else(|| fail("invalid_request", "PKCE S256 is required"))?;
    if !our_resource(app, &params) {
        return Err(fail("invalid_target", "unknown resource"));
    }
    Ok(AuthRequest { client_id, client, redirect_uri, challenge, state })
}

/// Completed redirect URI, including the issuer (RFC 9207).
pub fn redirect_url(app: &App, redirect_uri: &str, extra: &[(&str, Option<&str>)]) -> String {
    let mut url = Url::parse(redirect_uri).expect("URI already validated");
    {
        let mut query = url.query_pairs_mut();
        for (k, v) in extra {
            if let Some(v) = v {
                query.append_pair(k, v);
            }
        }
        query.append_pair("iss", &app.public_url);
    }
    url.into()
}

fn found(to: String) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to), (header::CACHE_CONTROL, "no-store".into())]).into_response()
}

pub async fn authorize(State(app): State<Arc<App>>, RawQuery(raw): RawQuery) -> Response {
    let raw = raw.unwrap_or_default();
    match parse_request(&app, &raw) {
        Ok(_) => found(format!("{}/oauth/consent?{raw}", app.public_url)),
        Err(AuthError::Redirect(to)) => found(to),
        Err(AuthError::Show(text)) => (StatusCode::BAD_REQUEST, text).into_response(),
    }
}

pub async fn token(State(app): State<Arc<App>>, Form(p): Form<Params>) -> Response {
    let get = |k: &str| p.get(k).map_or("", String::as_str);
    let bad = |code: &str, text: &str| error(StatusCode::BAD_REQUEST, code, text);
    if !our_resource(&app, &p) {
        return bad("invalid_target", "unknown resource");
    }
    let tokens = match get("grant_type") {
        "authorization_code" => {
            let Some(grant) = app.store.take_code(get("code")) else {
                return bad("invalid_grant", "unknown, expired or already used code");
            };
            let verifier = get("code_verifier");
            let valid = grant.client_id == get("client_id")
                && p.get("redirect_uri").is_none_or(|u| *u == grant.redirect_uri)
                && (43..=128).contains(&verifier.len())
                && same(&sha256_b64(verifier), &grant.challenge);
            if !valid {
                return bad("invalid_grant", "wrong client, redirect URI or PKCE proof");
            }
            app.store.connect(grant).map(Some)
        }
        "refresh_token" => app.store.refresh(get("refresh_token"), get("client_id"), now()),
        _ => return bad("unsupported_grant_type", "authorization_code or refresh_token"),
    };
    match tokens {
        Ok(Some(t)) => token_response(&t),
        Ok(None) => bad("invalid_grant", "connection revoked or expired, or token already used"),
        Err(e) => {
            eprintln!("tokens: {e}");
            error(StatusCode::SERVICE_UNAVAILABLE, "server_error", "could not save")
        }
    }
}

fn token_response(t: &Tokens) -> Response {
    let body = json!({
        "access_token": t.access,
        "token_type": "Bearer",
        "expires_in": ACCESS_TTL,
        "refresh_token": t.refresh,
        "scope": SCOPE,
    });
    (NO_STORE, Json(body)).into_response()
}
