//! Pages for the human: consent and connection management.
//!
//! CAUTION: these routes trust the identity header set by the authentication proxy. They live on
//! a separate port that must only be reachable through that proxy. Never add them to the public port.
use crate::{App, oauth::{parse_request, redirect_url}, store::Grant, util::{clean_name, date, html, now, same, sign}};
use axum::{
    extract::{Form, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{collections::HashMap, sync::Arc};
use url::{Host, Url};

const FORM_TTL: u64 = 1800;
const CSS: &str = "body{font:16px/1.5 system-ui,sans-serif;max-width:40rem;margin:3rem auto;padding:0 1rem;\
background:Canvas;color:CanvasText;color-scheme:light dark}h1{font-size:1.5rem}h2{font-size:1.15rem;margin-top:2rem}\
label{display:block;margin:.5rem 0}input[type=text]{font:inherit;padding:.4rem;width:100%;box-sizing:border-box}\
.box,li{overflow-wrap:anywhere}button{font:inherit;padding:.5rem 1rem;margin:.75rem .5rem 0 0;cursor:pointer}code{overflow-wrap:anywhere}\
li{margin:.5rem 0}textarea{font:14px/1.5 ui-monospace,monospace;width:100%;height:60vh;box-sizing:border-box}\
pre{overflow:auto;padding:.75rem;border:1px solid GrayText;border-radius:.4rem}table{border-collapse:collapse;display:block;overflow:auto}\
td,th{border:1px solid GrayText;padding:.3rem .6rem;text-align:left}.box{border:1px solid GrayText;border-radius:.4rem;padding:.75rem 1rem}";

pub fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'"),
    ];
    let doc = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>{0}</title><style>{CSS}</style><nav><a href=\"/\">Notes</a> · <a href=\"/agents\">Agents</a></nav><h1>{0}</h1>{body}</html>",
        html(title)
    );
    (status, headers, doc).into_response()
}

pub fn message(status: StatusCode, text: &str) -> Response {
    page(status, "Proust Brain", &format!("<p>{}</p>", html(text)))
}

pub fn check_user(app: &App, headers: &HeaderMap) -> Result<(), Response> {
    let mut values = headers.get_all(app.user_header.as_str()).iter();
    match (values.next().and_then(|v| v.to_str().ok()), values.next()) {
        (Some(user), None) if same(user, &app.owner) => Ok(()),
        _ => Err(message(StatusCode::FORBIDDEN, "Only the owner can open this page.")),
    }
}

/// Signed, dated form token: another site cannot submit on the owner's behalf.
pub fn csrf(app: &App) -> String {
    let exp = now() + FORM_TTL;
    format!("{exp}.{}", sign(&app.store.key, "csrf", &format!("{}|{exp}", app.owner)))
}

pub fn check_form(app: &App, headers: &HeaderMap, form: &HashMap<String, String>) -> Result<(), Response> {
    check_user(app, headers)?;
    let token = form.get("csrf").map_or("", String::as_str);
    let (exp, mac) = token.split_once('.').unwrap_or(("", ""));
    let fresh = exp.parse::<u64>().is_ok_and(|e| e > now());
    if fresh && same(mac, &sign(&app.store.key, "csrf", &format!("{}|{exp}", app.owner))) {
        return Ok(());
    }
    Err(message(StatusCode::FORBIDDEN, "This form has expired. Go back and reload the page."))
}

const RIGHTS: &str = "<label><input type=\"radio\" name=\"rights\" value=\"read\" checked> Read only</label>\
<label><input type=\"radio\" name=\"rights\" value=\"write\"> Read and write</label>";

fn host_of(uri: &str) -> String {
    Url::parse(uri).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default()
}

