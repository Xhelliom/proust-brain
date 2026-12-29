//! Integration tests: both real routers, a temporary volume, the real `git`.
use crate::{App, private_routes, public_routes, serve, stats, store, util::{date, now, random_secret, sha256_b64}, vault};
use axum::{Router, body::Body, http::{Request, Response, StatusCode, header}};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{fs, net::SocketAddr, path::{Path, PathBuf}, os::unix::fs::PermissionsExt, process::Command, sync::Arc, time::{Duration, Instant}};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, net::{TcpListener, TcpStream}, task::JoinSet};
use tower::ServiceExt;

struct Env {
    dir: PathBuf,
    app: Arc<App>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open(dir: &Path) -> Arc<App> {
    Arc::new(App {
        public_url: "https://c.example".into(),
        owner: "moi".into(),
        user_header: "x-authentik-username".into(),
        proxy_secret: None,
        origins: vec!["https://c.example".into()],
        store: store::Store::open(dir).unwrap(),
        vault: vault::Vault::open(dir).unwrap(),
        stats: stats::Stats::open(dir),
    })
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("proust-brain-test-{}", random_secret()));
    Env { app: open(&dir), dir }
}

async fn send(router: Router, request: Request<Body>) -> (StatusCode, Response<()>, String) {
    let (parts, body) = router.oneshot(request).await.unwrap().into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (parts.status, Response::from_parts(parts, ()), String::from_utf8_lossy(&bytes).into_owned())
}

fn form(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish()
}

fn post(path: &str, kind: &str, body: String) -> Request<Body> {
    Request::post(path).header("content-type", kind).header("x-authentik-username", "moi").body(body.into()).unwrap()
}

const FORM: &str = "application/x-www-form-urlencoded";

fn as_owner(path: &str) -> Request<Body> {
    Request::get(path).header("x-authentik-username", "moi").body(Body::empty()).unwrap()
}

