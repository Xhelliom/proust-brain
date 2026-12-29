//! Pages for the human: consent and connection management.
//!
//! CAUTION: these routes trust the identity header set by the authentication proxy. They live on
//! a separate port that must only be reachable through that proxy, which `PROXY_SECRET` also checks.
//! Never add them to the public port.
use crate::{App, oauth::{parse_request, redirect_url}, store::Grant, util::{clean_name, date, html, now, same, sign}};
use axum::{
    extract::{Form, RawQuery, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{collections::HashMap, sync::Arc};
use url::{Host, Url};

const FORM_TTL: u64 = 1800;
const CSS: &str = "\
:root{color-scheme:light dark;--bg:#fafaf8;--panel:#fff;--fg:#1d2025;--muted:#5b616b;--line:#d9dbdf;--accent:#2557c2;--on:#fff;--danger:#b3261e}\
@media (prefers-color-scheme:dark){:root{--bg:#15171a;--panel:#1e2126;--fg:#e3e5e8;--muted:#9ca3ad;--line:#383d45;--accent:#8fb3ff;--on:#10141c;--danger:#ff9b92}}\
body{font:16px/1.6 system-ui,sans-serif;margin:0;padding:0 1rem 3rem;background:var(--bg);color:var(--fg)}\
header,main{max-width:44rem;margin:0 auto}main{overflow-wrap:break-word}header{border-bottom:1px solid var(--line)}\
nav{display:flex;gap:.25rem;padding:.6rem 0}nav a{padding:.35rem .8rem;border-radius:.45rem;color:var(--muted);text-decoration:none;font-weight:700}\
nav a:hover{color:var(--fg)}nav a[aria-current]{background:var(--accent);color:var(--on)}\
h1{font-size:1.6rem;line-height:1.25;margin:1.5rem 0 1rem;overflow-wrap:anywhere}h2{font-size:1.15rem;line-height:1.3;margin:2rem 0 .5rem}\
a{color:var(--accent);text-underline-offset:.15em}:focus-visible{outline:3px solid var(--accent);outline-offset:2px}\
.box,li{overflow-wrap:anywhere}.box{background:var(--panel);border:1px solid var(--line);border-radius:.5rem;padding:.75rem 1rem}\
[role=alert]{border-color:var(--danger);color:var(--danger)}\
.notes{list-style:none;padding:0}.notes li{padding:.6rem 0;border-bottom:1px solid var(--line)}.notes li>a,.notes strong{font-weight:700}\
.notes span,.usage{color:var(--muted)}.usage{font-size:.9rem}.notes form{margin-top:.4rem}li:has(>input){list-style:none}\
label{display:block;margin:1rem 0;font-weight:700}.radio{display:flex;gap:.5rem;margin:.3rem 0;font-weight:400}input{accent-color:var(--accent)}\
input[type=text],textarea{display:block;box-sizing:border-box;width:100%;font:inherit;font-weight:400;padding:.5rem .7rem;\
background:var(--panel);color:var(--fg);border:1px solid var(--muted);border-radius:.45rem}\
textarea{font:14px/1.5 ui-monospace,monospace;height:60vh}\
button,.button{display:inline-block;font:inherit;font-weight:700;line-height:1.4;padding:.5rem 1.1rem;background:var(--accent);color:var(--on);\
border:1px solid var(--accent);border-radius:.45rem;text-decoration:none;cursor:pointer}button:hover,.button:hover{filter:brightness(1.1)}\
.secondary{background:var(--panel);color:var(--accent)}.danger{background:var(--panel);color:var(--danger);border-color:var(--danger)}\
.actions{display:flex;flex-wrap:wrap;gap:.6rem}form>button{margin-top:.75rem}\
code,pre{font-family:ui-monospace,monospace;font-size:.9em}code{background:var(--panel);border:1px solid var(--line);border-radius:.3rem;padding:0 .25em;overflow-wrap:anywhere}\
pre{overflow:auto;background:var(--panel);border:1px solid var(--line);border-radius:.5rem;padding:.75rem 1rem}pre code{background:none;border:0;padding:0;overflow-wrap:normal}\
blockquote{margin:1rem 0;padding-left:1rem;border-left:3px solid var(--line);color:var(--muted)}img{max-width:100%}\
table{border-collapse:collapse;display:block;overflow:auto}td,th{border:1px solid var(--line);padding:.35rem .7rem;text-align:left}\
th{background:var(--panel)}td code{overflow-wrap:normal}\
.meta{display:table;width:100%;font-size:.9rem}.meta th{color:var(--muted);white-space:nowrap;width:1%}.meta td{overflow-wrap:anywhere}";

pub fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'"),
    ];
    // The section the page belongs to; `page` when it is the one the link opens.
    let (notes, journal, agents, usage) = match title {
        "Notes" => (" aria-current=\"page\"", "", "", ""),
        "Journal" => ("", " aria-current=\"page\"", "", ""),
        t if crate::notes::is_journal(t) => ("", " aria-current=\"true\"", "", ""),
        "Connected agents" => ("", "", " aria-current=\"page\"", ""),
        "Connect an agent" => ("", "", " aria-current=\"true\"", ""),
        "Usage" => ("", "", "", " aria-current=\"page\""),
        "Proust Brain" => ("", "", "", ""),
        _ => (" aria-current=\"true\"", "", "", ""),
    };
    let doc = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>{0}</title><style>{CSS}</style><header><nav aria-label=\"Main\"><a href=\"/\"{notes}>Notes</a><a href=\"/journal\"{journal}>Journal</a><a href=\"/agents\"{agents}>Agents</a><a href=\"/usage\"{usage}>Usage</a></nav></header>\
         <main><h1>{0}</h1>{body}</main></html>",
        html(title)
    );
    (status, headers, doc).into_response()
}

