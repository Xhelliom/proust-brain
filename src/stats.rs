//! How often notes are opened, in `stats.db`: one total per note, day and reader, nothing else.
//!
//! Apart from `index.db`, which is rebuilt at every startup. Nothing here may fail or delay a read:
//! no waiting on a lock, and an error is logged once, then the figures are simply missing.
use crate::util::now;
use rusqlite::{Connection, params};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// The reader of what the owner opens: no agent's name is empty.
pub const OWNER: &str = "";
pub const RECENT_DAYS: u32 = 30;
const KEPT_DAYS: u32 = 400;
/// WAL with `NORMAL`: no disk sync for each read, and a crash does not damage the file.
const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS opens (path TEXT NOT NULL, day INTEGER NOT NULL, reader TEXT NOT NULL, count INTEGER NOT NULL,
    PRIMARY KEY (path, day, reader)) WITHOUT ROWID;
";
const FIGURES: &str = "COALESCE(SUM(count) FILTER (WHERE day > ?1), 0), MAX(day)";

/// Days are counted since 1970-01-01, UTC.
#[derive(Clone, Copy, Default)]
pub struct Figures {
    /// Openings in the last `RECENT_DAYS` days.
    pub recent: u32,
    pub last: Option<u32>,
}

pub fn today() -> u32 {
    (now() / 86_400) as u32
}

struct Db {
    connection: Connection,
    /// The day old rows were last dropped.
    pruned: u32,
}

pub struct Stats {
    file: PathBuf,
    db: Mutex<Option<Db>>,
    logged: AtomicBool,
}

impl Stats {
    /// Never fails: the server runs without statistics if it must.
    pub fn open(data: &Path) -> Self {
        let stats = Self { file: data.join("stats.db"), db: Mutex::new(None), logged: AtomicBool::new(false) };
        stats.with(|_, _| Ok(()));
        stats
    }

    pub fn record(&self, path: &str, reader: &str) {
        self.with(|db, today| {
            db.execute(
                "INSERT INTO opens VALUES (?1, ?2, ?3, 1) ON CONFLICT DO UPDATE SET count = count + 1",
                params![path, today, reader],
            )
        });
    }

    /// `None`: statistics are unavailable.
    pub fn of(&self, path: &str) -> Option<Figures> {
        self.with(|db, today| {
            db.query_row(&format!("SELECT {FIGURES} FROM opens WHERE path = ?2"), params![today - RECENT_DAYS, path], |r| {
                Ok(Figures { recent: r.get(0)?, last: r.get(1)? })
            })
        })
    }

    /// The figures of every note opened at least once.
    pub fn all(&self) -> Option<HashMap<String, Figures>> {
        self.with(|db, today| {
            let mut query = db.prepare(&format!("SELECT {FIGURES}, path FROM opens GROUP BY path"))?;
            let rows = query.query_map([today - RECENT_DAYS], |r| Ok((r.get(2)?, Figures { recent: r.get(0)?, last: r.get(1)? })))?;
            rows.collect()
        })
    }

    /// For a deleted note.
    pub fn forget(&self, path: &str) {
        self.with(|db, _| db.execute("DELETE FROM opens WHERE path = ?1", [path]));
    }

    /// Runs `work` on the database, opened again if it failed before or if the file is gone.
    fn with<T>(&self, work: impl FnOnce(&Connection, u32) -> rusqlite::Result<T>) -> Option<T> {
        let mut slot = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let today = today();
        let run = || -> Result<T, String> {
            if !self.file.is_file() {
                *slot = None;
            }
            let db = match &mut *slot {
                Some(db) => db,
                none => none.insert(Db { connection: connect(&self.file)?, pruned: 0 }),
            };
            // If it fails, it is tried again next time; `work` reports what is wrong.
            if db.pruned != today && db.connection.execute("DELETE FROM opens WHERE day < ?1", [today - KEPT_DAYS]).is_ok() {
                db.pruned = today;
            }
            work(&db.connection, today).map_err(|e| e.to_string())
        };
        match run() {
            Ok(out) => Some(out),
            Err(e) => {
                *slot = None;
                if !self.logged.swap(true, Ordering::Relaxed) {
                    eprintln!("statistics: {e} (notes are still served; later errors are not logged)");
                }
                None
            }
        }
    }
}

/// Readable by the service user only; SQLite gives its side files the same mode.
fn connect(file: &Path) -> Result<Connection, String> {
    let side = |suffix: &str| {
        let mut name = file.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file) {
        // What a removed file left behind must not be applied to the new one.
        Ok(_) => ["-wal", "-shm"].iter().for_each(|s| {
            let _ = fs::remove_file(side(s));
        }),
        Err(e) if e.kind() == ErrorKind::AlreadyExists && file.is_file() => {
            for path in [file.to_path_buf(), side("-wal"), side("-shm")] {
                match fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.to_string()),
                    _ => {}
                }
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    let connection = Connection::open(file).map_err(|e| e.to_string())?;
    connection.busy_timeout(Duration::ZERO).and_then(|()| connection.execute_batch(SCHEMA)).map_err(|e| e.to_string())?;
    Ok(connection)
}