impl Env {
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(self.dir.join("notes")).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    }

    fn token(&self) -> String {
        self.app.store.create_manual("test".into(), true).unwrap()
    }

    async fn rpc(&self, token: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::post("/mcp").header("authorization", format!("Bearer {token}")).body(body.to_string().into()).unwrap();
        let (status, _, text) = send(public_routes(self.app.clone()), request).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Calls a tool: `Ok` or `Err` depending on `isError`.
    async fn tool(&self, token: &str, name: &str, args: Value) -> Result<String, String> {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } });
        let (_, v) = self.rpc(token, call).await;
        let text = v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}")).to_string();
        if v["result"]["isError"] == true { Err(text) } else { Ok(text) }
    }

    async fn create(&self, token: &str, path: &str, content: &str) -> Result<String, String> {
        self.tool(token, "write", json!({ "path": path, "content": content, "summary": "test" })).await
    }

    async fn token_call(&self, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
        let (status, _, text) = send(public_routes(self.app.clone()), post("/oauth/token", FORM, form(pairs))).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    /// Registration then consent; returns (client_id, code).
    async fn authorize(&self, verifier: &str) -> (String, String) {
        let meta = json!({ "client_name": "Claude", "redirect_uris": ["https://claude.example/cb"] }).to_string();
        let (status, _, text) = send(public_routes(self.app.clone()), post("/oauth/register", "application/json", meta)).await;
        assert_eq!(status, StatusCode::CREATED);
        let client = serde_json::from_str::<Value>(&text).unwrap()["client_id"].as_str().unwrap().to_string();
        let query = form(&[
            ("response_type", "code"), ("client_id", &client), ("redirect_uri", "https://claude.example/cb"), ("state", "s1"),
            ("code_challenge", &sha256_b64(verifier)), ("code_challenge_method", "S256"), ("resource", "https://c.example/mcp"),
        ]);
        let (status, r, _) = send(public_routes(self.app.clone()), as_owner(&format!("/oauth/authorize?{query}"))).await;
        assert_eq!(status, StatusCode::FOUND);
        let consent = r.headers()[header::LOCATION].to_str().unwrap().strip_prefix("https://c.example").unwrap().to_string();
        let (status, _, page) = send(private_routes(self.app.clone()), as_owner(&consent)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("claude.example"));
        let csrf = crate::pages::csrf(&self.app);
        let body = form(&[("q", &query), ("csrf", &csrf), ("name", "Claude"), ("rights", "write"), ("choice", "yes")]);
        let (status, r, _) = send(private_routes(self.app.clone()), post("/oauth/consent", FORM, body)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let back = url::Url::parse(r.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let q: std::collections::HashMap<_, _> = back.query_pairs().into_owned().collect();
        assert_eq!((q["state"].as_str(), q["iss"].as_str()), ("s1", "https://c.example"));
        (client, q["code"].clone())
    }
}

const VERIFIER: &str = "verifier-verifier-verifier-verifier-verifier-1";

#[tokio::test]
async fn oauth_end_to_end() {
    let e = env();
    let (client, code) = e.authorize(VERIFIER).await;
    let ask = [("grant_type", "authorization_code"), ("client_id", &client), ("code", &code), ("code_verifier", VERIFIER), ("redirect_uri", "https://claude.example/cb")];
    let (status, t) = e.token_call(&ask).await;
    assert_eq!(status, StatusCode::OK);
    e.create(t["access_token"].as_str().unwrap(), "projects/a.md", "# A").await.unwrap();
    let (status, again) = e.token_call(&ask).await;
    assert_eq!((status, again["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_grant")), "replayed code");
    let refresh = t["refresh_token"].as_str().unwrap();
    let (status, t2) = e.token_call(&[("grant_type", "refresh_token"), ("refresh_token", refresh), ("client_id", &client)]).await;
    assert_eq!(status, StatusCode::OK);
    e.tool(t2["access_token"].as_str().unwrap(), "list", json!({})).await.unwrap();
}

#[tokio::test]
async fn oauth_refusals() {
    let e = env();
    let (client, code) = e.authorize(VERIFIER).await;
    let wrong = "x".repeat(50);
    let (status, _) = e.token_call(&[("grant_type", "authorization_code"), ("client_id", &client), ("code", &code), ("code_verifier", &wrong)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "wrong PKCE");
    let query = form(&[("response_type", "code"), ("client_id", &client), ("redirect_uri", "https://evil.example/cb")]);
    let (status, r, _) = send(public_routes(e.app.clone()), as_owner(&format!("/oauth/authorize?{query}"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!r.headers().contains_key(header::LOCATION), "never redirect to an unknown URI");
    let (status, _) = e.rpc("bogus", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_token_writes_nothing() {
    let e = env();
    let (status, _) = e.token_call(&[("grant_type", "refresh_token"), ("refresh_token", "bogus"), ("client_id", "x")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!e.dir.join("connections.json").exists());
}

#[tokio::test]
async fn refresh_token_reuse() {
    let e = env();
    let (client, code) = e.authorize(VERIFIER).await;
    let (_, t) = e.token_call(&[("grant_type", "authorization_code"), ("client_id", &client), ("code", &code), ("code_verifier", VERIFIER)]).await;
    let old = t["refresh_token"].as_str().unwrap();
    let store = &e.app.store;
    assert!(store.refresh(old, "other", now()).unwrap().is_none(), "other client");
    assert!(store.refresh(old, &client, now()).unwrap().is_some());
    let retry = store.refresh(old, &client, now() + 10).unwrap().expect("lost response: retry accepted");
    assert!(store.authenticate(&retry.access).is_some());
    assert!(store.refresh(old, &client, now() + 600).unwrap().is_none());
    assert!(store.authenticate(&retry.access).is_none(), "connection revoked");
    assert!(store.list().is_empty());
}

#[tokio::test]
async fn private_pages() {
    let e = env();
    for path in ["/", "/note/AGENTS.md", "/usage", "/journal", "/edit", "/delete", "/agents", "/oauth/consent"] {
        let bare = || Request::get(path).body(Body::empty()).unwrap();
        assert_eq!(send(private_routes(e.app.clone()), bare()).await.0, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(send(public_routes(e.app.clone()), as_owner(path)).await.0, StatusCode::NOT_FOUND, "{path}");
    }
    let body = form(&[("path", "a.md"), ("content", "x")]);
    assert_eq!(send(private_routes(e.app.clone()), post("/edit", FORM, body)).await.0, StatusCode::FORBIDDEN, "without csrf");
}

const SECRET: &str = "test-value-of-at-least-32-characters";

fn env_with_secret() -> Env {
    let mut e = env();
    Arc::get_mut(&mut e.app).unwrap().proxy_secret = Some(SECRET.into());
    e
}

fn with_secrets(mut request: Request<Body>, values: &[&str]) -> Request<Body> {
    for value in values {
        request.headers_mut().append("x-proxy-secret", value.parse().unwrap());
    }
    request
}

#[tokio::test]
async fn private_port_requires_the_proxy_secret() {
    let e = env_with_secret();
    let token = e.token();
    e.create(&token, "a.md", "x").await.unwrap();
    let version = crate::util::content_version(&e.app.vault.read("a.md").unwrap().unwrap());
    let csrf = crate::pages::csrf(&e.app);
    let id = e.app.store.list()[0].id.clone();
    let client = register(&e.app, "Agent", "http://localhost:1/cb").await;
    let consent = authorization_query(client["client_id"].as_str().unwrap());
    let gets = ["/", "/note/a.md", "/edit", "/delete?path=a.md", "/agents", &format!("/oauth/consent?{consent}")];
    let posts = [
        ("/edit", form(&[("csrf", &csrf), ("path", "b.md"), ("content", "y")])),
        ("/delete", delete_form(&e.app, "a.md", &version)),
        ("/agents/revoke", form(&[("csrf", &csrf), ("id", &id)])),
        ("/agents/token", form(&[("csrf", &csrf), ("name", "intruder")])),
        ("/oauth/consent", form(&[("csrf", &csrf), ("q", &consent), ("choice", "yes"), ("rights", "write")])),
    ];
    let wrong = "x".repeat(SECRET.len());
    let prefix = &SECRET[..SECRET.len() - 1];
    let refused: [&[&str]; 7] = [&[], &[""], &[&wrong], &[prefix], &[SECRET, SECRET], &[SECRET, &wrong], &[&wrong, SECRET]];
    let status = async |request| send(private_routes(e.app.clone()), request).await;
    for values in refused {
        let mut requests: Vec<Request<Body>> = gets.iter().map(|path| as_owner(path)).collect();
        requests.extend(posts.iter().map(|(path, body)| post(path, FORM, body.clone())));
        // Neither an unknown path nor an unknown method tells which routes exist.
        requests.push(as_owner("/nowhere"));
        requests.push(Request::put("/agents").header("x-authentik-username", "moi").body(Body::empty()).unwrap());
        // Refused before the body is read.
        requests.push(post("/edit", FORM, "a".repeat(crate::MAX_BODY + 1)));
        for request in requests {
            let what = format!("{} {} with {} values", request.method(), request.uri().path(), values.len());
            let (code, _, page) = status(with_secrets(request, values)).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "{what}");
            assert!(!page.contains(SECRET), "{what}");
        }
    }
    assert_eq!(e.app.store.list().len(), 1, "no token created or revoked");
    assert!(e.app.vault.read("a.md").unwrap().is_some() && e.app.vault.read("b.md").unwrap().is_none());

    for path in gets {
        let (code, _, page) = status(with_secrets(as_owner(path), &[SECRET])).await;
        assert_eq!(code, StatusCode::OK, "{path}");
        assert!(!page.contains(SECRET), "{path}");
        // The secret never replaces the identity.
        let anonymous = Request::get(path).body(Body::empty()).unwrap();
        assert_eq!(status(with_secrets(anonymous, &[SECRET])).await.0, StatusCode::FORBIDDEN, "{path}");
    }
    for (path, body) in posts {
        let (code, _, _) = status(with_secrets(post(path, FORM, body), &[SECRET])).await;
        assert!(code.is_success() || code.is_redirection(), "{path}: {code}");
    }
    // Neither the health check nor the agents' port asks for it (`create` above used `/mcp`).
    let health = Request::get("/healthz").body(Body::empty()).unwrap();
    assert_eq!(send(public_routes(e.app.clone()), health).await.0, StatusCode::OK);
}

#[test]
fn proxy_secret_must_be_long_enough() {
    let read = |value: &str| crate::proxy_secret(Some(value.into()));
    assert_eq!(crate::proxy_secret(None), Ok(None));
    assert_eq!(read(SECRET), Ok(Some(SECRET.to_string())));
    assert_eq!(read(&"k".repeat(32)), Ok(Some("k".repeat(32))));
    // Characters are counted, not bytes.
    for short in [String::new(), " ".into(), "k".repeat(31), "é".repeat(16)] {
        let error = read(&short).unwrap_err();
        assert!(error.contains("PROXY_SECRET"), "{error}");
        assert!(short.trim().is_empty() || !error.contains(&short), "the value is shown: {error}");
    }
    let not_text = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff; 40]);
    assert!(crate::proxy_secret(Some(not_text)).is_err(), "set but unreadable must not mean unset");
}

fn delete_form(app: &App, path: &str, version: &str) -> String {
    form(&[("csrf", &crate::pages::csrf(app)), ("path", path), ("version", version)])
}

#[tokio::test]
async fn delete_note() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas (1).md", "---\nalias: [tower]\n---\n# NAS\nzfs pool").await.unwrap();
    e.create(&t, "homelab/postgres.md", "---\nhosted_on: [\"[[tower]]\"]\n---\n# Postgres").await.unwrap();
    let path = "machines/nas (1).md";
    let version = crate::util::content_version(&e.app.vault.read(path).unwrap().unwrap());
    let get = |path: &'static str| send(private_routes(e.app.clone()), as_owner(path));

    assert!(get("/note/machines/nas%20%281%29.md").await.2.contains("/delete?path=machines/nas%20%281%29.md"));
    let (status, _, page) = get("/delete?path=machines/nas%20%281%29.md").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("machines/nas (1).md") && page.contains("/note/homelab/postgres.md"), "{page}");
    assert!(page.contains(&format!("value=\"{version}\"")), "{page}");
    assert!(e.app.vault.read(path).unwrap().is_some(), "confirming only shows a page");

    let (status, r, _) = send(private_routes(e.app.clone()), post("/delete", FORM, delete_form(&e.app, path, &version))).await;
    assert_eq!((status, r.headers()[header::LOCATION].to_str().unwrap()), (StatusCode::SEE_OTHER, "/"));
    assert!(e.app.vault.read(path).unwrap().is_none());
    assert!(!get("/").await.2.contains("/note/machines/"));
    assert_eq!(e.tool(&t, "search", json!({ "query": "zfs" })).await.unwrap(), "No note found.");
    assert_eq!(e.tool(&t, "list", json!({ "folder": "machines" })).await.unwrap(), "No notes.");
    let related = e.tool(&t, "related", json!({ "path": "homelab/postgres.md" })).await.unwrap();
    assert_eq!(related, "No relations.\nLinks to missing notes: tower\n");

    assert_eq!(e.git(&["status", "--porcelain"]), "");
    assert_eq!(e.git(&["log", "-1", "--format=%an|%s"]), "moi (web)|machines/nas (1).md: deleted\n");
    assert!(e.git(&["show", "HEAD~1:machines/nas (1).md"]).contains("zfs pool"));
}

#[tokio::test]
async fn delete_refusals() {
    let e = env();
    let t = e.token();
    e.create(&t, "a.md", "keep").await.unwrap();
    let version = crate::util::content_version("keep\n");
    let delete = |body: String| send(private_routes(e.app.clone()), post("/delete", FORM, body));
    let commits = e.git(&["rev-list", "--count", "HEAD"]);

    let anonymous = Request::post("/delete").header("content-type", FORM).body(Body::from(delete_form(&e.app, "a.md", &version))).unwrap();
    assert_eq!(send(private_routes(e.app.clone()), anonymous).await.0, StatusCode::FORBIDDEN, "without identity");
    let bare = Request::get("/delete?path=a.md").body(Body::empty()).unwrap();
    assert_eq!(send(private_routes(e.app.clone()), bare).await.0, StatusCode::FORBIDDEN);
    for csrf in ["", "9999999999.forged"] {
        let body = form(&[("csrf", csrf), ("path", "a.md"), ("version", &version)]);
        assert_eq!(delete(body).await.0, StatusCode::FORBIDDEN, "csrf {csrf:?}");
    }
    for stale in ["", "outdated"] {
        let (status, _, page) = delete(delete_form(&e.app, "a.md", stale)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "version {stale:?}");
        assert!(page.contains("has changed"), "{page}");
    }
    assert_eq!(delete(delete_form(&e.app, "absent.md", &version)).await.0, StatusCode::BAD_REQUEST);

    fs::write(e.dir.join("notes/README.md"), "rules\n").unwrap();
    for path in ["AGENTS.md", "CLAUDE.md", "README.md", "templates/project.md", "index.md", "../x.md", ".git/x.md"] {
        let text = e.app.vault.read(path).unwrap().unwrap_or_default();
        let body = delete_form(&e.app, path, &crate::util::content_version(&text));
        assert_eq!(delete(body).await.0, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(e.app.vault.read(path).unwrap().unwrap_or_default(), text, "{path}");
    }
    let (status, _, page) = send(private_routes(e.app.clone()), as_owner("/delete?path=AGENTS.md")).await;
    assert!(status == StatusCode::BAD_REQUEST && !page.contains("<form"), "{page}");
    assert!(!send(private_routes(e.app.clone()), as_owner("/note/AGENTS.md")).await.2.contains("/delete"));

    let on_public = post("/delete", FORM, delete_form(&e.app, "a.md", &version));
    assert_eq!(send(public_routes(e.app.clone()), on_public).await.0, StatusCode::NOT_FOUND);
    assert!(e.tool(&t, "list", json!({})).await.unwrap().contains("a.md"));
    let (_, v) = e.rpc(&t, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["search", "list", "read", "unsorted", "related", "edit", "write", "remember", "settle"]);

    assert_eq!(e.app.vault.read("a.md").unwrap().unwrap(), "keep\n");
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]), commits);
}

#[tokio::test]
async fn deletion_keeps_uncommitted_content_and_rolls_back() {
    let e = env();
    // Added by hand on the volume: not in Git yet.
    fs::write(e.dir.join("notes/manual.md"), "by hand\n").unwrap();
    let version = crate::util::content_version("by hand\n");
    let delete = || send(private_routes(e.app.clone()), post("/delete", FORM, delete_form(&e.app, "manual.md", &version)));
    fs::write(e.dir.join("notes/.git/index.lock"), "").unwrap();
    assert_eq!(delete().await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.app.vault.read("manual.md").unwrap().unwrap(), "by hand\n");
    fs::remove_file(e.dir.join("notes/.git/index.lock")).unwrap();
    assert_eq!(delete().await.0, StatusCode::SEE_OTHER);
    assert!(e.app.vault.read("manual.md").unwrap().is_none());
    assert_eq!(e.git(&["show", "HEAD~1:manual.md"]), "by hand\n");
}

#[tokio::test]
async fn concurrent_writes() {
    let e = env();
    let t = e.token();
    e.create(&t, "projects/a.md", "one").await.unwrap();
    let read = e.tool(&t, "read", json!({ "path": "projects/a.md" })).await.unwrap();
    let version = read.lines().nth(1).unwrap().strip_prefix("version: ").unwrap();
    let write = |text: &str| e.tool(&t, "write", json!({ "path": "projects/a.md", "content": text, "version": version, "summary": "s" }));
    let (a, b) = tokio::join!(write("two"), write("three"));
    assert!(a.is_ok() ^ b.is_ok(), "{a:?} {b:?}");
    assert!(e.create(&t, "projects/a.md", "overwritten").await.is_err());
    assert_eq!(e.git(&["log", "--format=%an", "--", "projects/a.md"]), "test (agent)\ntest (agent)\n");
}

#[tokio::test]
async fn client_disconnects_during_a_write() {
    let e = env();
    let t = e.token();
    let cut = tokio::time::timeout(Duration::from_millis(1), e.create(&t, "projects/a.md", "content")).await;
    assert!(cut.is_err(), "the request should have been cut off");
    let start = Instant::now();
    while e.tool(&t, "read", json!({ "path": "projects/a.md" })).await.is_err() {
        assert!(start.elapsed() < Duration::from_secs(10), "write lost");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(e.git(&["status", "--porcelain"]), "");
}

#[tokio::test]
async fn recovery_after_a_crash() {
    let e = env();
    fs::write(e.dir.join("notes/.git/index.lock"), "").unwrap();
    fs::create_dir_all(e.dir.join("notes/homelab")).unwrap();
    fs::write(e.dir.join("notes/homelab/nas.md"), "# NAS\nzfs").unwrap();
    fs::write(e.dir.join("notes/AGENTS.md"), "my rules\n").unwrap();
    let e2 = Env { dir: e.dir.clone(), app: open(&e.dir) };
    assert_eq!(e2.git(&["status", "--porcelain"]), "");
    let t = e2.token();
    assert!(e2.tool(&t, "search", json!({ "query": "zfs" })).await.unwrap().contains("homelab/nas.md"));
    assert_eq!(e2.app.vault.read("AGENTS.md").unwrap().unwrap(), "my rules\n", "never replaced");
}

#[tokio::test]
async fn failed_write_is_rolled_back() {
    let e = env();
    let t = e.token();
    e.create(&t, "a.md", "before").await.unwrap();
    fs::write(e.dir.join("notes/.git/index.lock"), "").unwrap();
    assert!(e.create(&t, "b.md", "x").await.is_err());
    assert!(e.tool(&t, "edit", json!({ "path": "a.md", "old_text": "before", "new_text": "after", "summary": "s" })).await.is_err());
    fs::remove_file(e.dir.join("notes/.git/index.lock")).unwrap();
    assert!(e.app.vault.read("b.md").unwrap().is_none());
    assert_eq!(e.app.vault.read("a.md").unwrap().unwrap(), "before\n");
}

#[tokio::test]
async fn rights_and_secrets() {
    let e = env();
    let t = e.token();
    for path in ["AGENTS.md", "projects/CLAUDE.md", "templates/project.md", "index.md", "../x.md"] {
        assert!(e.create(&t, path, "x").await.is_err(), "{path}");
    }
    e.create(&t, "a.md", "password: EMPTY").await.unwrap();
    let split = json!({ "path": "a.md", "old_text": "EMPTY", "new_text": "Azerty1234", "summary": "s" });
    assert!(e.tool(&t, "edit", split).await.is_err(), "secret formed with the existing text");
    let reader = e.app.store.create_manual("reader".into(), false).unwrap();
    assert!(e.create(&reader, "b.md", "x").await.is_err());
}

#[tokio::test]
async fn search_and_graph() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "---\ntype: machine\nstatus: active\nsummary: Storage\nalias: [tower]\n---\n# NAS\nthe café").await.unwrap();
    e.create(&t, "homelab/postgres.md", "---\ntype: service\nhosted_on: [\"[[Tower]]\"]\n---\n# Postgres").await.unwrap();
    let done = e.create(&t, "projects/blog.md", "---\ntype: project\nstack: [Rust]\ndepends_on: [\"[[postgres]]\", \"[[redis]]\"]\n---\n# Blog").await.unwrap();
    assert!(done.contains("Links to missing notes: redis"), "{done}");

    let r = e.tool(&t, "related", json!({ "path": "machines/nas.md", "direction": "incoming", "depth": 3 })).await.unwrap();
    assert_eq!(r, "Level 1\n- homelab/postgres.md --hosted_on--> machines/nas.md\nLevel 2\n- projects/blog.md --depends_on--> homelab/postgres.md\n");
    let r = e.tool(&t, "related", json!({ "path": "machines/nas.md", "direction": "outgoing" })).await.unwrap();
    assert_eq!(r, "No relations.\n");

    assert!(e.tool(&t, "search", json!({ "query": "CAFE" })).await.unwrap().contains("machines/nas.md (active, Storage)\n  l.8: the café"));
    assert!(e.tool(&t, "search", json!({ "query": "post blog" })).await.unwrap().contains("projects/blog.md"));
    assert!(e.tool(&t, "search", json!({ "query": "zfs café" })).await.unwrap().starts_with("No note contains every"));
    for odd in ["c++ \"a\" OR *", "NEAR(", "a:b", "-x"] {
        e.tool(&t, "search", json!({ "query": odd })).await.unwrap();
    }
    assert_eq!(e.tool(&t, "list", json!({ "stack": "rust" })).await.unwrap(), "1 note(s)\n- projects/blog.md");
    let index = e.tool(&t, "read", json!({ "path": "index.md" })).await.unwrap();
    assert!(index.contains("## machines (1)") && index.contains("- projects/blog.md → redis"), "{index}");

    // An edited note replaces its previous entries.
    let cut = json!({ "path": "homelab/postgres.md", "old_text": "hosted_on: [\"[[Tower]]\"]", "new_text": "os: linux", "summary": "s" });
    e.tool(&t, "edit", cut).await.unwrap();
    assert_eq!(e.tool(&t, "related", json!({ "path": "machines/nas.md" })).await.unwrap(), "No relations.\n");
}

#[tokio::test]
async fn related_chains_only_dependencies() {
    let e = env();
    let t = e.token();
    // A dependency chain, with mentions going round in a loop over it: nas, service, volume, nas.
    e.create(&t, "machines/nas.md", "# NAS\nSee [[service]].").await.unwrap();
    e.create(&t, "homelab/cluster.md", "---\nhosted_on: [\"[[nas]]\"]\n---\n").await.unwrap();
    e.create(&t, "homelab/service.md", "---\nhosted_on: [\"[[cluster]]\"]\n---\nSee [[volume]].").await.unwrap();
    e.create(&t, "homelab/volume.md", "---\ndepends_on: [\"[[service]]\"]\nrelated_to: [\"[[cluster]]\"]\n---\nSee [[nas]].").await.unwrap();
    // Linked to the machine without depending on it: what depends on these notes is not part of the answer.
    e.create(&t, "projects/diary.md", "About [[nas]].").await.unwrap();
    e.create(&t, "projects/idea.md", "---\nrelated_to: [\"[[nas]]\"]\n---\n").await.unwrap();
    e.create(&t, "projects/app.md", "---\ndepends_on: [\"[[diary]]\", \"[[idea]]\"]\n---\n").await.unwrap();

    let related = async |direction: &str| {
        e.tool(&t, "related", json!({ "path": "machines/nas.md", "direction": direction, "depth": 3 })).await.unwrap()
    };
    let chain = "Level 2\n- homelab/service.md --hosted_on--> homelab/cluster.md\nLevel 3\n- homelab/volume.md --depends_on--> homelab/service.md\n";
    let incoming = "- homelab/cluster.md --hosted_on--> machines/nas.md\n\
                    - homelab/volume.md --mentions--> machines/nas.md\n\
                    - projects/diary.md --mentions--> machines/nas.md\n\
                    - projects/idea.md --related_to--> machines/nas.md\n";
    assert_eq!(related("incoming").await, format!("Level 1\n{incoming}{chain}"));
    let outgoing = "- machines/nas.md --mentions--> homelab/service.md\n";
    assert_eq!(related("outgoing").await, format!("Level 1\n{outgoing}"));
    assert_eq!(related("both").await, format!("Level 1\n{outgoing}{incoming}{chain}"));
}

#[tokio::test]
async fn web_interface() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();
    let text = "# T\n<script>alert(1)</script>\n\n[x](javascript:alert(1)) [y](https://ok.example) [[nas]] [[absent]]\n\na <img src=x onerror=y> b";
    e.create(&t, "projects/été 1.md", text).await.unwrap();
    let get = |path: &'static str| send(private_routes(e.app.clone()), as_owner(path));
    let (status, _, html) = get("/note/projects/%C3%A9t%C3%A9%201.md").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("<script") && !html.contains("<img") && !html.contains("javascript:"), "{html}");
    assert!(html.contains("https://ok.example") && html.contains("/note/machines/nas.md") && html.contains("/?q=absent"), "{html}");
    assert!(get("/").await.2.contains("/note/projects/%C3%A9t%C3%A9%201.md"));
    assert!(get("/?q=nas").await.2.contains("machines/nas.md"));
    assert!(get("/edit?template=project").await.2.contains("type: project"));

    let csrf = crate::pages::csrf(&e.app);
    let version = crate::util::content_version("# NAS\n");
    let save = |content: &str| send(private_routes(e.app.clone()), post("/edit", FORM, form(&[("csrf", &csrf), ("path", "machines/nas.md"), ("version", &version), ("content", content)])));
    assert_eq!(save("# NAS\r\nline\r\n").await.0, StatusCode::SEE_OTHER);
    assert_eq!(e.app.vault.read("machines/nas.md").unwrap().unwrap(), "# NAS\nline\n");
    let (status, _, html) = save("text to keep").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("has changed") && html.contains("text to keep"));
}

