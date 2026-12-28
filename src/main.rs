//! A second brain: Markdown notes on a volume, served to AI agents over MCP.
mod index;
mod mcp;
mod notes;
mod oauth;
mod pages;
mod store;
#[cfg(test)]
mod tests;
mod tools;
mod util;
mod vault;
mod web;

use axum::{Router, extract::DefaultBodyLimit, routing::{get, post}};
use std::{env, path::PathBuf, sync::Arc};
use tokio::{net::TcpListener, signal::unix::{SignalKind, signal}};

const MAX_BODY: usize = 1024 * 1024;

pub struct App {
    pub public_url: String,
    /// The owner's username, compared with the header set by the authentication proxy.
    pub owner: String,
    pub user_header: String,
    pub origins: Vec<String>,
    pub store: store::Store,
    pub vault: vault::Vault,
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
        store: store::Store::open(&data)?,
        vault: vault::Vault::open(&data)?,
        public_url,
    })
}

async fn stop() {
    let mut term = signal(SignalKind::terminate()).expect("signal");
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
}

/// Reachable by agents, protected by tokens.
fn public_routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/mcp", post(mcp::endpoint))
        .route("/.well-known/oauth-protected-resource", get(oauth::resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(oauth::resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(oauth::server_metadata))
        .route("/oauth/register", post(oauth::register))
        .route("/oauth/authorize", get(oauth::authorize))
        .route("/oauth/token", post(oauth::token))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app)
}

/// For the human only: separate port, always behind the authentication proxy.
fn private_routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(web::home))
        .route("/note/{*path}", get(web::show))
        .route("/edit", get(web::edit_form).post(web::save))
        .route("/delete", get(web::delete_form).post(web::delete))
        .route("/oauth/consent", get(pages::consent_form).post(pages::consent_decide))
        .route("/agents", get(pages::connections))
        .route("/agents/revoke", post(pages::revoke))
        .route("/agents/token", post(pages::create_token))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app)
}

async fn run() -> Result<(), String> {
    let app = Arc::new(load()?);
    let (public, private) = (public_routes(app.clone()), private_routes(app.clone()));
    let bind = async |name: &str, default: &str| {
        let addr = optional(name, default);
        TcpListener::bind(&addr).await.map_err(|e| format!("{addr}: {e}"))
    };
    let (a, b) = (bind("PUBLIC_ADDR", "0.0.0.0:8080").await?, bind("PRIVATE_ADDR", "0.0.0.0:8081").await?);
    eprintln!("proust-brain ready: {}", app.resource());
    let (x, y) = tokio::join!(
        axum::serve(a, public).with_graceful_shutdown(stop()),
        axum::serve(b, private).with_graceful_shutdown(stop())
    );
    x.and(y).map_err(|e| e.to_string())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("stopped: {e}");
        std::process::exit(1);
    }
}
