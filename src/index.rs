//! SQLite index: full-text search and relation graph.
//!
//! Disposable: rebuilt from the notes at every startup, then kept up to date write by write.
use crate::notes::{self, Note, fold, name_key};
use rusqlite::{Connection, Row, params};
use std::{collections::HashSet, fs, os::unix::fs::OpenOptionsExt, path::Path};

const SCHEMA: &str = "
PRAGMA journal_mode = MEMORY;
PRAGMA synchronous = OFF;
CREATE TABLE notes (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, status TEXT NOT NULL, importance TEXT NOT NULL, summary TEXT NOT NULL);
CREATE TABLE fields (note INTEGER NOT NULL, field TEXT NOT NULL, value TEXT NOT NULL);
CREATE INDEX fields_note ON fields (note, field);
CREATE TABLE names (name TEXT NOT NULL, note INTEGER NOT NULL, PRIMARY KEY (name, note)) WITHOUT ROWID;
CREATE INDEX names_note ON names (note);
CREATE TABLE links (note INTEGER NOT NULL, relation TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY (note, relation, target)) WITHOUT ROWID;
CREATE INDEX links_target ON links (target);
CREATE VIRTUAL TABLE fts USING fts5 (path, alias, summary, headings, body, content='', contentless_delete=1, tokenize='unicode61');
CREATE VIRTUAL TABLE journal USING fts5 (path UNINDEXED, line UNINDEXED, text, tokenize='unicode61');
";
/// Shared filters: ?1 folder, ?2 type, ?3 status, ?4 technology, ?5 importance.
const FILTER: &str = "(?1 = '' OR substr(n.path, 1, length(?1)) = ?1)
 AND (?2 = '' OR EXISTS (SELECT 1 FROM fields c WHERE c.note = n.id AND c.field = 'type' AND c.value = ?2))
 AND (?3 = '' OR EXISTS (SELECT 1 FROM fields c WHERE c.note = n.id AND c.field = 'status' AND c.value = ?3))
 AND (?4 = '' OR EXISTS (SELECT 1 FROM fields c WHERE c.note = n.id AND c.field = 'stack' AND c.value = ?4))
 AND (?5 = '' OR n.importance = ?5)";
const MAX_EDGES: usize = 100;
/// A search costs words × text read: both sides are bounded.
const MAX_QUERY_CHARS: usize = 500;
pub const MAX_QUERY_WORDS: usize = 32;
/// The relations that carry a failure from one note to the next, hence the only ones chained.
const DEPENDENCIES: [&str; 2] = ["hosted_on", "depends_on"];

pub struct Index {
    db: Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub path: String,
    pub status: String,
    pub importance: String,
    pub summary: String,
}

#[derive(Default)]
pub struct Filter<'a> {
    pub folder: &'a str,
    pub kind: &'a str,
    pub status: &'a str,
    pub stack: &'a str,
    pub importance: &'a str,
}

impl Filter<'_> {
    fn values(&self) -> [String; 5] {
        let folder = self.folder.trim_matches('/');
        [if folder.is_empty() { String::new() } else { format!("{folder}/") }, fold(self.kind), fold(self.status), fold(self.stack), fold(self.importance)]
    }
}