pub fn message(status: StatusCode, text: &str) -> Response {
    page(status, "Proust Brain", &format!("<p class=\"box\">{}</p>", html(text)))
}

/// Whether the header is there exactly once, with this value.
fn sent_once(headers: &HeaderMap, name: &str, expected: &str) -> bool {
    let mut values = headers.get_all(name).iter();
    let first = values.next().and_then(|v| std::str::from_utf8(v.as_bytes()).ok());
    matches!((first, values.next()), (Some(value), None) if same(value, expected))
}

fn forbidden() -> Response {
    message(StatusCode::FORBIDDEN, "Only the owner can open this page.")
}

/// In front of the whole private router: with `PROXY_SECRET`, only the proxy gets any further.
pub async fn check_proxy(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    match &app.proxy_secret {
        Some(secret) if !sent_once(request.headers(), "x-proxy-secret", secret) => forbidden(),
        _ => next.run(request).await,
    }
}

pub fn check_user(app: &App, headers: &HeaderMap) -> Result<(), Response> {
    if sent_once(headers, &app.user_header, &app.owner) { Ok(()) } else { Err(forbidden()) }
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

const RIGHTS: &str = "<label class=\"radio\"><input type=\"radio\" name=\"rights\" value=\"read\" checked> Read only</label>\
<label class=\"radio\"><input type=\"radio\" name=\"rights\" value=\"write\"> Read and write</label>";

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
         {RIGHTS}<p class=\"actions\"><button name=\"choice\" value=\"yes\">Allow</button>\
         <button name=\"choice\" value=\"no\" class=\"secondary\">Deny</button></p></form>",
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
                 <button name=\"id\" value=\"{}\" class=\"danger\">Revoke</button></form></li>",
                html(&c.name),
                if c.can_write { "read and write" } else { "read only" },
                if c.origin.is_empty() { "Manual token".to_string() } else { format!("OAuth via {}", html(&c.origin)) },
                date(c.created),
                c.describe_expiry(),
                html(&c.id),
            )
        })
        .collect();
    let list = if list.is_empty() { "<p>No agent connected.</p>".to_string() } else { format!("<ul class=\"notes\">{list}</ul>") };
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
