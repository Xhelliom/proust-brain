//! A second brain: Markdown notes on a volume, served to AI agents over MCP.
mod index;
mod mcp;
mod notes;
mod oauth;
mod pages;
mod stats;
mod store;
#[cfg(test)]
mod tests;
mod tools;
mod util;
mod vault;
mod web;

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::StatusCode,
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper::server::conn::http1;
use hyper_util::{rt::{TokioIo, TokioTimer}, service::TowerToHyperService};
use std::{env, ffi::OsString, path::PathBuf, pin::pin, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, watch},
    time::{sleep, timeout},
};

pub const MAX_BODY: usize = 1024 * 1024;
/// Enough for the unauthenticated OAuth requests, and for one connection's read buffer.
const SMALL_BODY: usize = 64 * 1024;
const MIN_SECRET: usize = 32;
/// Together under 30 seconds: the longest an incomplete request stays open.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(15);
/// Per port, so that filling the public one leaves the private one reachable.
const PUBLIC_CONNECTIONS: usize = 128;
const PRIVATE_CONNECTIONS: usize = 64;

pub struct App {
    pub public_url: String,
    /// The owner's username, compared with the header set by the authentication proxy.
    pub owner: String,
    pub user_header: String,
    /// When set, the proxy must also send it on every request of the private port.
    pub proxy_secret: Option<String>,
    pub origins: Vec<String>,
    pub store: store::Store,
    pub vault: vault::Vault,
    pub stats: stats::Stats,
}

impl App {
    pub fn resource(&self) -> String {
        format!("{}/mcp", self.public_url)
    }
}

fn required(name: &str) -> Result<String, String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty()).ok_or_else(|| format!("missing variable {name}"))
}

fn optional(name: &str, default: &str) -> String {
    env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn load() -> Result<App, String> {
    let public_url = required("PUBLIC_URL")?.trim_end_matches('/').to_string();
    let origin = url::Url::parse(&public_url).map_err(|e| format!("PUBLIC_URL: {e}"))?.origin().ascii_serialization();
    if origin != public_url {
        return Err("PUBLIC_URL must be a bare origin, such as https://brain.example.org".into());
    }
    let data = PathBuf::from(optional("DATA_DIR", "/data"));
    let mut origins: Vec<String> = optional("ALLOWED_ORIGINS", "").split(',').map(|o| o.trim().to_string()).filter(|o| !o.is_empty()).collect();
    origins.push(origin);
    Ok(App {
        owner: required("OWNER")?,
        user_header: optional("USER_HEADER", "x-authentik-username").to_lowercase(),
        origins,
        proxy_secret: proxy_secret(env::var_os("PROXY_SECRET"))?,
        store: store::Store::open(&data)?,
        vault: vault::Vault::open(&data)?,
        stats: stats::Stats::open(&data),
        public_url,
    })
}

/// Set but too weak or unreadable is refused: it never means "no secret". The value is never quoted.
fn proxy_secret(value: Option<OsString>) -> Result<Option<String>, String> {
    match value.map(OsString::into_string) {
        None => Ok(None),
        Some(Ok(secret)) if secret.chars().count() >= MIN_SECRET => Ok(Some(secret)),
        Some(_) => Err(format!("PROXY_SECRET must be at least {MIN_SECRET} characters of text")),
    }
}

async fn stop() {
    let mut term = signal(SignalKind::terminate()).expect("signal");
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
}

/// Reachable by agents, protected by tokens.
fn public_routes(app: Arc<App>) -> Router {
    // `/mcp` reads its own body, once the token is checked.
    let mcp = Router::new().route("/mcp", post(mcp::endpoint));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/.well-known/oauth-protected-resource", get(oauth::resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(oauth::resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(oauth::server_metadata))
        .route("/oauth/register", post(oauth::register))
        .route("/oauth/authorize", get(oauth::authorize))
        .route("/oauth/token", post(oauth::token))
        .layer(from_fn_with_state(SMALL_BODY, buffered))
        .merge(mcp)
        .with_state(app)
}

/// For the human only: separate port, always behind the authentication proxy.
fn private_routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(web::home))
        .route("/note/{*path}", get(web::show))
        .route("/usage", get(web::usage))
        .route("/journal", get(web::journal).post(web::sort_line))
        .route("/edit", get(web::edit_form).post(web::save))
        .route("/delete", get(web::delete_form).post(web::delete))
        .route("/oauth/consent", get(pages::consent_form).post(pages::consent_decide))
        .route("/agents", get(pages::connections))
        .route("/agents/revoke", post(pages::revoke))
        .route("/agents/token", post(pages::create_token))
        .layer(from_fn_with_state(MAX_BODY, buffered))
        // Last, so that it runs first and covers every route above, and unknown ones. Add routes above.
        .layer(from_fn_with_state(app.clone(), pages::check_proxy))
        .with_state(app)
}

/// A whole body, within `BODY_TIMEOUT` and `limit` bytes.
pub async fn read_body(body: Body, limit: usize) -> Result<Bytes, Response> {
    match timeout(BODY_TIMEOUT, to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(_)) => Err(StatusCode::PAYLOAD_TOO_LARGE.into_response()),
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT.into_response()),
    }
}

/// Reads the body before the handler runs, so that no handler waits on a slow client.
async fn buffered(State(limit): State<usize>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    match read_body(body, limit).await {
        Ok(bytes) => next.run(Request::from_parts(parts, bytes.into())).await,
        Err(response) => response,
    }
}

/// HTTP/1 with a deadline on headers (which also closes idle connections) and at most
/// `connections` open at once: beyond that, new ones wait in the kernel's queue.
async fn serve(listener: TcpListener, router: Router, connections: usize, stop: impl Future<Output = ()>) {
    let slots = Arc::new(Semaphore::new(connections));
    let (closing, closed) = watch::channel(());
    let mut stop = pin!(stop);
    loop {
        let next = async {
            let slot = slots.clone().acquire_owned().await.expect("never closed");
            (slot, listener.accept().await)
        };
        let (slot, accepted) = tokio::select! { next = next => next, _ = &mut stop => break };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(e) => {
                eprintln!("accept: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (service, mut closed) = (TowerToHyperService::new(router.clone()), closed.clone());
        tokio::spawn(async move {
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT).max_buf_size(SMALL_BODY);
            let mut connection = pin!(http.serve_connection(TokioIo::new(stream), service));
            // A failed connection is the client's business: nothing to log.
            tokio::select! {
                _ = connection.as_mut() => {}
                _ = closed.changed() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
            drop(slot);
        });
    }
    drop((listener, closing));
    let _ = slots.acquire_many(connections as u32).await;
}

async fn run() -> Result<(), String> {
    let app = Arc::new(load()?);
    let (public, private) = (public_routes(app.clone()), private_routes(app.clone()));
    let bind = async |name: &str, default: &str| {
        let addr = optional(name, default);
        TcpListener::bind(&addr).await.map_err(|e| format!("{addr}: {e}"))
    };
    let (a, b) = (bind("PUBLIC_ADDR", "0.0.0.0:8080").await?, bind("PRIVATE_ADDR", "0.0.0.0:8081").await?);
    if app.proxy_secret.is_none() {
        eprintln!("warning: PROXY_SECRET is not set, so only network isolation protects the private port");
    }
    eprintln!("proust-brain ready: {}", app.resource());
    tokio::join!(serve(a, public, PUBLIC_CONNECTIONS, stop()), serve(b, private, PRIVATE_CONNECTIONS, stop()));
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("stopped: {e}");
        std::process::exit(1);
    }
}
