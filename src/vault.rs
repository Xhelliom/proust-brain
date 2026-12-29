//! The notes: Markdown files on the volume, the only source of truth.
//!
//! Git is purely local: one commit per write, for history and rollback.
//! Every function blocks and is meant to run inside `spawn_blocking`: a write that has
//! started therefore completes even if the client disconnects.
use crate::{index::Index, notes, util::content_version};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, MutexGuard},
};

/// Copied into an empty volume, never restored afterwards.
const SEED: [(&str, &str); 5] = [
    ("AGENTS.md", include_str!("../seed/AGENTS.md")),
    ("CLAUDE.md", include_str!("../seed/CLAUDE.md")),
    ("templates/project.md", include_str!("../seed/templates/project.md")),
    ("templates/service.md", include_str!("../seed/templates/service.md")),
    ("templates/machine.md", include_str!("../seed/templates/machine.md")),
];
const FAILED: &str = "Internal server error: nothing was written.";

pub struct Vault {
    dir: PathBuf,
    /// Guards the index, the files and the Git repository together.
    index: Mutex<Index>,
}

pub struct Written {
    pub version: String,
    pub changed: bool,
}

/// What a sort of the journal does: the days to replace (`None`: remove), the commit message,
/// and what to tell the caller.
pub struct Sorting<R> {
    pub days: Vec<(String, Option<String>)>,
    pub message: String,
    pub result: R,
}

impl Vault {
    pub fn open(data: &Path) -> Result<Self, String> {
        let dir = data.join("notes");
        create_private_dirs(&dir).map_err(|e| format!("creating the notes folder: {e}"))?;
        let vault = Self { index: Mutex::new(Index::create(&data.join("index.db"))?), dir };
        if !vault.dir.join(".git").is_dir() {
            if fs::read_dir(&vault.dir).map_err(|e| e.to_string())?.next().is_none() {
                for (path, text) in SEED {
                    vault.put_file(path, text).map_err(|e| format!("seed files: {e}"))?;
                }
            }
            vault.git(&["init", "-q", "-b", "main"])?;
        }
        // Single instance: a lock left at startup can only come from a crash.
        let _ = fs::remove_file(vault.dir.join(".git/index.lock"));
        // A write interrupted before its commit, or a manual change on the volume.
        if !vault.git(&["status", "--porcelain"])?.is_empty() {
            vault.git(&["add", "-A"])?;
            vault.commit("proust-brain", "Pick up files found at startup")?;
        }
        // Volumes written by an earlier version, or files added by hand.
        make_private(&vault.dir);
        vault.lock().rebuild(&vault.dir)?;
        Ok(vault)
    }