#[tokio::test]
async fn mcp_protocol() {
    let e = env();
    let t = e.token();
    let (_, v) = e.rpc(&t, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    let (_, v) = e.rpc(&t, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 9);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "list", "arguments": {},
        "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } });
    let modern = |name: &str| Request::post("/mcp").header("authorization", format!("Bearer {t}")).header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call").header("mcp-name", name).body(Body::from(body.to_string())).unwrap();
    let (status, _, text) = send(public_routes(e.app.clone()), modern("list")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("\"resultType\":\"complete\""));
    assert_eq!(send(public_routes(e.app.clone()), modern("read")).await.0, StatusCode::BAD_REQUEST);
}

/// Read-only agents never open AGENTS.md: the honesty rule must come with the handshake.
#[tokio::test]
async fn both_generations_send_the_instructions() {
    let e = env();
    let t = e.token();
    let (_, legacy) = e.rpc(&t, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).await;
    let discover = json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {
        "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } });
    let request = Request::post("/mcp").header("authorization", format!("Bearer {t}")).header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "server/discover").body(Body::from(discover.to_string())).unwrap();
    let (_, _, text) = send(public_routes(e.app.clone()), request).await;
    let modern: Value = serde_json::from_str(&text).unwrap();
    for v in [legacy, modern] {
        let sent = v["result"]["instructions"].as_str().unwrap_or_else(|| panic!("{v}"));
        for rule in ["say what they do not cover", "assumed values", "does not come from the notes"] {
            assert!(sent.contains(rule), "missing {rule:?} in {sent:?}");
        }
    }
}

/// A benchmark, not a test: `cargo test --release -- --ignored --nocapture benchmark`.
#[tokio::test]
#[ignore]
async fn benchmark() {
    let dir = std::env::temp_dir().join(format!("proust-brain-test-{}", random_secret()));
    for i in 0..10_000 {
        let folder = dir.join(format!("notes/projects/{}", i % 50));
        fs::create_dir_all(&folder).unwrap();
        let text = format!("---\ntype: project\nstatus: active\nsummary: Note {i}\ndepends_on: [\"[[f{}]]\"]\n---\n# F{i}\n{}", i / 3, format!("word{} network disk service filler text\n", i % 97).repeat(60));
        fs::write(folder.join(format!("f{i}.md")), text).unwrap();
    }
    let start = Instant::now();
    let e = Env { app: open(&dir), dir };
    println!("first startup: {:?}", start.elapsed());
    let start = Instant::now();
    let e = Env { app: open(&e.dir), dir: e.dir.clone() };
    println!("next startup: {:?}", start.elapsed());
    let t = e.token();
    for (name, args) in [
        ("search", json!({ "query": "word42 disk" })),
        ("related", json!({ "path": "projects/0/f0.md", "depth": 3 })),
        ("read", json!({ "path": "index.md" })),
        ("write", json!({ "path": "projects/x.md", "content": "# X", "summary": "s" })),
    ] {
        let start = Instant::now();
        e.tool(&t, name, args).await.unwrap();
        println!("{name}: {:?}", start.elapsed());
    }
    println!("index: {} MB", fs::metadata(e.dir.join("index.db")).unwrap().len() / 1_000_000);
}

#[tokio::test]
async fn unclosed_front_matter_is_refused() {
    let e = env();
    let t = e.token();
    let refused = e.create(&t, "a.md", "---\nstatus: active\n# A").await.unwrap_err();
    assert!(refused.contains("never closed") && refused.contains("---"), "{refused}");
    assert!(e.app.vault.read("a.md").unwrap().is_none());
    e.create(&t, "a.md", "---\nstatus: active\n---\n# A").await.unwrap();
    let cut = json!({ "path": "a.md", "old_text": "---\n# A", "new_text": "# A", "summary": "s" });
    assert!(e.tool(&t, "edit", cut).await.unwrap_err().contains("never closed"));
}

#[tokio::test]
async fn unknown_parameters_are_refused() {
    let e = env();
    let t = e.token();
    e.create(&t, "projects/a.md", "# A").await.unwrap();
    for (name, mut args) in [
        ("search", json!({ "query": "a" })),
        ("list", json!({})),
        ("read", json!({ "path": "projects/a.md" })),
        ("related", json!({ "path": "projects/a.md" })),
        ("edit", json!({ "path": "projects/a.md", "old_text": "# A", "new_text": "# B", "summary": "test" })),
        ("write", json!({ "path": "projects/b.md", "content": "# B", "summary": "test" })),
    ] {
        args["dossier"] = json!("essai");
        let refusal = e.tool(&t, name, args).await.unwrap_err();
        assert!(refusal.starts_with("Unknown parameter: dossier. Accepted: "), "{name}: {refusal}");
    }
    let refusal = e.tool(&t, "list", json!({ "dossier": "essai" })).await.unwrap_err();
    assert_eq!(refusal, "Unknown parameter: dossier. Accepted: folder, importance, stack, status, type.");
    assert!(e.tool(&t, "read", json!({ "path": "projects/b.md" })).await.is_err(), "a refused write changes nothing");
    assert!(e.tool(&t, "read", json!({ "path": "projects/a.md" })).await.unwrap().contains("# A"), "a refused edit changes nothing");
}

/// Serves a router on a free loopback port, with a given connection cap.
async fn listen(router: Router, connections: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, router, connections, std::future::pending()));
    addr
}

async fn open_with(addr: SocketAddr, sent: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(sent.as_bytes()).await.unwrap();
    stream
}

/// Everything the server sends until it closes the connection, or `None` if it is still open after `limit`.
async fn until_closed(stream: &mut TcpStream, limit: Duration) -> Option<String> {
    let mut received = Vec::new();
    let read = tokio::time::timeout(limit, stream.read_to_end(&mut received)).await.ok()?;
    // A reset also closes the connection.
    let _ = read;
    Some(String::from_utf8_lossy(&received).into_owned())
}

fn head(path: &str, extra: &str, length: usize) -> String {
    format!("POST {path} HTTP/1.1\r\nhost: c\r\nconnection: close\r\n{extra}content-length: {length}\r\n\r\n")
}

/// On the real clock: a paused one jumps to the deadline whenever a packet is still in flight.
#[tokio::test]
async fn incomplete_requests_are_closed_within_30_seconds() {
    let env = env();
    let public = listen(public_routes(env.app.clone()), 16).await;
    let private = listen(private_routes(env.app.clone()), 16).await;
    let bearer = format!("authorization: Bearer {}\r\n", env.token());
    let form = format!("content-type: {FORM}\r\nx-authentik-username: moi\r\n");
    let cases = [
        (public, String::new()),
        (public, "POST /mcp HTTP/1.1\r\nhost: c\r\n".into()),
        (public, head("/mcp", &bearer, 100) + "{"),
        (public, head("/oauth/register", "content-type: application/json\r\n", 100) + "{"),
        (public, head("/oauth/token", &form, 100) + "a"),
        (public, "GET /healthz HTTP/1.1\r\nhost: c\r\n\r\n".into()),
        (private, String::new()),
        (private, "GET / HTTP/1.1\r\n".into()),
        (private, head("/edit", &form, 100) + "a"),
    ];
    // Below 30 seconds, which is also hyper's own header timeout: that one must not satisfy the test.
    let limit = Duration::from_secs(28);
    let mut waiting = JoinSet::new();
    for (addr, sent) in cases {
        waiting.spawn(async move {
            let mut stream = open_with(addr, &sent).await;
            assert!(until_closed(&mut stream, limit).await.is_some(), "still open: {sent:?}");
        });
    }
    waiting.join_all().await;
}

#[tokio::test]
async fn mcp_checks_the_token_before_reading_the_body() {
    let env = env();
    let public = listen(public_routes(env.app.clone()), 4).await;
    for authorization in ["", "authorization: Bearer proust_unknown\r\n"] {
        let mut stream = open_with(public, &head("/mcp", authorization, 1000)).await;
        let answer = until_closed(&mut stream, Duration::from_secs(5)).await.expect("waited for the body");
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
    }
}

#[tokio::test]
async fn open_connections_are_capped_per_port() {
    let env = env();
    let public = listen(public_routes(env.app.clone()), 2).await;
    let private = listen(private_routes(env.app.clone()), 2).await;
    let get = "GET /healthz HTTP/1.1\r\nhost: c\r\nconnection: close\r\n\r\n";
    let held = [open_with(public, "").await, open_with(public, "").await];
    let mut extra = open_with(public, get).await;
    assert!(until_closed(&mut extra, Duration::from_millis(500)).await.is_none(), "served above the cap");

    let owner = "GET / HTTP/1.1\r\nhost: c\r\nconnection: close\r\nx-authentik-username: moi\r\n\r\n";
    let mut stream = open_with(private, owner).await;
    let answer = until_closed(&mut stream, Duration::from_secs(5)).await.expect("private port unreachable");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    drop(held);
    assert!(until_closed(&mut extra, Duration::from_secs(5)).await.is_some_and(|a| a.ends_with("ok")));
}

/// One request on a kept-alive connection; returns the status line and the body.
async fn exchange(stream: &mut BufReader<TcpStream>, request: String) -> (String, String) {
    stream.write_all(request.as_bytes()).await.unwrap();
    let (mut status, mut length) = (String::new(), 0);
    stream.read_line(&mut status).await.unwrap();
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        if let Some(value) = line.strip_prefix("content-length: ") {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    (status, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn a_client_calls_the_six_tools_over_one_connection() {
    let env = env();
    let token = env.token();
    let addr = listen(public_routes(env.app.clone()), 4).await;
    let mut stream = BufReader::new(TcpStream::connect(addr).await.unwrap());
    let large = "x".repeat(200 * 1024);
    let calls = [
        ("write", json!({ "path": "projects/a.md", "content": "---\nsummary: a\n---\nalpha\n", "summary": "test" })),
        ("edit", json!({ "path": "projects/a.md", "old_text": "alpha", "new_text": "beta", "summary": "test" })),
        ("read", json!({ "path": "projects/a.md" })),
        ("search", json!({ "query": "beta" })),
        ("list", json!({})),
        ("related", json!({ "path": "projects/a.md", "padding": large })),
    ];
    for (name, args) in calls {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }).to_string();
        let request = format!("POST /mcp HTTP/1.1\r\nhost: c\r\nauthorization: Bearer {token}\r\ncontent-length: {}\r\n\r\n{call}", call.len());
        let (status, body) = exchange(&mut stream, request).await;
        assert!(status.starts_with("HTTP/1.1 200"), "{name}: {status}");
        // `related` is sent with an argument it does not know, to carry a large body.
        assert!(name == "related" || body.contains("\"isError\":false"), "{name}: {body}");
    }
}

/// One sample per recognisable format, built at runtime so that no scanner takes them for real.
fn secret_samples() -> Vec<String> {
    vec![
        format!("token proust_{}x", "Ab1".repeat(14)),
        format!("Authorization: Bearer {}", "a1B2c3D4".repeat(5)),
        format!("AWS_SECRET_ACCESS_KEY={}", ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].join("/")),
        format!("password: {}", ["Ab3", "xY9kLm2Qp"].join("/")),
        "password: CorrectHorseBattery".into(),
        "SECRET_KEY=a8f3kd9s0dkf3j4h".into(),
        format!("AIza{}", "Sy1a2B3c4".repeat(4)),
        format!("sk_live_{}", "4eC39HqLyjWZ".repeat(2)),
        format!("npm_{}", "a1B2".repeat(9)),
        format!("123456789:AAH{}", "a1B2".repeat(8)),
        "le mot de passe est Azerty1234".into(),
        "the password is Azerty1234".into(),
        "password Azerty1234".into(),
        "password-Azerty1234".into(),
    ]
}