/// `from` declares the relation, `to` is its target.
pub struct Edge {
    pub level: usize,
    pub from: String,
    pub relation: String,
    pub to: String,
    /// The note discovered through this relation.
    pub found: Item,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

fn item(row: &Row) -> rusqlite::Result<Item> {
    Ok(Item { path: row.get(0)?, status: row.get(1)?, summary: row.get(2)?, importance: row.get(3)? })
}

fn text(e: rusqlite::Error) -> String {
    format!("index: {e}")
}

impl Index {
    pub fn create(file: &Path) -> Result<Self, String> {
        match fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("previous index: {e}")),
            _ => {}
        }
        // SQLite would create it readable by everyone: an empty file is a new database.
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file).map_err(|e| format!("index: {e}"))?;
        let db = Connection::open(file).map_err(text)?;
        db.execute_batch(SCHEMA).map_err(text)?;
        Ok(Self { db })
    }

    pub fn rebuild(&mut self, root: &Path) -> Result<(), String> {
        let tx = self.db.transaction().map_err(text)?;
        tx.execute_batch("DELETE FROM notes; DELETE FROM fields; DELETE FROM names; DELETE FROM links; DELETE FROM fts; DELETE FROM journal;").map_err(text)?;
        for path in notes::paths(root) {
            match notes::read_file(root, &path) {
                Ok(Some(content)) => insert(&tx, &Note::new(&path, &content)).map_err(text)?,
                Ok(None) => {}
                Err(e) => eprintln!("note skipped: {e}"),
            }
        }
        for path in notes::journal_paths(root) {
            match notes::read_file(root, &path) {
                Ok(Some(content)) => insert_journal(&tx, &path, &content).map_err(text)?,
                Ok(None) => {}
                Err(e) => eprintln!("journal skipped: {e}"),
            }
        }
        tx.commit().map_err(text)
    }

    pub fn put(&mut self, path: &str, content: &str) -> Result<(), String> {
        if !notes::is_content(path) && !notes::is_journal(path) {
            return Ok(());
        }
        let tx = self.db.transaction().map_err(text)?;
        if notes::is_journal(path) {
            insert_journal(&tx, path, content).map_err(text)?;
        } else {
            delete(&tx, path).map_err(text)?;
            insert(&tx, &Note::new(path, content)).map_err(text)?;
        }
        tx.commit().map_err(text)
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        let tx = self.db.transaction().map_err(text)?;
        delete(&tx, path).map_err(text)?;
        tx.commit().map_err(text)
    }

    /// Notes containing every word or, failing that, at least one (`true`). Words also match as prefixes.
    pub fn search(&self, query: &str, filter: &Filter, limit: usize) -> Result<(Vec<Item>, bool), String> {
        let terms: Vec<String> = search_terms(query)?.iter().map(|t| format!("\"{t}\"*")).collect();
        if terms.is_empty() {
            return Ok((Vec::new(), false));
        }
        let all = self.matching(&terms.join(" AND "), filter, limit)?;
        if !all.is_empty() || terms.len() == 1 {
            return Ok((all, false));
        }
        Ok((self.matching(&terms.join(" OR "), filter, limit)?, true))
    }

    fn matching(&self, expression: &str, filter: &Filter, limit: usize) -> Result<Vec<Item>, String> {
        let [folder, kind, status, stack, importance] = filter.values();
        let sql = format!(
            "SELECT n.path, n.status, n.summary, n.importance FROM fts JOIN notes n ON n.id = fts.rowid WHERE fts MATCH ?6 AND {FILTER}
             ORDER BY bm25(fts, 10.0, 10.0, 5.0, 5.0, 1.0), n.path LIMIT ?7"
        );
        let mut q = self.db.prepare_cached(&sql).map_err(text)?;
        q.query_map(params![folder, kind, status, stack, importance, expression, limit as i64], item).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }

    /// (day's file, line) of the journal, newest first; all words or, if `any_word` allows it, at least one.
    pub fn search_journal(&self, query: &str, any_word: bool, limit: usize) -> Result<Vec<(String, String)>, String> {
        let terms: Vec<String> = search_terms(query)?.iter().map(|t| format!("\"{t}\"*")).collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let matching = |expression: String| -> Result<Vec<(String, String)>, String> {
            let mut q = self
                .db
                .prepare_cached("SELECT path, line FROM journal WHERE journal MATCH ?1 ORDER BY path DESC, rowid DESC LIMIT ?2")
                .map_err(text)?;
            q.query_map(params![expression, limit as i64], |r| Ok((r.get(0)?, r.get(1)?))).map_err(text)?.collect::<Result<_, _>>().map_err(text)
        };
        let all = matching(terms.join(" AND "))?;
        if all.is_empty() && any_word && terms.len() > 1 { matching(terms.join(" OR ")) } else { Ok(all) }
    }

    /// Sorted by path, archived notes last.
    pub fn list(&self, filter: &Filter) -> Result<Vec<Item>, String> {
        let [folder, kind, status, stack, importance] = filter.values();
        let sql = format!("SELECT n.path, n.status, n.summary, n.importance FROM notes n WHERE {FILTER} ORDER BY n.status = 'archived', n.path");
        let mut q = self.db.prepare_cached(&sql).map_err(text)?;
        q.query_map(params![folder, kind, status, stack, importance], item).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }

    /// Notes with this name: file name, path, title or alias.
    pub fn resolve(&self, name: &str) -> Result<Vec<String>, String> {
        let mut q = self
            .db
            .prepare_cached("SELECT n.path FROM names m JOIN notes n ON n.id = m.note WHERE m.name = ?1 ORDER BY n.path")
            .map_err(text)?;
        q.query_map([name_key(name)], |r| r.get(0)).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }

    /// (relation, note) in a given direction.
    fn neighbours(&self, path: &str, outgoing: bool) -> Result<Vec<(String, Item)>, String> {
        let sql = if outgoing {
            "SELECT DISTINCT b.path, b.status, b.summary, b.importance, l.relation FROM notes a JOIN links l ON l.note = a.id
             JOIN names m ON m.name = l.target JOIN notes b ON b.id = m.note WHERE a.path = ?1 AND b.id <> a.id ORDER BY l.relation, b.path"
        } else {
            "SELECT DISTINCT b.path, b.status, b.summary, b.importance, l.relation FROM notes a JOIN names m ON m.note = a.id
             JOIN links l ON l.target = m.name JOIN notes b ON b.id = l.note WHERE a.path = ?1 AND b.id <> a.id ORDER BY l.relation, b.path"
        };
        let mut q = self.db.prepare_cached(sql).map_err(text)?;
        q.query_map([path], |r| Ok((r.get(4)?, item(r)?))).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }

    /// Breadth-first; each relation is returned once. Every relation of `start` is returned, but only
    /// `DEPENDENCIES` are chained further. `true`: truncated result.
    pub fn related(&self, start: &str, depth: usize, direction: Direction) -> Result<(Vec<Edge>, bool), String> {
        let mut seen = HashSet::from([start.to_string()]);
        let mut known = HashSet::new();
        let mut edges = Vec::new();
        let mut frontier = vec![start.to_string()];
        for level in 1..=depth {
            let mut next = Vec::new();
            for here in &frontier {
                for outgoing in [true, false] {
                    if direction == if outgoing { Direction::Incoming } else { Direction::Outgoing } {
                        continue;
                    }
                    for (relation, found) in self.neighbours(here, outgoing)? {
                        let dependency = DEPENDENCIES.contains(&relation.as_str());
                        if level > 1 && !dependency {
                            continue;
                        }
                        let (from, to) = if outgoing { (here.clone(), found.path.clone()) } else { (found.path.clone(), here.clone()) };
                        if !known.insert((from.clone(), relation.clone(), to.clone())) {
                            continue;
                        }
                        if edges.len() == MAX_EDGES {
                            return Ok((edges, true));
                        }
                        if dependency && seen.insert(found.path.clone()) {
                            next.push(found.path.clone());
                        }
                        edges.push(Edge { level, from, relation, to, found });
                    }
                }
            }
            frontier = next;
        }
        Ok((edges, false))
    }

    /// (note, target name) for links that lead nowhere. Without a path: all notes.
    pub fn broken(&self, path: Option<&str>) -> Result<Vec<(String, String)>, String> {
        let mut q = self
            .db
            .prepare_cached(
                "SELECT DISTINCT n.path, l.target FROM links l JOIN notes n ON n.id = l.note
                 WHERE (?1 IS NULL OR n.path = ?1) AND NOT EXISTS (SELECT 1 FROM names m WHERE m.name = l.target) ORDER BY 1, 2",
            )
            .map_err(text)?;
        q.query_map([path], |r| Ok((r.get(0)?, r.get(1)?))).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }

    /// Notes with no relation in either direction.
    pub fn isolated(&self) -> Result<Vec<String>, String> {
        let mut q = self
            .db
            .prepare_cached(
                "SELECT n.path FROM notes n WHERE NOT EXISTS (SELECT 1 FROM links l WHERE l.note = n.id)
                 AND NOT EXISTS (SELECT 1 FROM names m JOIN links l ON l.target = m.name WHERE m.note = n.id) ORDER BY 1",
            )
            .map_err(text)?;
        q.query_map([], |r| r.get(0)).map_err(text)?.collect::<Result<_, _>>().map_err(text)
    }
}

