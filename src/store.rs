//! Agent connections (OAuth and manual tokens), in a small JSON file.
//! Only SHA-256 hashes of the tokens are kept.
use crate::util::{clean_name, date, now, random_secret, sha256_b64};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, io::Write, os::unix::fs::OpenOptionsExt, path::{Path, PathBuf}, sync::Mutex};

pub const ACCESS_TTL: u64 = 3600;
const REFRESH_TTL: u64 = 90 * 86_400;
const MANUAL_TTL: u64 = 365 * 86_400;
const CODE_TTL: u64 = 300;
/// Access tokens still valid per connection: a refresh does not cut off requests in flight.
const MAX_ACCESS: usize = 5;
/// A client whose response got lost may present its refresh token again within this delay.
const REFRESH_GRACE: u64 = 60;
const MAX_USED: usize = 50;

#[derive(Clone, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub can_write: bool,
    /// OAuth redirect host, empty for a manual token.
    pub origin: String,
    client: String,
    access: Vec<(String, u64)>,
    refresh: String,
    /// Refresh tokens already exchanged, with their date: seeing one again reveals a theft.
    #[serde(default)]
    used: Vec<(String, u64)>,
    pub expires: u64,
    pub created: u64,
}

impl Connection {
    pub fn describe_expiry(&self) -> String {
        date(self.expires)
    }
}

pub struct Grant {
    pub client_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub name: String,
    pub origin: String,
    pub can_write: bool,
}

pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

pub struct Store {
    file: PathBuf,
    /// Signing key for `client_id`s and forms, created at first startup.
    pub key: String,
    connections: Mutex<Vec<Connection>>,
    codes: Mutex<HashMap<String, (Grant, u64)>>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("data folder: {e}"))?;
        let key_file = dir.join("key");
        let key = match fs::read_to_string(&key_file) {
            Ok(k) if k.trim().len() >= 32 => k.trim().to_string(),
            Ok(_) => return Err("key file empty or damaged".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let k = random_secret();
                save(&key_file, k.as_bytes())?;
                k
            }
            Err(e) => return Err(format!("reading the key: {e}")),
        };
        let file = dir.join("connections.json");
        let mut connections: Vec<Connection> = match fs::read(&file) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| format!("unreadable connections.json: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("reading the connections: {e}")),
        };
        // Names saved by an earlier version were not cleaned.
        for c in &mut connections {
            c.name = clean_name(&c.name);
            if c.name.is_empty() {
                c.name = "Agent".into();
            }
        }
        Ok(Self { file, key, connections: Mutex::new(connections), codes: Mutex::new(HashMap::new()) })
    }

    /// Applies `f` to a copy, writes it to disk, and only then puts it into service.
    fn update<T>(&self, f: impl FnOnce(&mut Vec<Connection>) -> T) -> Result<T, String> {
        let mut current = self.connections.lock().expect("lock");
        let mut next = current.clone();
        let out = f(&mut next);
        next.retain(|c| c.expires > now());
        save(&self.file, &serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?)?;
        *current = next;
        Ok(out)
    }

    pub fn list(&self) -> Vec<Connection> {
        self.connections.lock().expect("lock").iter().filter(|c| c.expires > now()).cloned().collect()
    }

    pub fn revoke(&self, id: &str) -> Result<(), String> {
        self.update(|all| all.retain(|c| c.id != id))
    }

    pub fn authenticate(&self, token: &str) -> Option<Connection> {
        let (hash, t) = (sha256_b64(token), now());
        let all = self.connections.lock().expect("lock");
        all.iter().find(|c| c.expires > t && c.access.iter().any(|(h, exp)| *h == hash && *exp > t)).cloned()
    }

    pub fn create_manual(&self, name: String, can_write: bool) -> Result<String, String> {
        let token = format!("proust_{}", random_secret());
        let (hash, t) = (sha256_b64(&token), now());
        let expires = t + MANUAL_TTL;
        let id = random_secret();
        self.update(|all| {
            all.push(Connection {
                id, name, can_write, origin: String::new(), client: String::new(),
                access: vec![(hash, expires)], refresh: String::new(), used: Vec::new(), expires, created: t,
            })
        })?;
        Ok(token)
    }

    pub fn create_code(&self, grant: Grant) -> String {
        let code = random_secret();
        let mut codes = self.codes.lock().expect("lock");
        codes.retain(|_, (_, exp)| *exp > now());
        codes.insert(sha256_b64(&code), (grant, now() + CODE_TTL));
        code
    }

    /// Single use: the code is gone even if what follows fails.
    pub fn take_code(&self, code: &str) -> Option<Grant> {
        let (grant, exp) = self.codes.lock().expect("lock").remove(&sha256_b64(code))?;
        (exp > now()).then_some(grant)
    }

    pub fn connect(&self, grant: Grant) -> Result<Tokens, String> {
        let tokens = Tokens { access: random_secret(), refresh: random_secret() };
        let t = now();
        let connection = Connection {
            id: random_secret(),
            name: grant.name,
            can_write: grant.can_write,
            origin: grant.origin,
            client: sha256_b64(&grant.client_id),
            access: vec![(sha256_b64(&tokens.access), t + ACCESS_TTL)],
            refresh: sha256_b64(&tokens.refresh),
            used: Vec::new(),
            expires: t + REFRESH_TTL,
            created: t,
        };
        self.update(|all| all.push(connection))?;
        Ok(tokens)
    }

    /// Rotates the refresh token. `None` = refused. An old token coming back after the grace period
    /// closes the connection: there is no telling whether the client or a thief holds the good one.
    pub fn refresh(&self, refresh: &str, client_id: &str, t: u64) -> Result<Option<Tokens>, String> {
        let (hash, client) = (sha256_b64(refresh), sha256_b64(client_id));
        let known = |c: &Connection| c.expires > t && (c.refresh == hash || c.used.iter().any(|(h, _)| *h == hash));
        // Public route: an unknown token must not cause any disk write.
        if !self.connections.lock().expect("lock").iter().any(known) {
            return Ok(None);
        }
        self.update(|all| {
            let i = all.iter().position(known)?;
            let c = &mut all[i];
            let late = c.used.iter().any(|(h, at)| *h == hash && t > at + REFRESH_GRACE);
            if late {
                eprintln!("{} | refresh token reused: connection revoked", c.name);
                all.remove(i);
                return None;
            }
            if c.client != client {
                return None;
            }
            let tokens = Tokens { access: random_secret(), refresh: random_secret() };
            c.access.retain(|(_, exp)| *exp > t);
            if c.access.len() >= MAX_ACCESS {
                c.access.remove(0);
            }
            c.access.push((sha256_b64(&tokens.access), t + ACCESS_TTL));
            let old = std::mem::replace(&mut c.refresh, sha256_b64(&tokens.refresh));
            c.used.push((old, t));
            if c.used.len() > MAX_USED {
                c.used.remove(0);
            }
            c.expires = t + REFRESH_TTL;
            Some(tokens)
        })
    }
}

/// Atomic write, readable by the owner only.
fn save(path: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    write().map_err(|e| format!("writing {}: {e}", path.display()))
}