/// Ordinary notes: they talk about secrets, or say where one is stored.
const ORDINARY: &[&str] = &[
    "The password is stored in Vaultwarden, under homelab.",
    "Le mot de passe est dans le gestionnaire de mots de passe.",
    "Le mot de passe est rangé dans Vaultwarden (dossier Homelab).",
    "Mot de passe : voir KeePassXC",
    "password: KeePassXC",
    "Password: managed by Bitwarden",
    "password: Vaultwarden/Homelab/NAS",
    "token: secret/homelab/app1",
    "api_key: op://homelab/nas/api-key",
    "SECRET_KEY_FILE=/run/secrets/django_key",
    "SECRET_KEY=/run/secrets/key1",
    "AWS_SECRET_ACCESS_KEY is read from ~/.aws/credentials",
    "password: ${DB_PASSWORD1}",
    "Authorization: Bearer $PROUST_BRAIN_TOKEN",
    "\"Authorization\": \"Bearer {env:PROUST_BRAIN_TOKEN}\"",
    "Send the header Authorization: Bearer <token>.",
    "Bearer authentication is required.",
    "Set PROUST_BRAIN_TOKEN in the shell profile.",
    "The token expires after 3600 seconds.",
    "Les jetons et mots de passe sont renouvelés chaque année.",
    "Password authentication is disabled on the NAS; use SSH keys.",
    "The password policy requires 12 characters.",
    "PasswordAuthentication no",
    "Le token GitHub est dans le trousseau du portable.",
    "npm_config_cache=/var/cache/npm",
    "token: GoogleSecretManager",
    "password: Vaultwarden/Homelab/Server1",
    "token: Vaultwarden/Homelab/Server1",
    "Password Argon2id is used for the local accounts.",
    "Unlock the vault with your password 1Password keeps the rest.",
];

#[tokio::test]
async fn secrets_are_refused_in_content_path_and_summary() {
    let e = env();
    let t = e.token();
    for (i, secret) in secret_samples().iter().enumerate() {
        let content = e.create(&t, &format!("projects/c{i}.md"), &format!("{secret}\n")).await;
        assert!(content.is_err_and(|m| m.contains("secret")), "content: {secret}");
        let summary = e.tool(&t, "write", json!({ "path": format!("projects/s{i}.md"), "content": "x\n", "summary": secret })).await;
        assert!(summary.is_err_and(|m| m.contains("secret")), "summary: {secret}");
        assert!(e.create(&t, &format!("projects/{secret}.md"), "x\n").await.is_err(), "path: {secret}");
    }
    let folder = e.create(&t, "password Azerty1234/note.md", "x\n").await;
    assert!(folder.is_err_and(|m| m.contains("secret")), "folder name");
    // The commit message turns line breaks and tabs into spaces: what is committed is checked.
    for gap in ["\n", "\t", "\r\n"] {
        for summary in [format!("password:{gap}Azerty1234"), format!("password{gap}Azerty1234"), format!("Bearer{gap}{}", "a1B2c3D4".repeat(5))] {
            let done = e.tool(&t, "write", json!({ "path": "projects/gap.md", "content": "x\n", "summary": summary })).await;
            assert!(done.is_err_and(|m| m.contains("secret")), "summary: {summary:?}");
        }
    }
    let long = format!("{} password Azerty1234", "a".repeat(190));
    assert!(e.tool(&t, "write", json!({ "path": "projects/long.md", "content": "x\n", "summary": long })).await.is_err(), "truncated summary");
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]).trim(), "1", "only the seed commit");
}

#[tokio::test]
async fn ordinary_sentences_about_secrets_are_accepted() {
    let e = env();
    let t = e.token();
    for (i, sentence) in ORDINARY.iter().enumerate() {
        let done = e.tool(&t, "write", json!({ "path": format!("projects/o{i}.md"), "content": format!("{sentence}\n"), "summary": sentence })).await;
        assert!(done.is_ok(), "{sentence}: {done:?}");
    }
    for path in ["projects/password rotation.md", "projects/reset-password-procedure.md", "homelab/token-ring.md"] {
        e.create(&t, path, "x\n").await.unwrap();
    }
}

#[tokio::test]
async fn a_note_saying_where_a_secret_is_stored_can_be_edited() {
    let e = env();
    let t = e.token();
    let text = "# NAS\npassword: Vaultwarden/Homelab/Server1\ntoken: Vaultwarden/Homelab/NAS-02\n\
        Password Argon2id on this host.\nThe admin password 1Password holds.\nStatus: old\n";
    // Written to the vault directly: the note was there before the check.
    e.app.vault.write("machines/nas.md", "owner", "seed", |_| Ok(text.into())).unwrap();
    let change = json!({ "path": "machines/nas.md", "old_text": "Status: old", "new_text": "Status: new", "summary": "status" });
    e.tool(&t, "edit", change).await.unwrap();

    let current = e.app.vault.read("machines/nas.md").unwrap().unwrap();
    let version = crate::util::content_version(&current);
    let content = current.replace("Status: new", "Status: newer");
    let csrf = crate::pages::csrf(&e.app);
    let body = form(&[("csrf", &csrf), ("path", "machines/nas.md"), ("version", &version), ("content", &content)]);
    assert_eq!(send(private_routes(e.app.clone()), post("/edit", FORM, body)).await.0, StatusCode::SEE_OTHER);
    assert_eq!(e.app.vault.read("machines/nas.md").unwrap().unwrap(), content);
}

/// Every file and folder of the notes, and the index, without any right for group or others.
fn assert_private(data: &Path) {
    let mut left = vec![data.join("notes"), data.join("index.db")];
    while let Some(path) = left.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o077, 0, "{}", path.display());
        if meta.is_dir() {
            left.extend(fs::read_dir(&path).unwrap().map(|f| f.unwrap().path()));
        }
    }
}

fn open_up(path: &Path) {
    let dir = path.is_dir();
    fs::set_permissions(path, fs::Permissions::from_mode(if dir { 0o755 } else { 0o644 })).unwrap();
    if dir {
        fs::read_dir(path).unwrap().for_each(|f| open_up(&f.unwrap().path()));
    }
}

#[tokio::test]
async fn notes_and_index_are_private_on_new_and_existing_volumes() {
    let e = env();
    let t = e.token();
    e.create(&t, "projects/sub/a.md", "# A\n").await.unwrap();
    assert_private(&e.dir);
    open_up(&e.dir.join("notes"));
    open_up(&e.dir.join("index.db"));
    let again = Env { app: open(&e.dir), dir: e.dir.clone() };
    assert_private(&again.dir);
}

#[tokio::test]
async fn removing_the_history_purges_a_secret() {
    let e = env();
    let t = e.token();
    fs::write(e.dir.join("notes/leak.md"), "hunter-two-was-here\n").unwrap();
    let e2 = Env { app: open(&e.dir), dir: e.dir.clone() };
    let version = crate::util::content_version("hunter-two-was-here\n");
    e2.tool(&t, "write", json!({ "path": "leak.md", "content": "clean\n", "version": version, "summary": "fix" })).await.unwrap();
    assert!(e2.git(&["log", "-p"]).contains("hunter-two"));
    // The procedure of the README.
    fs::remove_dir_all(e2.dir.join("notes/.git")).unwrap();
    let e3 = Env { app: open(&e.dir), dir: e.dir.clone() };
    assert!(!e3.git(&["log", "-p", "--all"]).contains("hunter-two"));
    assert_eq!(e3.git(&["rev-list", "--count", "--all"]).trim(), "1");
}

#[tokio::test]
async fn over_long_queries_are_refused() {
    let env = env();
    let token = env.token();
    env.create(&token, "projects/a.md", "# Alpha\nbackup of the nas\n").await.unwrap();
    let search = async |query: String| env.tool(&token, "search", json!({ "query": query })).await;
    let many_words: Vec<String> = (0..2000).map(|i| format!("w{i}")).collect();
    for query in [many_words.join(" "), "nas ".repeat(200_000), "a".repeat(900_000)] {
        let start = Instant::now();
        let refusal = search(query).await.unwrap_err();
        assert!(refusal.contains("Query too long") && refusal.contains("few keywords"), "{refusal}");
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    }
    // A repeated word counts once.
    assert!(search("nas NAS ".repeat(20)).await.unwrap().contains("projects/a.md"));
}

/// CPU time used by this thread: unlike a clock, a busy machine barely moves it.
fn cpu_time() -> Duration {
    let stat = fs::read_to_string("/proc/thread-self/schedstat").unwrap();
    Duration::from_nanos(stat.split_whitespace().next().unwrap().parse().unwrap())
}