fn delete(db: &Connection, path: &str) -> rusqlite::Result<()> {
    for sql in [
        "DELETE FROM fields WHERE note = (SELECT id FROM notes WHERE path = ?1)",
        "DELETE FROM names WHERE note = (SELECT id FROM notes WHERE path = ?1)",
        "DELETE FROM links WHERE note = (SELECT id FROM notes WHERE path = ?1)",
        "DELETE FROM fts WHERE rowid = (SELECT id FROM notes WHERE path = ?1)",
        "DELETE FROM notes WHERE path = ?1",
    ] {
        db.execute(sql, [path])?;
    }
    Ok(())
}

/// Replaces what was indexed for this day; only list items are facts. Only what a line is about and
/// its fact are searched, not the time or the connection's name; a line changed by hand, whole.
fn insert_journal(db: &Connection, path: &str, content: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM journal WHERE path = ?1", [path])?;
    for line in content.lines().filter(|l| l.starts_with("- ")) {
        let searched = notes::journal_entry(line).map_or_else(|| line.to_string(), |[_, _, about, fact]| format!("{about} {fact}"));
        db.prepare_cached("INSERT INTO journal (path, line, text) VALUES (?1, ?2, ?3)")?.execute(params![path, line, fold(&searched)])?;
    }
    Ok(())
}