/// Whether a redirect to this address stays on the computer running the browser.
fn is_loopback(uri: &str) -> bool {
    match Url::parse(uri).ok().as_ref().and_then(Url::host) {
        Some(Host::Domain(d)) => {
            let d = d.trim_end_matches('.');
            d == "localhost" || d.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
        None => false,
    }
}

pub async fn consent_form(State(app): State<Arc<App>>, headers: HeaderMap, RawQuery(raw): RawQuery) -> Response {
    if let Err(r) = check_user(&app, &headers) {
        return r;
    }
    let raw = raw.unwrap_or_default();
    let req = match parse_request(&app, &raw) {
        Ok(r) => r,
        Err(text) => return message(StatusCode::BAD_REQUEST, text),
    };
    let host = html(&host_of(&req.redirect_uri));
    let destination = if is_loopback(&req.redirect_uri) {
        format!("<strong>This computer</strong> ({host})")
    } else {
        format!("<strong>{host}</strong>")
    };
    let body = format!(
        "<p>An application is asking for access to your notes. It will connect through:</p>\
         <p class=\"box\">{destination}</p>\
         <p>Deny if you don't recognize this address. The name below is declared by the application and is not verified.</p>\
         <form method=\"post\" action=\"/oauth/consent\"><input type=\"hidden\" name=\"q\" value=\"{q}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <label>Name, used in the Git history<input type=\"text\" name=\"name\" maxlength=\"60\" value=\"{name}\"></label>\
         {RIGHTS}<button name=\"choice\" value=\"yes\">Allow</button><button name=\"choice\" value=\"no\">Deny</button></form>",
        q = html(&raw),
        csrf = csrf(&app),
        name = html(&req.client.name),
    );
    page(StatusCode::OK, "Connect an agent", &body)
}

pub async fn consent_decide(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<HashMap<String, String>>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    let get = |k: &str| form.get(k).map_or("", String::as_str);
    let req = match parse_request(&app, get("q")) {
        Ok(r) => r,
        Err(text) => return message(StatusCode::BAD_REQUEST, text),
    };
    let state = req.state.as_deref();
    let to = if get("choice") == "yes" {
        let name = clean_name(get("name"));
        let code = app.store.create_code(Grant {
            client_id: req.client_id,
            challenge: req.challenge,
            name: if name.is_empty() { req.client.name } else { name },
            origin: host_of(&req.redirect_uri),
            can_write: get("rights") == "write",
            redirect_uri: req.redirect_uri.clone(),
        });
        redirect_url(&app, &req.redirect_uri, &[("code", Some(&code)), ("state", state)])
    } else {
        redirect_url(&app, &req.redirect_uri, &[("error", Some("access_denied")), ("state", state)])
    };
    (StatusCode::SEE_OTHER, [(header::LOCATION, to), (header::CACHE_CONTROL, "no-store".into())]).into_response()
}

fn connections_page(app: &App, notice: &str) -> Response {
    let token = csrf(app);
    let list: String = app
        .store
        .list()
        .iter()
        .map(|c| {
            format!(
                "<li><strong>{}</strong> ({})<br>{}. Created {}, expires {}.\
                 <form method=\"post\" action=\"/agents/revoke\"><input type=\"hidden\" name=\"csrf\" value=\"{token}\">\
                 <button name=\"id\" value=\"{}\">Revoke</button></form></li>",
                html(&c.name),
                if c.can_write { "read and write" } else { "read only" },
                if c.origin.is_empty() { "Manual token".to_string() } else { format!("OAuth via {}", html(&c.origin)) },
                date(c.created),
                c.describe_expiry(),
                html(&c.id),
            )
        })
        .collect();
    let list = if list.is_empty() { "<p>No agent connected.</p>".to_string() } else { format!("<ul>{list}</ul>") };
    let body = format!(
        "{notice}<p>Address to give to agents: <code>{}</code></p>{list}\
         <h2>Create a token</h2><p>For an agent that cannot sign in with OAuth. Valid for one year.</p>\
         <form method=\"post\" action=\"/agents/token\"><input type=\"hidden\" name=\"csrf\" value=\"{token}\">\
         <label>Agent name<input type=\"text\" name=\"name\" maxlength=\"60\" required></label>{RIGHTS}<button>Create</button></form>",
        html(&app.resource())
    );
    page(StatusCode::OK, "Connected agents", &body)
}

pub async fn connections(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    match check_user(&app, &headers) {
        Ok(()) => connections_page(&app, ""),
        Err(r) => r,
    }
}

fn storage_error(e: &str) -> Response {
    eprintln!("connections: {e}");
    message(StatusCode::INTERNAL_SERVER_ERROR, "Could not save. Check the server logs.")
}

pub async fn revoke(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<HashMap<String, String>>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    match app.store.revoke(form.get("id").map_or("", String::as_str)) {
        Ok(()) => (StatusCode::SEE_OTHER, [(header::LOCATION, "/agents")]).into_response(),
        Err(e) => storage_error(&e),
    }
}

pub async fn create_token(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<HashMap<String, String>>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    let name = clean_name(form.get("name").map_or("", String::as_str));
    if name.is_empty() {
        return message(StatusCode::BAD_REQUEST, "Give this agent a name.");
    }
    let can_write = form.get("rights").is_some_and(|d| d == "write");
    match app.store.create_manual(name, can_write) {
        Ok(t) => connections_page(&app, &format!("<p class=\"box\">Copy this token now, it will not be shown again:<br><code>{t}</code></p>")),
        Err(e) => storage_error(&e),
    }
}