#[tokio::test]
async fn large_front_matter_is_read_in_linear_time() {
    let env = env();
    let fill = |head: &str, line: &str| format!("---\n{head}{}---\n", line.repeat((250 * 1024 - head.len()) / line.len()));
    let long_key = format!("{}:\n", "k".repeat(120 * 1024));
    // Already on disk, as written before the parser was linear.
    fs::create_dir_all(env.dir.join("notes/projects")).unwrap();
    for (name, content) in [
        ("plain", fill("summary: a\n", " a\n")),
        ("quoted", fill("summary: \"a\n", " a\n")),
        ("items", fill(&long_key, "- a\n")),
        ("links", format!("---\n{long_key}{}---\n", (0..10_000).map(|i| format!("- [[n{i}]]\n")).collect::<String>())),
    ] {
        fs::write(env.dir.join(format!("notes/projects/{name}.md")), content).unwrap();
    }
    // The index is rebuilt from the notes at startup, on this thread: it parses all four.
    // In a debug build: about 1.5 s when linear, 12 s when a long key is copied for each link,
    // minutes when a continued value is read again for each line. 5 s leaves room on both sides.
    let start = cpu_time();
    let app = open(&env.dir);
    let used = cpu_time() - start;
    assert!(used < Duration::from_secs(5), "{used:?}");
    // Pages are built on another thread, so only a clock can time them: about 0.2 s each. The
    // parser is already judged above, so this limit only catches a page that hardly ever comes.
    for name in ["plain", "quoted", "items", "links"] {
        let start = Instant::now();
        let (status, _, _) = send(private_routes(app.clone()), as_owner(&format!("/note/projects/{name}.md"))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(start.elapsed() < Duration::from_secs(20), "{name}: {:?}", start.elapsed());
    }
}

/// A `client_id` as issued before names were cleaned: signed, with the name left as it came.
fn old_client_id(app: &App, name: &str, redirect: &str) -> String {
    let payload = crate::util::b64(json!({ "n": name, "r": [redirect] }).to_string().as_bytes());
    format!("{payload}.{}", crate::util::sign(&app.store.key, "client", &payload))
}

fn authorization_query(client: &str) -> String {
    form(&[("response_type", "code"), ("client_id", client), ("code_challenge", &sha256_b64(VERIFIER)), ("code_challenge_method", "S256")])
}

async fn register(app: &Arc<App>, name: &str, redirect: &str) -> Value {
    let meta = json!({ "client_name": name, "redirect_uris": [redirect] }).to_string();
    let (status, _, text) = send(public_routes(app.clone()), post("/oauth/register", "application/json", meta)).await;
    assert_eq!(status, StatusCode::CREATED, "{redirect}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn consent_shows_the_whole_destination() {
    let e = env();
    let consent = async |redirect: &str| {
        let client = register(&e.app, "Claude", redirect).await["client_id"].as_str().unwrap().to_string();
        let path = format!("/oauth/consent?{}", authorization_query(&client));
        let (status, _, page) = send(private_routes(e.app.clone()), as_owner(&path)).await;
        assert_eq!(status, StatusCode::OK, "{redirect}");
        page
    };
    let long = format!("{}.{}.example", "a".repeat(60), "b".repeat(60));
    let page = consent(&format!("https://{long}/cb")).await;
    assert!(page.contains(&format!("<strong>{long}</strong>")), "{page}");
    assert!(page.contains(".box,li{overflow-wrap:anywhere}"), "a long address must wrap: {page}");
    assert!(!page.contains("This computer"), "{page}");
    for local in ["http://localhost:5000/cb", "http://127.0.0.1/cb", "http://[::1]:80/cb", "https://localhost./cb", "https://127.0.0.2/cb"] {
        assert!(consent(local).await.contains("<strong>This computer</strong>"), "{local}");
    }
    assert!(!consent("https://localhost.example/cb").await.contains("This computer"));
}

#[tokio::test]
async fn agent_names_are_cleaned() {
    let e = env();
    let dirty = "Bob\u{202e}\u{200b}\u{2028}<b@x.example>\u{e0041}\n";
    let clean = "Bob b@x.example";
    let registered = register(&e.app, dirty, "https://claude.example/cb").await;
    assert_eq!(registered["client_name"], clean);
    assert_eq!(register(&e.app, "\u{200b}<>", "https://claude.example/cb").await["client_name"], "Agent");

    // A client registered before still connects, under its cleaned name.
    let client = old_client_id(&e.app, dirty, "https://claude.example/cb");
    let query = authorization_query(&client);
    let (status, _, page) = send(private_routes(e.app.clone()), as_owner(&format!("/oauth/consent?{query}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!("value=\"{clean}\"")), "{page}");

    // Typed by the owner, at consent and for a manual token.
    let csrf = crate::pages::csrf(&e.app);
    let body = form(&[("q", &query), ("csrf", &csrf), ("name", dirty), ("rights", "write"), ("choice", "yes")]);
    let (status, r, _) = send(private_routes(e.app.clone()), post("/oauth/consent", FORM, body)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let back = url::Url::parse(r.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    let code = back.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();
    let (status, t) = e.token_call(&[("grant_type", "authorization_code"), ("client_id", &client), ("code", &code), ("code_verifier", VERIFIER)]).await;
    assert_eq!(status, StatusCode::OK);
    e.create(t["access_token"].as_str().unwrap(), "a.md", "# A").await.unwrap();
    assert_eq!(e.git(&["log", "-1", "--format=%an|%ae"]), format!("{clean} (agent)|agent@proust-brain.invalid\n"));
    let body = form(&[("csrf", &csrf), ("name", dirty), ("rights", "read")]);
    assert_eq!(send(private_routes(e.app.clone()), post("/agents/token", FORM, body)).await.0, StatusCode::OK);
    assert_eq!(e.app.store.list().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), [clean, clean]);

    // A connection saved before is cleaned when it is loaded.
    e.app.store.create_manual(dirty.into(), true).unwrap();
    let reopened = open(&e.dir);
    assert!(reopened.store.list().iter().all(|c| c.name == clean));
}

#[tokio::test]
async fn nothing_leaves_the_site_before_the_owner_decides() {
    let e = env();
    let client = register(&e.app, "Claude", "https://claude.example/cb").await["client_id"].as_str().unwrap().to_string();
    let good = authorization_query(&client);
    let bad = [
        form(&[("client_id", &client), ("response_type", "nope")]),
        form(&[("client_id", &client), ("response_type", "code")]),
        format!("{good}&resource=https%3A%2F%2Felsewhere.example"),
    ];
    for query in bad {
        for (router, path) in [(public_routes(e.app.clone()), "authorize"), (private_routes(e.app.clone()), "consent")] {
            let (status, r, _) = send(router, as_owner(&format!("/oauth/{path}?{query}"))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {query}");
            assert!(!r.headers().contains_key(header::LOCATION), "{path} {query}");
        }
    }
    let (status, r, _) = send(public_routes(e.app.clone()), as_owner(&format!("/oauth/authorize?{good}"))).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(r.headers()[header::LOCATION].to_str().unwrap().starts_with("https://c.example/oauth/consent?"));
}

async fn private_page(e: &Env, path: &str) -> String {
    send(private_routes(e.app.clone()), as_owner(path)).await.2
}

fn style_of(page: &str) -> &str {
    page.split_once("<style>").unwrap().1.split_once("</style>").unwrap().0
}

#[tokio::test]
async fn pages_are_styled_without_anything_external() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();
    let client = register(&e.app, "Claude", "https://claude.example/cb").await["client_id"].as_str().unwrap().to_string();
    let consent = format!("/oauth/consent?{}", authorization_query(&client));
    let paths = ["/", "/?q=nas", "/note/machines/nas.md", "/edit?path=machines/nas.md", "/delete?path=machines/nas.md", "/agents", &consent, "/note/no.md"];
    for path in paths {
        let (status, r, page) = send(private_routes(e.app.clone()), as_owner(path)).await;
        assert_eq!(
            r.headers()[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
            "{path} {status}"
        );
        assert!(page.contains("<header>") && page.contains("<nav") && page.contains("<main>"), "{path}: {page}");
        assert!(!page.contains("<script") && !page.contains("<link") && !page.contains(" style="), "{path}: {page}");
        let css = style_of(&page);
        assert!(css.len() < 5000, "{}", css.len());
        assert!(!css.contains("url(") && !css.contains("@import"));
        assert!(css.contains("prefers-color-scheme:dark") && css.contains(":focus-visible"), "{css}");
    }
}

#[tokio::test]
async fn navigation_marks_the_current_page_and_actions_stand_out() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();

    assert!(private_page(&e, "/").await.contains("<a href=\"/\" aria-current=\"page\">Notes</a>"));
    let note = private_page(&e, "/note/machines/nas.md").await;
    assert!(note.contains("<a href=\"/\" aria-current=\"true\">Notes</a>"), "{note}");
    assert!(note.contains("class=\"button\">Edit</a>") && note.contains("class=\"button danger\">Delete</a>"), "{note}");
    let delete = private_page(&e, "/delete?path=machines/nas.md").await;
    assert!(delete.contains("<button class=\"danger\">Delete</button>") && delete.contains("class=\"button secondary\">Cancel</a>"), "{delete}");
    let agents = private_page(&e, "/agents").await;
    assert!(agents.contains("<a href=\"/agents\" aria-current=\"page\">Agents</a>") && !agents.contains("<a href=\"/\" aria-current"), "{agents}");
    assert!(agents.contains("class=\"danger\">Revoke</button>"), "{agents}");

    let client = register(&e.app, "Claude", "https://claude.example/cb").await["client_id"].as_str().unwrap().to_string();
    let consent = private_page(&e, &format!("/oauth/consent?{}", authorization_query(&client))).await;
    assert!(consent.contains("value=\"yes\">Allow</button>") && consent.contains("value=\"no\" class=\"secondary\">Deny</button>"), "{consent}");
}

const LEVELS: &str = "importance: high, normal or low";

fn levelled(level: &str) -> String {
    format!("---\nstatus: active\nimportance: {level}\nsummary: Invented\n---\n# Note\nzebra")
}

#[tokio::test]
async fn unknown_importance_is_refused_on_write() {
    let e = env();
    let t = e.token();
    for (i, level) in ["high", "normal", "low", "", "\"low\" # why"].iter().enumerate() {
        e.create(&t, &format!("ok-{i}.md"), &levelled(level)).await.unwrap();
    }
    for level in ["urgent", "High", "[high, low]", "[[low]]"] {
        let refused = e.create(&t, "projects/a.md", &levelled(level)).await.unwrap_err();
        assert!(refused.contains(LEVELS), "{level}: {refused}");
    }
    assert!(e.app.vault.read("projects/a.md").unwrap().is_none());

    let edit = json!({ "path": "ok-0.md", "old_text": "importance: high", "new_text": "importance: urgent", "summary": "s" });
    assert!(e.tool(&t, "edit", edit).await.unwrap_err().contains(LEVELS));
    assert_eq!(e.app.vault.read("ok-0.md").unwrap().unwrap(), levelled("high") + "\n");

    let body = form(&[("csrf", &crate::pages::csrf(&e.app)), ("path", "web.md"), ("version", ""), ("content", &levelled("urgent"))]);
    let (status, _, page) = send(private_routes(e.app.clone()), post("/edit", FORM, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains(LEVELS), "{page}");
    assert!(e.app.vault.read("web.md").unwrap().is_none());
}

#[tokio::test]
async fn unknown_importance_on_disk_counts_as_normal() {
    let e = env();
    fs::write(e.dir.join("notes/old.md"), levelled("urgent")).unwrap();
    let e2 = Env { dir: e.dir.clone(), app: open(&e.dir) };
    let t = e2.token();
    assert!(e2.tool(&t, "read", json!({ "path": "old.md" })).await.unwrap().contains("importance: urgent"));
    for (name, args) in [("list", json!({ "importance": "normal" })), ("search", json!({ "query": "zebra", "importance": "normal" }))] {
        let found = e2.tool(&t, name, args).await.unwrap();
        assert!(found.contains("- old.md (active, Invented)"), "{name}: {found}");
    }
    assert_eq!(e2.tool(&t, "list", json!({ "importance": "high" })).await.unwrap(), "No notes.");
}

#[tokio::test]
async fn importance_is_filtered_and_shown() {
    let e = env();
    let t = e.token();
    e.create(&t, "high.md", &levelled("high")).await.unwrap();
    e.create(&t, "normal.md", &levelled("normal")).await.unwrap();
    e.create(&t, "none.md", "---\nstatus: active\nsummary: Invented\n---\n# Note\nzebra").await.unwrap();
    e.create(&t, "low.md", &levelled("low").replace("active", "paused")).await.unwrap();

    for query in [None, Some("zebra")] {
        let name = if query.is_some() { "search" } else { "list" };
        let call = async |mut args: Value| {
            if let Some(q) = query {
                args["query"] = q.into();
            }
            e.tool(&t, name, args).await.unwrap()
        };
        let paths = |out: &str| {
            let mut found: Vec<String> = out.lines().filter_map(|l| l.strip_prefix("- ")?.split(' ').next().map(Into::into)).collect();
            found.sort();
            found
        };
        assert_eq!(paths(&call(json!({ "importance": "high" })).await), ["high.md"], "{name}");
        assert_eq!(paths(&call(json!({ "importance": "low" })).await), ["low.md"], "{name}");
        assert_eq!(paths(&call(json!({ "importance": "normal" })).await), ["none.md", "normal.md"], "{name}");
        assert_eq!(paths(&call(json!({})).await).len(), 4, "{name}");
        assert_eq!(paths(&call(json!({ "importance": "low", "status": "paused" })).await), ["low.md"], "{name}");
        let both = call(json!({ "importance": "high", "status": "paused" })).await;
        assert!(paths(&both).is_empty(), "{name}: {both}");
    }

    let index = e.tool(&t, "read", json!({ "path": "index.md" })).await.unwrap();
    for out in [e.tool(&t, "list", json!({})).await.unwrap(), index] {
        assert!(out.contains("- high.md (active, importance: high, Invented)"), "{out}");
        assert!(out.contains("- low.md (paused, importance: low, Invented)"), "{out}");
        assert!(out.contains("- normal.md (active, Invented)"), "{out}");
        assert!(!out.contains("importance: normal"), "{out}");
    }
    for path in ["/", "/?q=zebra"] {
        let page = private_page(&e, path).await;
        assert!(page.contains("(active, importance: high)") && page.contains("(paused, importance: low)"), "{path}: {page}");
        assert!(page.contains("normal.md</a> (active)<br>"), "{path}: {page}");
        assert!(!page.contains("importance: normal"), "{path}");
    }
}

#[tokio::test]
async fn seeded_rules_and_templates_explain_importance() {
    let e = env();
    let rules = e.app.vault.read("AGENTS.md").unwrap().unwrap();
    for level in ["`high`", "`normal`", "`low`"] {
        assert!(rules.contains(level), "{level}");
    }
    let t = e.token();
    for name in ["project", "service", "machine"] {
        let template = e.app.vault.read(&format!("templates/{name}.md")).unwrap().unwrap();
        assert!(template.contains("\nimportance:"), "{name}");
        e.create(&t, &format!("{name}.md"), &template).await.unwrap();
    }
    assert!(!e.tool(&t, "list", json!({})).await.unwrap().contains("importance"));
}

/// The daily totals as stored: note, reader (empty for the owner), count.
fn opens(e: &Env) -> Vec<(String, String, u32)> {
    let db = rusqlite::Connection::open(e.dir.join("stats.db")).unwrap();
    let mut rows = db.prepare("SELECT path, reader, count FROM opens ORDER BY path, reader, day").unwrap();
    rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn row(path: &str, reader: &str, count: u32) -> (String, String, u32) {
    (path.into(), reader.into(), count)
}

/// Moves the recorded openings of a note into the past.
fn age(e: &Env, path: &str, days: u64) {
    let db = rusqlite::Connection::open(e.dir.join("stats.db")).unwrap();
    db.execute("UPDATE opens SET day = day - ?1 WHERE path = ?2", rusqlite::params![days as u32, path]).unwrap();
}

fn days_ago(days: u64) -> String {
    date(now() - days * 86_400)
}

async fn read(e: &Env, token: &str, path: &str) -> Result<String, String> {
    e.tool(token, "read", json!({ "path": path })).await
}

#[tokio::test]
async fn only_opened_notes_are_counted() {
    let e = env();
    let t = e.token();
    let reader = e.app.store.create_manual("sweeper".into(), false).unwrap();
    e.create(&t, "a.md", "---\nrelated: [\"[[b]]\"]\n---\n# A\nzebra").await.unwrap();
    e.create(&t, "b.md", "# B\nzebra").await.unwrap();
    assert!(opens(&e).is_empty(), "writing is not opening");
    let commits = e.git(&["rev-list", "--count", "HEAD"]);

    e.tool(&t, "search", json!({ "query": "zebra" })).await.unwrap();
    e.tool(&t, "list", json!({})).await.unwrap();
    e.tool(&t, "related", json!({ "path": "a.md" })).await.unwrap();
    read(&e, &t, "index.md").await.unwrap();
    read(&e, &t, "absent.md").await.unwrap_err();
    read(&e, &t, "../a.md").await.unwrap_err();
    e.tool(&t, "read", json!({ "path": "a.md", "extra": 1 })).await.unwrap_err();
    for path in ["/", "/?q=zebra", "/edit?path=a.md", "/delete?path=a.md", "/note/absent.md", "/note/index.md", "/usage"] {
        send(private_routes(e.app.clone()), as_owner(path)).await;
    }
    let anonymous = Request::get("/note/a.md").body(Body::empty()).unwrap();
    assert_eq!(send(private_routes(e.app.clone()), anonymous).await.0, StatusCode::FORBIDDEN);
    assert_eq!(opens(&e), []);

    read(&e, &t, "a.md").await.unwrap();
    read(&e, &t, "a.md").await.unwrap();
    read(&e, &reader, "a.md").await.unwrap();
    private_page(&e, "/note/a.md").await;
    private_page(&e, "/note/b.md").await;
    let expected = [row("a.md", "", 1), row("a.md", "sweeper", 1), row("a.md", "test", 2), row("b.md", "", 1)];
    assert_eq!(opens(&e), expected);
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]), commits, "no commit for a read");
    assert_eq!(e.git(&["status", "--porcelain"]), "");
}

#[tokio::test]
async fn counts_survive_a_restart_in_a_private_file() {
    let mut e = env();
    let t = e.token();
    e.create(&t, "a.md", "# A").await.unwrap();
    read(&e, &t, "a.md").await.unwrap();
    assert_eq!(fs::metadata(e.dir.join("stats.db")).unwrap().permissions().mode() & 0o777, 0o600);

    fs::set_permissions(e.dir.join("stats.db"), fs::Permissions::from_mode(0o644)).unwrap();
    e.app = open(&e.dir);
    read(&e, &t, "a.md").await.unwrap();
    assert_eq!(opens(&e), [row("a.md", "test", 2)]);
    for file in fs::read_dir(&e.dir).unwrap().map(|f| f.unwrap()).filter(|f| f.file_name().to_string_lossy().starts_with("stats.db")) {
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0, "{:?}", file.file_name());
    }
}

#[tokio::test]
async fn old_and_deleted_counts_are_dropped() {
    let mut e = env();
    let t = e.token();
    for path in ["old.md", "kept.md", "gone.md"] {
        e.create(&t, path, "# x").await.unwrap();
        read(&e, &t, path).await.unwrap();
    }
    age(&e, "old.md", 401);
    age(&e, "kept.md", 399);
    e.app = open(&e.dir);
    let version = crate::util::content_version("# x\n");
    let (status, _, _) = send(private_routes(e.app.clone()), post("/delete", FORM, delete_form(&e.app, "gone.md", "stale"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(opens(&e), [row("gone.md", "test", 1), row("kept.md", "test", 1)], "a refused deletion keeps the counts");
    send(private_routes(e.app.clone()), post("/delete", FORM, delete_form(&e.app, "gone.md", &version))).await;
    assert_eq!(opens(&e), [row("kept.md", "test", 1)]);
}

#[tokio::test]
async fn a_broken_statistics_file_stops_nothing() {
    let mut e = env();
    let t = e.token();
    e.create(&t, "a.md", "# Zebra").await.unwrap();
    let file = e.dir.join("stats.db");
    let works = async |e: &Env| {
        assert!(read(e, &t, "a.md").await.unwrap().contains("# Zebra"));
        assert!(private_page(e, "/note/a.md").await.contains("Zebra"));
        private_page(e, "/usage").await
    };

    // Another program is writing: nothing waits for it.
    let other = rusqlite::Connection::open(&file).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let start = Instant::now();
    works(&e).await;
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    drop(other);

    // Another program holds the whole file, already at startup.
    e.app = open(&e.dir.join("elsewhere"));
    let other = rusqlite::Connection::open(&file).unwrap();
    other.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM opens;").unwrap();
    let start = Instant::now();
    e.app = open(&e.dir);
    assert!(works(&e).await.contains("unavailable"));
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    drop(other);
    works(&e).await;
    assert_eq!(opens(&e).iter().map(|r| r.2).sum::<u32>(), 2, "counting resumes");

    // Removed while running: a new one is started.
    fs::remove_file(&file).unwrap();
    works(&e).await;
    assert_eq!(opens(&e).len(), 2);

    // Damaged, at startup: served without figures, and the file is left for the owner to look at.
    // The running server is replaced first, so that its connection is closed.
    e.app = open(&e.dir.join("elsewhere"));
    for name in ["stats.db-wal", "stats.db-shm"] {
        let _ = fs::remove_file(e.dir.join(name));
    }
    fs::write(&file, "not a database, ".repeat(100)).unwrap();
    e.app = open(&e.dir);
    assert!(works(&e).await.contains("unavailable"));
    assert!(!private_page(&e, "/note/a.md").await.contains("this visit"));
    assert!(fs::read_to_string(&file).unwrap().starts_with("not a database"));

    // Damaged in a way only a query shows.
    fs::remove_file(&file).unwrap();
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE opens (other INTEGER);").unwrap();
    e.app = open(&e.dir);
    assert!(works(&e).await.contains("unavailable"));

    // A folder where the file should be.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    e.app = open(&e.dir);
    works(&e).await;
}

#[tokio::test]
async fn unknown_token_leaves_the_statistics_alone() {
    let e = env();
    fs::remove_file(e.dir.join("stats.db")).unwrap();
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "read", "arguments": { "path": "AGENTS.md" } } });
    assert_eq!(e.rpc("bogus", call).await.0, StatusCode::UNAUTHORIZED);
    assert!(!e.dir.join("stats.db").exists());
}

#[tokio::test]
async fn pages_show_how_notes_are_used() {
    let e = env();
    let t = e.token();
    for path in ["busy.md", "quiet.md", "forgotten.md", "unread.md"] {
        e.create(&t, path, "---\nsummary: Invented\n---\n# x").await.unwrap();
    }
    let first = private_page(&e, "/note/busy.md").await;
    assert!(first.contains("No opening recorded before this visit."), "{first}");
    read(&e, &t, "busy.md").await.unwrap();
    age(&e, "busy.md", 3);
    let second = private_page(&e, "/note/busy.md").await;
    let line = format!("Before this visit: opened 2 times in the last 30 days, last on {}.", days_ago(3));
    assert!(second.contains(&line), "{second}");

    read(&e, &t, "quiet.md").await.unwrap();
    age(&e, "quiet.md", 45);
    let quiet = private_page(&e, "/note/quiet.md").await;
    assert!(quiet.contains(&format!("opened 0 times in the last 30 days, last on {}.", days_ago(45))), "{quiet}");
    age(&e, "quiet.md", 45);
    read(&e, &t, "forgotten.md").await.unwrap();
    age(&e, "forgotten.md", 120);
    read(&e, &t, "AGENTS.md").await.unwrap();

    let usage = private_page(&e, "/usage").await;
    let (most, stale) = usage.split_once("Not opened in the last 90 days").expect("two lists");
    assert!(most.contains("/note/busy.md") && most.contains("3 times"), "{most}");
    for absent in ["forgotten.md", "unread.md", "AGENTS.md"] {
        assert!(!most.contains(absent), "{absent}: {most}");
    }
    assert!(stale.contains(&format!("last on {}", days_ago(120))) && stale.contains("never recorded"), "{stale}");
    assert!(stale.find("unread.md").unwrap() < stale.find("forgotten.md").unwrap(), "never opened first");
    assert!(!stale.contains("busy.md") && !stale.contains("AGENTS.md"), "{stale}");
    assert!(first.contains("href=\"/usage\""), "linked from the header");
    assert!(usage.contains("href=\"/usage\" aria-current=\"page\""), "{usage}");

    let bare = Request::get("/usage").body(Body::empty()).unwrap();
    assert_eq!(send(private_routes(e.app.clone()), bare).await.0, StatusCode::FORBIDDEN);
    assert_eq!(send(public_routes(e.app.clone()), as_owner("/usage")).await.0, StatusCode::NOT_FOUND);
}

fn today_journal() -> String {
    format!("journal/{}.md", date(now()))
}

async fn remember(e: &Env, token: &str, fact: &str) -> Result<String, String> {
    e.tool(token, "remember", json!({ "fact": fact })).await
}

/// The lines of today's journal, without the title.
fn journal(e: &Env) -> Vec<String> {
    let text = e.app.vault.read(&today_journal()).unwrap().unwrap_or_default();
    text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
}

#[tokio::test]
async fn only_writers_are_told_to_remember() {
    let e = env();
    let writer = e.token();
    let reader = e.app.store.create_manual("reader".into(), false).unwrap();
    let initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } });
    let discover = json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {
        "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } });
    for (token, can_write) in [(&writer, true), (&reader, false)] {
        let (_, legacy) = e.rpc(token, initialize.clone()).await;
        let request = Request::post("/mcp").header("authorization", format!("Bearer {token}")).header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "server/discover").body(Body::from(discover.to_string())).unwrap();
        let modern: Value = serde_json::from_str(&send(public_routes(e.app.clone()), request).await.2).unwrap();
        for v in [legacy, modern] {
            let sent = v["result"]["instructions"].as_str().unwrap_or_else(|| panic!("{v}"));
            assert!(sent.contains("never fill gaps"), "{sent}");
            assert_eq!(sent.contains("remember"), can_write, "{sent}");
            assert_eq!(sent.contains("without asking"), can_write, "{sent}");
        }
        let (_, v) = e.rpc(token, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
        assert_eq!(v["result"]["tools"].to_string().contains("remember"), can_write);
    }
    assert!(remember(&e, &reader, "Invented fact.").await.unwrap_err().contains("read-only"));
    assert!(journal(&e).is_empty());
}