    /// Locks everything and gives access to the index.
    pub fn lock(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn read(&self, path: &str) -> Result<Option<String>, String> {
        let _guard = self.lock();
        notes::read_file(&self.dir, path)
    }

    /// Paths of the journal's days, newest first.
    pub fn journal_days(&self) -> Vec<String> {
        let _guard = self.lock();
        let mut days = notes::journal_paths(&self.dir);
        days.reverse();
        days
    }

    /// `change` receives the current content (`None` if the note does not exist) and returns the new one, or a refusal.
    pub fn write(
        &self,
        path: &str,
        author: &str,
        message: &str,
        change: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Result<Written, String> {
        let mut index = self.lock();
        let current = notes::read_file(&self.dir, path)?;
        let next = change(current.as_deref())?;
        let version = content_version(&next);
        if current.as_deref() == Some(next.as_str()) {
            return Ok(Written { version, changed: false });
        }
        let saved = self
            .put_file(path, &next)
            .map_err(|e| e.to_string())
            .and_then(|()| self.git(&["add", "-f", "--", path]))
            .and_then(|_| self.commit(author, message));
        if let Err(e) = saved {
            eprintln!("write rolled back: {e}");
            self.undo(path, current.as_deref());
            return Err(FAILED.into());
        }
        // The file is saved: a failing index gets rebuilt, it does not fail the write.
        let updated = index.put(path, &next);
        self.repair(&mut index, updated);
        Ok(Written { version, changed: true })
    }

    /// Rewrites several days of the journal in one commit. `change` receives every day with its
    /// content, oldest first, and a test for whether a note exists. Nothing is added meanwhile.
    pub fn sort_journal<R>(&self, author: &str, change: impl FnOnce(&[(String, String)], &dyn Fn(&str) -> bool) -> Sorting<R>) -> Result<R, String> {
        let mut index = self.lock();
        let mut days = Vec::new();
        for path in notes::journal_paths(&self.dir) {
            if let Some(text) = notes::read_file(&self.dir, &path)? {
                days.push((path, text));
            }
        }
        let holds = |path: &str| matches!(notes::read_file(&self.dir, path), Ok(Some(_)));
        let sorting = change(&days, &holds);
        if sorting.days.is_empty() {
            return Ok(sorting.result);
        }
        let paths: Vec<&str> = sorting.days.iter().map(|(path, _)| path.as_str()).collect();
        let saved = sorting.days.iter().try_for_each(|(path, next)| {
            self.record(path)?;
            match next {
                Some(text) => self.put_file(path, text),
                None => fs::remove_file(self.dir.join(path)),
            }
            .map_err(|e| e.to_string())
        });
        let saved = saved.and_then(|()| self.git(&[&["add", "-f", "-A", "--"], &paths[..]].concat())).and_then(|_| self.commit(author, &sorting.message));
        if let Err(e) = saved {
            eprintln!("sorting rolled back: {e}");
            for (path, text) in days.iter().filter(|(path, _)| paths.contains(&path.as_str())) {
                self.undo(path, Some(text));
            }
            return Err(FAILED.into());
        }
        for (path, next) in &sorting.days {
            // An empty content drops the day's lines from the search.
            let updated = index.put(path, next.as_deref().unwrap_or(""));
            self.repair(&mut index, updated);
        }
        Ok(sorting.result)
    }

    /// (time, author, message) of every sort of the journal since `time`, newest first.
    pub fn sorts_since(&self, time: u64) -> Result<Vec<(u64, String, String)>, String> {
        let _guard = self.lock();
        let since = format!("--since-as-filter=@{time}");
        let log = self.git(&["log", &since, "--grep=^journal: sorted ", "--format=%x01%ct%x00%an%x00%B"])?;
        Ok(log
            .split('\u{1}')
            .filter_map(|commit| {
                let mut parts = commit.splitn(3, '\0');
                let (time, author, message) = (parts.next()?.parse().ok()?, parts.next()?, parts.next()?);
                // The subject, not a line further down.
                message.starts_with("journal: sorted ").then(|| (time, author.to_string(), message.to_string()))
            })
            .collect())
    }

    /// Removes a note, provided it has not changed since `version`. Its content stays in the history.
    pub fn delete(&self, path: &str, author: &str, message: &str, version: &str) -> Result<(), String> {
        if !notes::is_content(path) {
            return Err(format!("{path} is a rules file, a template, part of the journal or the index: it cannot be deleted."));
        }
        let mut index = self.lock();
        let current = notes::read_file(&self.dir, path)?.ok_or_else(|| format!("{path} does not exist."))?;
        if content_version(&current) != version {
            return Err("The note has changed since you read it: open it again before deleting it.".into());
        }
        let removed = self
            .record(path)
            .and_then(|()| fs::remove_file(self.dir.join(path)).map_err(|e| e.to_string()))
            .and_then(|()| self.git(&["add", "-A", "--", path]))
            .and_then(|_| self.commit(author, message));
        if let Err(e) = removed {
            eprintln!("deletion rolled back: {e}");
            self.undo(path, Some(&current));
            return Err(FAILED.into());
        }
        let updated = index.remove(path);
        self.repair(&mut index, updated);
        Ok(())
    }

    /// Commits a file added or changed by hand on the volume, so that removing it loses nothing.
    fn record(&self, path: &str) -> Result<(), String> {
        self.git(&["add", "-f", "--", path])?;
        if !self.git(&["status", "--porcelain", "--", path])?.is_empty() {
            self.commit("proust-brain", "Pick up a file before changing it")?;
        }
        Ok(())
    }

    fn repair(&self, index: &mut Index, updated: Result<(), String>) {
        if let Err(e) = updated {
            eprintln!("index: {e}, rebuilding");
            if let Err(e) = index.rebuild(&self.dir) {
                eprintln!("index: {e}");
            }
        }
    }

    fn undo(&self, path: &str, previous: Option<&str>) {
        let restored = match previous {
            Some(text) => self.put_file(path, text),
            None => fs::remove_file(self.dir.join(path)),
        };
        if let Err(e) = restored {
            eprintln!("rollback: {e}");
        }
        if let Err(e) = self.git(&["reset", "-q"]) {
            eprintln!("rollback: {e}");
        }
    }

    /// Atomic replacement: a crash never leaves a half-written note.
    fn put_file(&self, path: &str, text: &str) -> std::io::Result<()> {
        let full = self.dir.join(path);
        if let Some(parent) = full.parent() {
            create_private_dirs(parent)?;
        }
        let tmp = self.dir.with_file_name("write.tmp");
        // A leftover would keep its own mode.
        let _ = fs::remove_file(&tmp);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, &full)
    }

    fn commit(&self, author: &str, message: &str) -> Result<String, String> {
        // The message goes through the input: a sort's is too long for an argument.
        self.git_with(&["commit", "-q", "--author", &format!("{author} <agent@proust-brain.invalid>"), "-F", "-"], message)
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        self.git_with(args, "")
    }

    fn git_with(&self, args: &[&str], input: &str) -> Result<String, String> {
        let mut child = Command::new("git")
            .args(["--literal-pathspecs", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            // The volume may belong to a different user than the container's.
            .args(["-c", "safe.directory=*", "-c", "gc.autoDetach=false"])
            // The history is readable by the service user only, whatever the umask.
            .args(["-c", "core.sharedRepository=0600"])
            .args(args)
            .current_dir(&self.dir)
            .env("LC_ALL", "C")
            .env("GIT_COMMITTER_NAME", "proust-brain")
            .env("GIT_COMMITTER_EMAIL", "server@proust-brain.invalid")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git not found: {e}"))?;
        // Only `commit -F -` reads it, all of it before writing anything. Dropped to close it.
        let sent = child.stdin.take().map_or(Ok(()), |mut pipe| pipe.write_all(input.as_bytes()));
        let output = child.wait_with_output().and_then(|out| sent.map(|()| out)).map_err(|e| format!("git {}: {e}", args[0]))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(format!("git {}: {}", args[0], String::from_utf8_lossy(&output.stderr).trim()))
    }
}

fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Removes every right of group and others, without following symlinks. A file owned by another
/// user cannot be changed: it is reported and left as it is, inside a folder that is closed.
fn make_private(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if meta.file_type().is_symlink() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o077 != 0
        && let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o700))
    {
        eprintln!("permissions of {}: {e}", path.display());
    }
    if meta.is_dir() {
        fs::read_dir(path).into_iter().flatten().flatten().for_each(|f| make_private(&f.path()));
    }
}