fn insert(db: &Connection, note: &Note) -> rusqlite::Result<()> {
    db.prepare_cached("INSERT INTO notes (path, status, importance, summary) VALUES (?1, ?2, ?3, ?4)")?.execute(params![
        note.path,
        note.field("status"),
        note.importance(),
        note.field("summary")
    ])?;
    let id = db.last_insert_rowid();
    for key in ["type", "status", "stack"] {
        for value in note.meta.get(key).into_iter().flatten() {
            db.prepare_cached("INSERT INTO fields VALUES (?1, ?2, ?3)")?.execute(params![id, key, fold(value)])?;
        }
    }
    for name in note.names() {
        db.prepare_cached("INSERT OR IGNORE INTO names VALUES (?1, ?2)")?.execute(params![name, id])?;
    }
    for (relation, target) in note.relations() {
        db.prepare_cached("INSERT OR IGNORE INTO links VALUES (?1, ?2, ?3)")?.execute(params![id, relation, target])?;
    }
    let alias = note.meta.get("alias").map(|v| v.join(" ")).unwrap_or_default();
    db.prepare_cached("INSERT INTO fts (rowid, path, alias, summary, headings, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?.execute(params![
        id,
        fold(note.path.trim_end_matches(".md")),
        fold(&alias),
        fold(note.field("summary")),
        fold(&note.titles()),
        fold(&note.text)
    ])?;
    Ok(())
}

/// Distinct query words, without accents or FTS syntax characters.
pub fn search_terms(query: &str) -> Result<Vec<String>, String> {
    let too_long = || format!("Query too long ({MAX_QUERY_CHARS} characters and {MAX_QUERY_WORDS} different words at most): search again with a few keywords.");
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(too_long());
    }
    let mut seen = HashSet::new();
    let terms: Vec<String> = fold(query)
        .split_whitespace()
        .map(|t| t.replace('"', " ").trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|t| !t.is_empty() && seen.insert(t.clone()))
        .collect();
    if terms.len() > MAX_QUERY_WORDS { Err(too_long()) } else { Ok(terms) }
}