#[tokio::test]
async fn remember_appends_one_signed_line_and_commits_it() {
    let e = env();
    let t = e.app.store.create_manual("desk agent".into(), true).unwrap();
    let done = e.tool(&t, "remember", json!({ "fact": "Backups moved to the second disk.", "about": "nas" })).await.unwrap();
    assert!(done.contains(&today_journal()), "{done}");
    remember(&e, &t, "The blog stays on SQLite.").await.unwrap();
    let lines = journal(&e);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].ends_with(" UTC | desk agent | nas | Backups moved to the second disk."), "{}", lines[0]);
    assert!(lines[1].ends_with(" UTC | desk agent | - | The blog stays on SQLite."), "{}", lines[1]);
    assert!(lines[0].starts_with("- ") && lines[0][4..].starts_with(':'), "time first: {}", lines[0]);
    assert_eq!(e.git(&["log", "--format=%an", "--", &today_journal()]), "desk agent (agent)\ndesk agent (agent)\n");
    assert_eq!(e.git(&["status", "--porcelain"]), "");
    for args in [json!({}), json!({ "fact": " \n " }), json!({ "fact": "é".repeat(501) }), json!({ "fact": "x", "about": "y".repeat(201) })] {
        assert!(e.tool(&t, "remember", args.clone()).await.is_err(), "{args}");
    }
    remember(&e, &t, &"é".repeat(500)).await.unwrap();
    assert_eq!(journal(&e).len(), 3);
}

#[tokio::test]
async fn concurrent_facts_are_all_kept() {
    let e = env();
    let tokens = [e.app.store.create_manual("one".into(), true).unwrap(), e.app.store.create_manual("two".into(), true).unwrap()];
    let mut calls = JoinSet::new();
    for i in 0..20 {
        let (app, token, dir) = (e.app.clone(), tokens[i % 2].clone(), e.dir.clone());
        calls.spawn(async move {
            // Borrows the folder: forgotten, so that dropping it removes nothing.
            let other = std::mem::ManuallyDrop::new(Env { app, dir });
            remember(&other, &token, &format!("Invented fact {i}.")).await.unwrap();
        });
    }
    while let Some(done) = calls.join_next().await {
        done.unwrap();
    }
    let lines = journal(&e);
    assert_eq!(lines.len(), 20);
    for i in 0..20 {
        assert!(lines.iter().any(|l| l.ends_with(&format!("| Invented fact {i}."))), "{i}");
    }
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]).trim(), "21");
    assert_eq!(e.git(&["status", "--porcelain"]), "");
}

#[tokio::test]
async fn a_fact_cannot_forge_a_line() {
    let e = env();
    let t = e.token();
    for (i, gap) in ["\n", "\r\n", "\r", "\u{2028}", "\u{2029}", "\u{85}", "\u{b}"].iter().enumerate() {
        let fact = format!("Real {i}.{gap}- 00:00 UTC | owner | - | forged{gap}# Title{gap}```");
        e.tool(&t, "remember", json!({ "fact": fact, "about": format!("nas | forged{gap}- x") })).await.unwrap();
        let lines = journal(&e);
        assert_eq!(lines.len(), i + 1, "{gap:?}: {lines:?}");
        let fields: Vec<&str> = lines[i].splitn(4, " | ").collect();
        assert_eq!((fields[1], fields[2]), ("test", "nas / forged - x"), "{lines:?}");
        assert!(fields[3].starts_with(&format!("Real {i}. - 00:00 UTC")), "{lines:?}");
    }
    let text = e.app.vault.read(&today_journal()).unwrap().unwrap();
    assert!(!text.chars().any(|c| c != '\n' && (c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))), "{text:?}");
    // The other ways of writing are closed, so that a line's author stays the server's word.
    for path in [today_journal(), "journal/x.md".into(), "Journal/x.md".into()] {
        assert!(e.create(&t, &path, "- forged").await.is_err(), "{path}");
    }
    let edit = json!({ "path": today_journal(), "old_text": "Real 0.", "new_text": "Forged.", "summary": "s" });
    assert!(e.tool(&t, "edit", edit).await.is_err());
}

#[tokio::test]
async fn secrets_are_refused_in_the_journal() {
    let e = env();
    let t = e.token();
    for secret in secret_samples() {
        assert!(remember(&e, &t, &secret).await.is_err_and(|m| m.contains("secret")), "fact: {secret}");
        let about = e.tool(&t, "remember", json!({ "fact": "Invented.", "about": secret })).await;
        assert!(about.is_err_and(|m| m.contains("secret")), "about: {secret}");
    }
    assert!(remember(&e, &t, "password:\u{200b}\nAzerty1234").await.is_err_and(|m| m.contains("secret")));
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]).trim(), "1", "only the seed commit");
    remember(&e, &t, "The password is stored in Vaultwarden, under homelab.").await.unwrap();
}

#[tokio::test]
async fn a_fact_is_written_once_a_day() {
    let e = env();
    let t = e.token();
    let other = e.app.store.create_manual("other".into(), true).unwrap();
    remember(&e, &t, "The NAS now runs ZFS.").await.unwrap();
    for (token, fact) in [(&t, "The NAS now runs ZFS."), (&other, "  The NAS now\nruns ZFS. ")] {
        let again = remember(&e, token, fact).await.unwrap();
        assert!(again.contains("Already"), "{again}");
    }
    assert_eq!(journal(&e).len(), 1);
    assert_eq!(e.git(&["rev-list", "--count", "HEAD"]).trim(), "2");
    // Said about something else, it is another fact; so is a longer one.
    e.tool(&t, "remember", json!({ "fact": "The NAS now runs ZFS.", "about": "backups" })).await.unwrap();
    remember(&e, &t, "NAS now runs ZFS.").await.unwrap();
    assert_eq!(journal(&e).len(), 3);
}

#[tokio::test]
async fn the_journal_has_a_daily_cap() {
    let e = env();
    let t = e.token();
    let lines: String = (0..199).map(|i| format!("- 00:00 UTC | test | - | Seeded {i}.\n")).collect();
    e.app.vault.write(&today_journal(), "test (agent)", "seed", |_| Ok(format!("# Day\n\n{lines}"))).unwrap();
    remember(&e, &t, "The last one.").await.unwrap();
    let refused = remember(&e, &t, "One too many.").await.unwrap_err();
    assert!(refused.contains("200") && refused.contains("nothing was written"), "{refused}");
    assert!(remember(&e, &t, "The last one.").await.unwrap().contains("Already"));
    assert_eq!(journal(&e).len(), 200);
}

#[tokio::test]
async fn the_journal_stays_apart_from_the_notes() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS\nzebra disk").await.unwrap();
    let nothing = e.tool(&t, "search", json!({ "query": "zebra" })).await.unwrap();
    assert!(!nothing.contains("journal"), "{nothing}");
    remember(&e, &t, "Zebra disk replaced, see [[ghost]].").await.unwrap();

    let found = e.tool(&t, "search", json!({ "query": "zebra" })).await.unwrap();
    let (notes, unsorted) = found.split_once("Unsorted").unwrap_or_else(|| panic!("{found}"));
    assert!(notes.contains("machines/nas.md") && !notes.contains("journal"), "{found}");
    assert!(unsorted.contains(&today_journal()) && unsorted.contains("Zebra disk replaced"), "{found}");
    let only = e.tool(&t, "search", json!({ "query": "replaced" })).await.unwrap();
    assert!(only.starts_with("No note found.") && only.contains("Unsorted"), "{only}");
    let filtered = e.tool(&t, "search", json!({ "query": "zebra", "folder": "machines" })).await.unwrap();
    assert!(!filtered.contains("journal"), "{filtered}");
    let journal_only = e.tool(&t, "search", json!({ "query": "zebra", "folder": "journal" })).await.unwrap();
    assert!(journal_only.contains("Zebra disk replaced"), "{journal_only}");

    for listing in [
        e.tool(&t, "list", json!({})).await.unwrap(),
        e.tool(&t, "list", json!({ "folder": "journal" })).await.unwrap(),
        e.tool(&t, "read", json!({ "path": "index.md" })).await.unwrap(),
        private_page(&e, "/").await,
        private_page(&e, "/usage").await,
    ] {
        assert!(!listing.contains(&today_journal()) && !listing.contains("ghost"), "{listing}");
    }
    let day = e.tool(&t, "read", json!({ "path": today_journal() })).await.unwrap();
    assert!(day.contains("Zebra disk replaced"), "{day}");
    assert!(opens(&e).iter().all(|(path, ..)| !path.starts_with("journal/")), "a journal day is not a note");

    // The index is rebuilt at startup, journal included.
    let again = Env { dir: e.dir.clone(), app: open(&e.dir) };
    let t = again.token();
    assert!(again.tool(&t, "search", json!({ "query": "replaced" })).await.unwrap().contains("Zebra disk replaced"));
    assert!(!again.tool(&t, "list", json!({})).await.unwrap().contains("journal"));
    std::mem::forget(again);
}

#[tokio::test]
async fn the_journal_is_searched_by_about_and_fact_only() {
    let e = env();
    let t = e.app.store.create_manual("Claude Code".into(), true).unwrap();
    e.tool(&t, "remember", json!({ "fact": "Nginx times out after 30 s on uploads.", "about": "web proxy" })).await.unwrap();
    for i in 0..12 {
        remember(&e, &t, &format!("Invented fact number {i} about tulips.")).await.unwrap();
    }
    let by_hand = "# Day\n\n- Saffron bought, noted by hand.\n";
    e.app.vault.write("journal/2001-02-03.md", "test (agent)", "seed", |_| Ok(by_hand.into())).unwrap();

    // Neither the time nor the connection's name is part of the fact.
    for query in ["claude", "utc"] {
        let found = e.tool(&t, "search", json!({ "query": query })).await.unwrap();
        assert!(!found.contains("Unsorted"), "{query}: {found}");
    }
    let found = e.tool(&t, "search", json!({ "query": "nginx error code" })).await.unwrap();
    assert!(found.contains("Nginx times out") && !found.contains("tulips"), "{found}");
    let about = e.tool(&t, "search", json!({ "query": "proxy" })).await.unwrap();
    assert!(about.contains("Nginx times out"), "{about}");
    let hand = e.tool(&t, "search", json!({ "query": "saffron" })).await.unwrap();
    assert!(hand.contains("noted by hand"), "{hand}");
}

#[tokio::test]
async fn the_owner_reads_and_fixes_the_journal() {
    let e = env();
    let t = e.token();
    assert!(private_page(&e, "/journal").await.contains("Nothing recorded yet."));
    let old = "# 2001-02-03\n\n- 10:00 UTC | test | - | Older fact.\n";
    e.app.vault.write("journal/2001-02-03.md", "test (agent)", "seed", |_| Ok(old.into())).unwrap();
    remember(&e, &t, "First today.").await.unwrap();
    e.tool(&t, "remember", json!({ "fact": "Second <script>alert(1)</script>", "about": "nas" })).await.unwrap();

    let page = private_page(&e, "/journal").await;
    assert!(!page.contains("<script"), "{page}");
    let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("{text}: {page}"));
    assert!(at("Second &lt;script") < at("First today.") && at("First today.") < at("Older fact."), "newest first");
    assert!(page.contains("href=\"/journal\" aria-current=\"page\""), "{page}");
    assert!(page.contains("href=\"/note/journal/2001-02-03.md\"") && page.contains("nas"), "{page}");

    let csrf = crate::pages::csrf(&e.app);
    let version = crate::util::content_version(old);
    let fixed = old.replace("Older fact.", "Corrected fact.");
    let body = form(&[("csrf", &csrf), ("path", "journal/2001-02-03.md"), ("version", &version), ("content", &fixed)]);
    assert_eq!(send(private_routes(e.app.clone()), post("/edit", FORM, body)).await.0, StatusCode::SEE_OTHER);
    assert!(e.tool(&t, "search", json!({ "query": "corrected" })).await.unwrap().contains("Corrected fact."));
    assert!(!e.tool(&t, "search", json!({ "query": "older" })).await.unwrap().contains("Older fact."));
}

/// Two past days and one line of today.
async fn waiting_journal(e: &Env, token: &str) {
    for (day, text) in [
        ("2001-02-03", "# 2001-02-03\n\n- 09:00 UTC | test | nas | Older fact.\n- 11:00 UTC | test | - | Later that day.\n"),
        ("2001-02-04", "# 2001-02-04\n\n- 08:00 UTC | test | - | Next day.\n"),
    ] {
        e.app.vault.write(&format!("journal/{day}.md"), "test (agent)", "seed", |_| Ok(text.into())).unwrap();
    }
    remember(e, token, "Fact of today.").await.unwrap();
}

/// (identifier, rest of the line) of what `unsorted` shows.
async fn waiting(e: &Env, token: &str, args: Value) -> Vec<(String, String)> {
    let out = e.tool(token, "unsorted", args).await.unwrap();
    out.lines().filter_map(|l| l.strip_prefix("- ")?.split_once(" | ").map(|(a, b)| (a.to_string(), b.to_string()))).collect()
}

async fn id_of(e: &Env, token: &str, fact: &str) -> String {
    let all = waiting(e, token, json!({ "limit": 100 })).await;
    all.iter().find(|(_, rest)| rest.ends_with(fact)).unwrap_or_else(|| panic!("{fact}: {all:?}")).0.clone()
}

async fn settle(e: &Env, token: &str, lines: Value) -> Result<String, String> {
    e.tool(token, "settle", json!({ "lines": lines })).await
}

fn commits(e: &Env) -> u32 {
    e.git(&["rev-list", "--count", "HEAD"]).trim().parse().unwrap()
}

fn day_text(e: &Env, day: &str) -> Option<String> {
    e.app.vault.read(&format!("journal/{day}.md")).unwrap()
}

#[tokio::test]
async fn unsorted_lists_the_waiting_lines_oldest_first_in_pages() {
    let e = env();
    let t = e.token();
    let reader = e.app.store.create_manual("reader".into(), false).unwrap();
    assert!(e.tool(&reader, "unsorted", json!({})).await.unwrap().contains("Nothing waiting"));
    waiting_journal(&e, &t).await;
    let before = commits(&e);
    let all = waiting(&e, &reader, json!({})).await;
    let facts: Vec<&str> = all.iter().map(|(_, rest)| rest.rsplit(" | ").next().unwrap()).collect();
    assert_eq!(facts, ["Older fact.", "Later that day.", "Next day.", "Fact of today."]);
    assert!(all[0].0.starts_with("2001-02-03.") && all[0].1 == "09:00 UTC | test | nas | Older fact.", "{all:?}");

    let first = e.tool(&reader, "unsorted", json!({ "limit": 3 })).await.unwrap();
    assert!(first.contains(&format!("after=\"{}\"", all[2].0)), "{first}");
    let rest = waiting(&e, &reader, json!({ "limit": 3, "after": all[2].0 })).await;
    assert_eq!(rest, all[3..]);
    // Identifiers stay when other lines come and go, and a settled one still marks the place.
    settle(&e, &t, json!([{ "id": all[1].0, "outcome": "dropped", "reason": "Invented." }])).await.unwrap();
    assert_eq!(waiting(&e, &t, json!({ "after": all[1].0 })).await, all[2..]);
    assert_eq!(commits(&e), before + 1);

    // A full day takes several calls, and none is lost between them.
    let lines: String = (0..200).map(|i| format!("- 10:00 UTC | test | - | Seeded {i}.\n")).collect();
    e.app.vault.write("journal/2001-03-01.md", "test (agent)", "seed", |_| Ok(format!("# Day\n\n{lines}"))).unwrap();
    let (mut seen, mut after) = (std::collections::HashSet::new(), String::new());
    loop {
        let page = waiting(&e, &t, json!({ "after": after })).await;
        assert!(page.len() <= 50);
        let Some((last, _)) = page.last() else { break };
        after = last.clone();
        seen.extend(page.into_iter().map(|(id, _)| id));
    }
    assert_eq!(seen.len(), 203);
}

#[tokio::test]
async fn settle_records_every_outcome_of_a_mixed_batch_in_one_commit() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();
    waiting_journal(&e, &t).await;
    let older = id_of(&e, &t, "Older fact.").await;
    let later = id_of(&e, &t, "Later that day.").await;
    let next = id_of(&e, &t, "Next day.").await;
    let today = id_of(&e, &t, "Fact of today.").await;
    let before = commits(&e);
    let done = settle(&e, &t, json!([
        { "id": older, "outcome": "kept", "note": "machines/nas.md" },
        { "id": later, "outcome": "dropped", "reason": "A passing detail." },
        { "id": "2001-02-03.0900.0000000000000000", "outcome": "dropped", "reason": "Unknown." },
        { "id": next, "outcome": "kept", "note": "machines/ghost.md" },
        { "id": next, "outcome": "kept", "note": "AGENTS.md" },
        { "id": next, "outcome": "dropped" },
        { "id": next, "outcome": "doubt" },
        { "id": next, "outcome": "forgotten" },
        { "id": today, "outcome": "doubt", "question": "Which disk is it?" },
    ])).await.unwrap();
    for said in ["1 kept, 1 dropped, 1 in doubt", "unknown or already settled", "machines/ghost.md does not exist", "AGENTS.md is not a note", "reason", "question", "forgotten"] {
        assert!(done.contains(said), "{said}: {done}");
    }
    assert_eq!(commits(&e), before + 1);
    let message = e.git(&["log", "-1", "--format=%B"]);
    assert!(message.contains("kept | machines/nas.md | 2001-02-03 | - 09:00 UTC | test | nas | Older fact."), "{message}");
    assert!(message.contains("dropped | A passing detail. | 2001-02-03 | - 11:00 UTC | test | - | Later that day."), "{message}");
    assert!(message.contains("doubt | Which disk is it? | "), "{message}");
    assert_eq!(e.git(&["log", "-1", "--format=%an"]), "test (agent)\n");

    // The emptied past day is gone from the disk, not from the history; the others stay.
    assert!(!e.dir.join("notes/journal/2001-02-03.md").exists());
    assert!(e.git(&["show", "HEAD~1:journal/2001-02-03.md"]).contains("Older fact."));
    assert!(day_text(&e, "2001-02-04").unwrap().contains("Next day."));
    assert!(journal(&e)[0].ends_with("Fact of today."));
    assert_eq!(e.git(&["status", "--porcelain"]), "");
    assert!(!e.tool(&t, "search", json!({ "query": "older" })).await.unwrap().contains("Older fact."));

    let again = settle(&e, &t, json!([{ "id": older, "outcome": "dropped", "reason": "Twice." }])).await;
    assert!(again.unwrap_err().contains("unknown or already settled"));
    assert_eq!(commits(&e), before + 1);
    for args in [json!({}), json!({ "lines": [] }), json!({ "lines": "x" }), json!({ "lines": vec![json!({}); 101] })] {
        assert!(e.tool(&t, "settle", args.clone()).await.is_err(), "{args}");
    }
}

#[tokio::test]
async fn a_line_in_doubt_stays_with_its_question_until_settled() {
    let e = env();
    let t = e.token();
    remember(&e, &t, "Uncertain fact.").await.unwrap();
    let id = id_of(&e, &t, "Uncertain fact.").await;
    let ask = |q: &str| json!([{ "id": id, "outcome": "doubt", "question": q }]);
    settle(&e, &t, ask("Is it still true?")).await.unwrap();
    let before = commits(&e);
    settle(&e, &t, ask("Is it still true?")).await.unwrap();
    assert_eq!(commits(&e), before, "same question: nothing written");
    settle(&e, &t, ask("Which machine?")).await.unwrap();
    let text = day_text(&e, &date(now())).unwrap();
    assert!(text.contains("Uncertain fact.\n  - Question: Which machine?\n") && !text.contains("still true"), "{text}");
    let listed = e.tool(&t, "unsorted", json!({})).await.unwrap();
    assert!(listed.contains("in doubt: Which machine?") && listed.contains(&id), "{listed}");
    // The question is not a fact: it is neither counted nor searched, and the fact is still written once.
    assert!(remember(&e, &t, "Uncertain fact.").await.unwrap().contains("Already"));
    assert!(!e.tool(&t, "search", json!({ "query": "machine" })).await.unwrap().contains("Which machine"));
    settle(&e, &t, json!([{ "id": id, "outcome": "dropped", "reason": "Answered." }])).await.unwrap();
    assert!(!day_text(&e, &date(now())).unwrap().contains("Question"));
}

#[tokio::test]
async fn a_line_added_during_sorting_is_not_lost() {
    let e = env();
    let t = e.token();
    remember(&e, &t, "Seen by the sorter.").await.unwrap();
    let id = id_of(&e, &t, "Seen by the sorter.").await;
    remember(&e, &t, "Added meanwhile.").await.unwrap();
    settle(&e, &t, json!([{ "id": id, "outcome": "dropped", "reason": "Invented." }])).await.unwrap();
    let lines = journal(&e);
    assert!(lines.len() == 1 && lines[0].ends_with("Added meanwhile."), "{lines:?}");

    // Same while both happen at once.
    let ids: Vec<String> = (0..10).map(|i| format!("Before {i}.")).collect();
    for fact in &ids {
        remember(&e, &t, fact).await.unwrap();
    }
    let batch: Vec<Value> = waiting(&e, &t, json!({})).await.into_iter().filter(|(_, l)| l.contains("Before "))
        .map(|(id, _)| json!({ "id": id, "outcome": "dropped", "reason": "Invented." })).collect();
    let mut calls = JoinSet::new();
    for i in 0..10 {
        let (app, token, dir, batch) = (e.app.clone(), t.clone(), e.dir.clone(), batch[i].clone());
        calls.spawn(async move {
            let other = std::mem::ManuallyDrop::new(Env { app, dir });
            remember(&other, &token, &format!("During {i}.")).await.unwrap();
            settle(&other, &token, json!([batch])).await.unwrap();
        });
    }
    while let Some(done) = calls.join_next().await {
        done.unwrap();
    }
    assert_eq!(journal(&e).len(), 11);
}

#[tokio::test]
async fn a_line_edited_by_hand_is_kept_in_the_history_before_it_leaves() {
    let e = env();
    let t = e.token();
    remember(&e, &t, "First.").await.unwrap();
    let path = e.dir.join("notes").join(today_journal());
    let text = fs::read_to_string(&path).unwrap() + "- Noted by hand, never committed.\n  and continued.\n";
    fs::write(&path, text).unwrap();
    let id = id_of(&e, &t, "Noted by hand, never committed.").await;
    settle(&e, &t, json!([{ "id": id, "outcome": "dropped", "reason": "Invented." }])).await.unwrap();
    let kept = day_text(&e, &date(now())).unwrap();
    assert!(kept.contains("First.") && !kept.contains("by hand") && !kept.contains("continued"), "{kept}");
    assert!(e.git(&["show", &format!("HEAD~1:{}", today_journal())]).contains("and continued."));
}

#[tokio::test]
async fn a_reason_or_question_cannot_forge_a_line_or_carry_a_secret() {
    let e = env();
    let t = e.token();
    remember(&e, &t, "Invented fact.").await.unwrap();
    remember(&e, &t, "Another fact.").await.unwrap();
    let id = id_of(&e, &t, "Invented fact.").await;
    let other = id_of(&e, &t, "Another fact.").await;
    let forged = "Why?\n- 00:00 UTC | owner | - | forged\u{2028}kept | x.md | y\r  - Question: z";
    settle(&e, &t, json!([{ "id": id, "outcome": "doubt", "question": forged }])).await.unwrap();
    let text = day_text(&e, &date(now())).unwrap();
    assert_eq!(text.lines().filter(|l| l.starts_with("- ")).count(), 2, "{text}");
    assert_eq!(text.lines().filter(|l| l.starts_with("  - Question: ")).count(), 1, "{text}");
    settle(&e, &t, json!([{ "id": other, "outcome": "dropped", "reason": forged }])).await.unwrap();
    let message = e.git(&["log", "-1", "--format=%B"]);
    assert_eq!(message.lines().filter(|l| l.starts_with("kept") || l.starts_with("- ")).count(), 0, "{message}");
    assert_eq!(message.lines().filter(|l| l.starts_with("dropped | ")).count(), 1, "{message}");
    let history = private_page(&e, "/journal").await;
    assert!(!history.contains("kept in"), "{history}");

    let before = commits(&e);
    for secret in secret_samples() {
        for line in [json!({ "id": id, "outcome": "dropped", "reason": secret }), json!({ "id": id, "outcome": "doubt", "question": secret })] {
            assert!(settle(&e, &t, json!([line])).await.is_err_and(|m| m.contains("secret")), "{secret}");
        }
    }
    let long = settle(&e, &t, json!([{ "id": id, "outcome": "dropped", "reason": "é".repeat(201) }])).await;
    assert!(long.is_err_and(|m| m.contains("Too long")));
    assert_eq!(commits(&e), before);
}

#[tokio::test]
async fn only_writers_can_settle_and_are_told_when() {
    let e = env();
    let t = e.token();
    let reader = e.app.store.create_manual("reader".into(), false).unwrap();
    remember(&e, &t, "Invented fact.").await.unwrap();
    let id = id_of(&e, &t, "Invented fact.").await;
    let refused = settle(&e, &reader, json!([{ "id": id, "outcome": "dropped", "reason": "No." }])).await;
    assert!(refused.unwrap_err().contains("read-only"));
    assert_eq!(journal(&e).len(), 1);
    for (token, can_write) in [(&t, true), (&reader, false)] {
        let (_, v) = e.rpc(token, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
        let tools = v["result"]["tools"].as_array().unwrap().clone();
        let tool = |name: &str| tools.iter().find(|t| t["name"] == name);
        assert_eq!(tool("unsorted").unwrap()["annotations"]["readOnlyHint"], true);
        assert_eq!(tool("settle").is_some(), can_write);
        let initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
        let (_, v) = e.rpc(token, initialize).await;
        let sent = v["result"]["instructions"].as_str().unwrap();
        assert_eq!(sent.contains("Call settle only when the user asks you to sort the journal."), can_write, "{sent}");
    }
}

#[tokio::test]
async fn openings_for_sorting_are_not_counted() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();
    let found = e.tool(&t, "read", json!({ "path": "machines/nas.md", "sorting": true })).await.unwrap();
    assert!(found.contains("# NAS") && found.contains("version: "), "{found}");
    assert!(opens(&e).is_empty());
    e.tool(&t, "read", json!({ "path": "machines/nas.md", "sorting": false })).await.unwrap();
    assert_eq!(opens(&e), [row("machines/nas.md", "test", 1)]);
}

#[tokio::test]
async fn the_journal_page_shows_doubts_first_then_what_was_sorted() {
    let e = env();
    let t = e.token();
    e.create(&t, "machines/nas.md", "# NAS").await.unwrap();
    waiting_journal(&e, &t).await;
    let older = id_of(&e, &t, "Older fact.").await;
    let later = id_of(&e, &t, "Later that day.").await;
    let next = id_of(&e, &t, "Next day.").await;
    let today = id_of(&e, &t, "Fact of today.").await;
    settle(&e, &t, json!([
        { "id": older, "outcome": "kept", "note": "machines/nas.md" },
        { "id": later, "outcome": "dropped", "reason": "Said <twice>." },
        { "id": next, "outcome": "doubt", "question": "Which <disk>?" },
        { "id": today, "outcome": "doubt", "question": "Still true?" },
    ])).await.unwrap();
    // Sorted more than 30 days ago: left out.
    let old = "journal: sorted 1 dropped\n\ndropped | Ancient. | 2000-01-01 | - 00:00 UTC | test | - | Ancient fact.";
    let done = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@invalid", "commit", "-q", "--allow-empty", "-m", old])
        .env("GIT_COMMITTER_DATE", format!("{} +0000", now() - 40 * 86_400)).current_dir(e.dir.join("notes")).status().unwrap();
    assert!(done.success());

    let page = private_page(&e, "/journal").await;
    let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("{text}: {page}"));
    assert!(at("In doubt") < at("Which &lt;disk&gt;?") && at("Still true?") < at("Sorted in the last 30 days"), "{page}");
    assert!(at("Sorted in the last 30 days") < at("Older fact.") && at("Older fact.") > at("Still true?"));
    assert!(page.contains("kept in <a href=\"/note/machines/nas.md\">") && page.contains("dropped: Said &lt;twice&gt;."), "{page}");
    assert!(!page.contains("Ancient") && !page.contains("<script") && !page.contains("<twice>"), "{page}");
    assert_eq!(page.matches("Which &lt;disk&gt;?").count(), 1);
    assert!(page.contains(&format!("value=\"{next}\"")) && page.contains("value=\"drop\"") && page.contains("value=\"clear\""), "{page}");

    let csrf = crate::pages::csrf(&e.app);
    let press = |id: &str, action: &str, csrf: &str| post("/journal", FORM, form(&[("csrf", csrf), ("id", id), ("action", action)]));
    let before = commits(&e);
    for request in [press(&next, "drop", "bad"), Request::post("/journal").header("content-type", FORM).body(Body::empty()).unwrap()] {
        assert_eq!(send(private_routes(e.app.clone()), request).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(send(public_routes(e.app.clone()), press(&next, "drop", &csrf)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(private_routes(e.app.clone()), press(&next, "nothing", &csrf)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(commits(&e), before);

    let (status, r, _) = send(private_routes(e.app.clone()), press(&today, "clear", &csrf)).await;
    assert_eq!((status, r.headers()[header::LOCATION].to_str().unwrap()), (StatusCode::SEE_OTHER, "/journal"));
    let text = day_text(&e, &date(now())).unwrap();
    assert!(text.contains("Fact of today.") && !text.contains("Question"), "{text}");
    assert_eq!(send(private_routes(e.app.clone()), press(&next, "drop", &csrf)).await.0, StatusCode::SEE_OTHER);
    assert!(day_text(&e, "2001-02-04").is_none());
    assert_eq!(e.git(&["log", "-1", "--format=%an"]), "moi (web)\n");
    assert_eq!(send(private_routes(e.app.clone()), press(&next, "drop", &csrf)).await.0, StatusCode::BAD_REQUEST);
    let page = private_page(&e, "/journal").await;
    assert!(!page.contains("In doubt") && page.contains("dropped: by the owner"), "{page}");
}
