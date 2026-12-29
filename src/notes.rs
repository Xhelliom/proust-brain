//! Markdown notes: allowed paths, simple YAML front matter, links, secret detection.
use regex_lite::Regex;
use crate::util::content_version;
use std::{cmp::Reverse, collections::{BTreeMap, HashSet}, fs, ops::Range, path::Path, sync::OnceLock};

pub const MAX_NOTE_BYTES: usize = 256 * 1024;
const MAX_PATH_CHARS: usize = 200;
const EXCERPT_LINES: usize = 3;
const EXCERPT_CHARS: usize = 200;
/// Generated from the front matter: never a file.
pub const INDEX: &str = "index.md";
/// Instructions some agents load on their own, from any folder: reserved for the human.
const PROTECTED: [&str; 6] = ["agents.md", "agents.override.md", "claude.md", "claude.local.md", "gemini.md", "readme.md"];
const TEMPLATES_DIR: &str = "templates/";
/// Facts recorded by agents, one file a day, not yet sorted into the notes.
const JOURNAL_DIR: &str = "journal/";
/// Under a journal line in doubt. Indented, so that it never counts as a line of its own.
const QUESTION: &str = "  - Question: ";
/// Relation given to links in the text, as opposed to those in the front matter.
const MENTION: &str = "mentions";
/// A relation name is copied for every link under it: its length is bounded.
const MAX_RELATION_CHARS: usize = 64;
/// How slowly a note should fade when nobody reads it. An absent field means `NORMAL`.
const IMPORTANCE: [&str; 3] = ["high", NORMAL, "low"];
pub const NORMAL: &str = "normal";

pub struct Note {
    pub path: String,
    pub text: String,
    pub meta: BTreeMap<String, Vec<String>>,
}

impl Note {
    pub fn new(path: &str, text: &str) -> Self {
        Self { path: path.into(), text: text.into(), meta: front_matter(text) }
    }

    pub fn field(&self, key: &str) -> &str {
        self.meta.get(key).and_then(|v| v.first()).map_or("", String::as_str)
    }

    /// A value written by hand that is not one of the three counts as `NORMAL`.
    pub fn importance(&self) -> &str {
        Some(self.field("importance")).filter(|v| IMPORTANCE.contains(v)).unwrap_or(NORMAL)
    }

    fn headings(&self) -> impl Iterator<Item = &str> {
        prose(body(&self.text)).filter(|l| l.starts_with('#')).map(|l| l.trim_start_matches('#').trim())
    }

    pub fn titles(&self) -> String {
        self.headings().collect::<Vec<_>>().join(" ")
    }

    /// Names a link can use to target this note.
    pub fn names(&self) -> Vec<String> {
        let file = self.path.rsplit('/').next().unwrap_or(&self.path);
        let alias = self.meta.get("alias").into_iter().flatten().map(String::as_str);
        [self.path.as_str(), file].into_iter().chain(self.headings().next()).chain(alias).map(name_key).filter(|n| !n.is_empty()).collect()
    }

    /// (relation, target name). A front matter key holding `[[links]]` names the relation.
    pub fn relations(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for (key, values) in &self.meta {
            let relation: String = key.chars().take(MAX_RELATION_CHARS).collect();
            out.extend(values.iter().flat_map(|v| link_targets(v)).map(|t| (relation.clone(), name_key(&t))));
        }
        let mut seen: HashSet<String> = out.iter().map(|(_, t)| t.clone()).collect();
        for line in prose(body(&self.text)) {
            // Skip `inline code`: every other segment between backticks.
            for target in line.split('`').step_by(2).flat_map(link_targets).map(|t| name_key(&t)) {
                if seen.insert(target.clone()) {
                    out.push((MENTION.into(), target));
                }
            }
        }
        out
    }
}

pub fn name_key(name: &str) -> String {
    fold(name.trim().trim_end_matches(".md"))
}

/// Targets of `[[link]]`, `[[link|text]]` and `[[link#heading]]`. `[[ -f x ]]` is shell, not a link.
fn link_targets(text: &str) -> Vec<String> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| Regex::new(r"\[\[([^\[\]|#\s][^\[\]|#\n]*)([|#][^\[\]\n]*)?\]\]").expect("link pattern"));
    link.captures_iter(text).map(|c| c[1].trim().to_string()).collect()
}

/// Text without the YAML front matter.
pub fn body(text: &str) -> &str {
    let mut end = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        end += line.len();
        match (i, line.trim_end() == "---") {
            (0, false) => return text,
            (0, true) | (_, false) => {}
            (_, true) => return &text[end..],
        }
    }
    text
}

/// Lines outside code blocks.
fn prose(text: &str) -> impl Iterator<Item = &str> {
    let mut in_code = false;
    text.lines().filter(move |l| {
        let fence = l.trim_start().starts_with("```") || l.trim_start().starts_with("~~~");
        in_code ^= fence;
        !in_code && !fence
    })
}

/// Relative path of a `.md` note. Refuses anything outside the vault and hidden files (`.git`).
pub fn check_path(raw: &str) -> Result<String, String> {
    let ok_char = |c: char| c.is_alphanumeric() || "-_. ()".contains(c);
    let valid = !raw.is_empty()
        && raw.chars().count() <= MAX_PATH_CHARS
        && raw.ends_with(".md")
        && raw.split('/').all(|p| {
            !p.is_empty() && !p.starts_with(['.', '-', ' ']) && !p.ends_with(' ') && p.chars().all(ok_char)
        });
    if valid { Ok(raw.to_string()) } else { Err(format!("Invalid path: {raw}. Expected something like projects/my-project.md.")) }
}

/// What an agent may write; the owner uses the web interface instead.
pub fn check_writable(path: &str) -> Result<(), String> {
    if path.to_lowercase() == INDEX {
        return Err("index.md is generated: it follows the notes' front matter.".into());
    }
    let file = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    if PROTECTED.contains(&file.as_str()) || fold(path).starts_with(TEMPLATES_DIR) {
        return Err(format!("{path} is protected: only the owner can change it, in the web interface."));
    }
    // Only the server writes there, so that the author of a line can be trusted.
    if is_journal(path) {
        return Err(format!("{path} belongs to the journal: add to it with remember. Only the owner can change it, in the web interface."));
    }
    Ok(())
}

pub fn is_journal(path: &str) -> bool {
    fold(path).starts_with(JOURNAL_DIR)
}

pub fn journal_day(date: &str) -> String {
    format!("{JOURNAL_DIR}{date}.md")
}

/// One line of the journal. Every part must hold on one line; `|` only separates them, except in
/// the fact, which comes last.
pub fn journal_line(time: u64, name: &str, about: &str, fact: &str) -> String {
    let field = |text: &str| if text.is_empty() { "-".to_string() } else { text.replace('|', "/") };
    format!("- {:02}:{:02} UTC | {} | {} | {fact}", time % 86_400 / 3600, time % 3600 / 60, field(name), field(about))
}

/// (time, name, about, fact) of a line written by `journal_line`.
pub fn journal_entry(line: &str) -> Option<[&str; 4]> {
    let mut parts = line.strip_prefix("- ")?.splitn(4, " | ");
    Some([parts.next()?, parts.next()?, parts.next()?, parts.next()?])
}

/// The name of a journal file: its date, unless the owner added it by hand.
pub fn day_of(path: &str) -> &str {
    path.split_once('/').map_or(path, |(_, name)| name).trim_end_matches(".md")
}

/// A line of the journal that has not been sorted yet.
pub struct Waiting<'a> {
    /// Day, time and hash of the line: it does not change when other lines do, and sorts oldest first.
    pub id: String,
    pub line: &'a str,
    /// Set for a line in doubt.
    pub question: Option<&'a str>,
    /// The lines of the file it takes: its own, then the indented ones under it.
    pub lines: Range<usize>,
}

/// The waiting lines of a day, in the order of the file.
pub fn journal_waiting<'a>(path: &str, text: &'a str) -> Vec<Waiting<'a>> {
    let day = day_of(path);
    let mut found: Vec<Waiting> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.starts_with("- ") {
            let time = journal_entry(line)
                .and_then(|[time, ..]| time.strip_suffix(" UTC")?.split_once(':'))
                .map(|(h, m)| format!("{h}{m}"))
                .filter(|t| t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()));
            let id = format!("{day}.{}.{}", time.as_deref().unwrap_or("0000"), content_version(line));
            found.push(Waiting { id, line, question: None, lines: i..i + 1 });
        } else if let Some(last) = found.last_mut().filter(|w| w.lines.end == i && line.starts_with([' ', '\t']) && !line.trim().is_empty()) {
            last.lines.end = i + 1;
            last.question = last.question.or_else(|| line.strip_prefix(QUESTION));
        }
    }
    found
}

/// The day with every copy of a line removed (`None`), or kept with this question or without one.
pub fn journal_change(path: &str, text: &str, id: &str, keep: Option<Option<&str>>) -> String {
    let all: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::new();
    let mut done = 0;
    for w in journal_waiting(path, text).into_iter().filter(|w| w.id == id) {
        out.extend(all[done..w.lines.start].iter().copied());
        done = w.lines.end;
        let Some(question) = keep else { continue };
        for line in all[w.lines].iter().filter(|l| !l.starts_with(QUESTION)) {
            out += line;
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
        if let Some(question) = question {
            out += &format!("{QUESTION}{question}\n");
        }
    }
    out.extend(all[done..].iter().copied());
    out
}

/// Nothing but the title is left.
pub fn is_empty_day(text: &str) -> bool {
    text.lines().all(|l| l.trim().is_empty() || l.starts_with('#'))
}

/// An actual note: not a rules file, a template, the journal or the index.
pub fn is_content(path: &str) -> bool {
    check_writable(path).is_ok()
}

/// Reads a note without ever following a symlink.
pub fn read_file(root: &Path, path: &str) -> Result<Option<String>, String> {
    let mut full = root.to_path_buf();
    for part in path.split('/') {
        full.push(part);
        match fs::symlink_metadata(&full) {
            Ok(m) if m.file_type().is_symlink() => return Err("Symlink refused.".into()),
            Ok(_) => {}
            Err(_) => return Ok(None),
        }
    }
    if !full.is_file() {
        return Ok(None);
    }
    fs::read_to_string(&full).map(Some).map_err(|_| format!("{path} is unreadable (expected UTF-8)."))
}

/// Sorted paths of the actual notes.
pub fn paths(root: &Path) -> Vec<String> {
    files(root, is_content)
}

/// Sorted paths of the journal's days, oldest first.
pub fn journal_paths(root: &Path) -> Vec<String> {
    files(root, is_journal)
}

fn files(root: &Path, wanted: fn(&str) -> bool) -> Vec<String> {
    let mut paths = Vec::new();
    walk(root, "", &mut paths);
    paths.retain(|p| wanted(p));
    paths.sort();
    paths
}

fn walk(root: &Path, rel: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(root.join(rel)) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if name.starts_with('.') || kind.is_symlink() {
            continue;
        }
        let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        if kind.is_dir() {
            walk(root, &path, out);
        } else if path.ends_with(".md") && entry.metadata().is_ok_and(|m| m.len() <= MAX_NOTE_BYTES as u64) {
            out.push(path);
        }
    }
}

/// A header that is opened but never closed would turn the whole note into front matter.
pub fn check_front_matter(text: &str) -> Result<(), String> {
    let opened = text.lines().next().is_some_and(|l| l.trim_end() == "---");
    if opened && body(text).len() == text.len() {
        return Err("Refused: the front matter opened by --- on the first line is never closed. Add a line with only --- after the last field.".into());
    }
    Ok(())
}

/// What is written must be one of the three levels; an empty field is an absent one.
pub fn check_importance(text: &str) -> Result<(), String> {
    match front_matter(text).get("importance").map(Vec::as_slice) {
        None | Some([]) => Ok(()),
        Some([v]) if v.is_empty() || IMPORTANCE.contains(&v.as_str()) => Ok(()),
        _ => Err("Refused: importance: high, normal or low. Leave the field out when in doubt.".into()),
    }
}

/// A subset of YAML: `key: value`, `key: [a, b]`, dash lists, `>` and `|` blocks, values continued on
/// indented lines, and `[[links]]` anywhere.
fn front_matter(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut meta: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return meta;
    }
    let mut key = String::new();
    // Where dash items go: looking the key up again for each one would not be linear.
    let mut current: Option<&mut Vec<String>> = None;
    let mut lines = lines.take_while(|l| l.trim_end() != "---").peekable();
    while let Some(line) = lines.next() {
        let item = line.trim_start().strip_prefix("- ");
        let raw = match item {
            Some(item) => item,
            None => {
                let Some((k, v)) = line.split_once(':') else { continue };
                key = k.trim().to_lowercase();
                v
            }
        };
        let deeper = |next: &&str| next.trim().is_empty() || indent(next) > indent(line);
        let read = if is_block_marker(raw) {
            // Folded or literal alike: a value is shown on one line.
            let mut block: Vec<&str> = Vec::new();
            while let Some(next) = lines.next_if(deeper) {
                block.extend(Some(next.trim()).filter(|l| !l.is_empty()));
            }
            block_values(&block.join(" "))
        } else {
            let first = Some(raw.trim()).filter(|v| !v.starts_with('#')).unwrap_or("");
            let (mut value, mut quotes) = (String::new(), Quotes::default());
            quotes.push(&mut value, first);
            // Inside an open quote every indented line is text; outside, a list or a `key:` is not.
            while let Some(next) = lines.next_if(|next| {
                let t = next.trim();
                deeper(next) && (quotes.open.is_some() || !(t == "-" || t.starts_with("- ") || t.ends_with(':') || t.contains(": ")))
            }) {
                let next = next.trim();
                if next.is_empty() || (next.starts_with('#') && quotes.open.is_none()) {
                    continue;
                }
                quotes.push(&mut value, next);
            }
            values(&value)
        };
        if item.is_none() {
            let values = meta.entry(key.clone()).or_default();
            *values = read;
            current = (!key.is_empty()).then_some(values);
        } else if let Some(values) = current.as_mut() {
            values.extend(read);
        }
    }
    meta
}

/// Where quoting stands at the end of a value, so that a continued value is never read again.
#[derive(Default)]
struct Quotes {
    open: Option<char>,
    /// Past the start of the value or of a list item.
    inside: bool,
    list: bool,
    /// A backslash ended what was read.
    escaped: bool,
}

impl Quotes {
    /// Reads more text and returns where its comment starts: a " #" between quotes is text.
    fn scan(&mut self, text: &str) -> Option<usize> {
        let mut chars = text.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if std::mem::take(&mut self.escaped) {
                continue;
            }
            match self.open {
                Some('"') if c == '\\' => self.escaped = true,
                Some('\'') if c == '\'' && chars.next_if(|&(_, n)| n == '\'').is_some() => {}
                Some(q) if c == q => self.open = None,
                Some(_) => {}
                // A quote only opens a value, or an item of an inline list: not the one in "it's".
                None if !self.inside && (c == '"' || c == '\'') => (self.open, self.inside) = (Some(c), true),
                None if c == ' ' && text[i + 1..].starts_with('#') => return Some(i),
                None => self.inside = !((!self.inside && c == ' ') || (self.list && (c == '[' || c == ','))),
            }
        }
        None
    }

    /// Appends a line to a value, without its comment.
    fn push(&mut self, value: &mut String, line: &str) {
        let from = value.len();
        if from == 0 {
            self.list = line.starts_with('[');
        } else {
            value.push(' ');
        }
        value.push_str(line);
        if let Some(i) = self.scan(&value[from..]) {
            value.truncate(from + i);
        }
    }
}

/// The value without its comment. `None` while a quote stays open.
fn uncomment(v: &str) -> Option<&str> {
    let mut quotes = Quotes { list: v.starts_with('['), ..Quotes::default() };
    match quotes.scan(v) {
        Some(i) => Some(&v[..i]),
        None => quotes.open.is_none().then_some(v),
    }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// `>` or `|`, with its optional chomping and indentation indicators.
fn is_block_marker(raw: &str) -> bool {
    let v = raw.split(" #").next().unwrap_or("").trim();
    v.strip_prefix(['>', '|']).is_some_and(|x| x.chars().all(|c| c == '+' || c == '-' || c.is_ascii_digit()))
}

/// A block is plain text: no comments, quotes or inline lists to interpret.
fn block_values(text: &str) -> Vec<String> {
    let links = wrapped_links(text);
    if !links.is_empty() {
        return links;
    }
    if text.is_empty() { Vec::new() } else { vec![text.to_string()] }
}

fn wrapped_links(text: &str) -> Vec<String> {
    link_targets(text).into_iter().map(|t| format!("[[{t}]]")).collect()
}

fn values(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    // A quote that never closes is an ordinary character.
    let v = uncomment(raw).or_else(|| raw.split(" #").next()).unwrap_or("").trim();
    let links = wrapped_links(v);
    if !links.is_empty() {
        return links;
    }
    match v.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        Some(list) => list.split(',').map(unquote).filter(|x| !x.is_empty()).collect(),
        None if v.is_empty() || v.starts_with('#') => Vec::new(),
        None => vec![unquote(v)],
    }
}

/// Removes the quotes around a value, not the ones that belong to it.
fn unquote(v: &str) -> String {
    let v = v.trim();
    for (quote, escaped) in [('"', "\\\""), ('\'', "''")] {
        if let Some(inner) = v.strip_prefix(quote).and_then(|x| x.strip_suffix(quote))
            && !inner.replace(escaped, "").contains(quote)
        {
            return inner.to_string();
        }
    }
    v.to_string()
}

/// Lowercase without accents: "café" and "cafe" find each other.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars().flat_map(char::to_lowercase) {
        match c {
            'à' | 'á' | 'â' | 'ä' | 'ã' | 'å' => out.push('a'),
            'ç' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' => out.push('e'),
            'ì' | 'í' | 'î' | 'ï' => out.push('i'),
            'ñ' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'ö' | 'õ' => out.push('o'),
            'ù' | 'ú' | 'û' | 'ü' => out.push('u'),
            'ÿ' | 'ý' => out.push('y'),
            'œ' => out.push_str("oe"),
            'æ' => out.push_str("ae"),
            '\u{300}'..='\u{36f}' => {}
            '’' => out.push('\''),
            _ => out.push(c),
        }
    }
    out
}

/// The lines holding the most distinct words, best first. Words match at the start of a word only.
/// The front matter answers only when the body cannot: its summary is already shown with the hit.
pub fn excerpts(text: &str, terms: &[String]) -> Vec<String> {
    let header = text[..text.len() - body(text).len()].lines().count();
    let mut found: Vec<(usize, usize, &str)> = text
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let folded = fold(line);
            let score = terms.iter().filter(|t| starts_a_word(&folded, t)).count();
            (score > 0).then_some((score, i, line))
        })
        .collect();
    if found.iter().any(|&(_, i, _)| i >= header) {
        found.retain(|&(_, i, _)| i >= header);
    }
    found.sort_by_key(|&(score, i, _)| (Reverse(score), i));
    found
        .into_iter()
        .take(EXCERPT_LINES)
        .map(|(_, i, l)| format!("l.{}: {}", i + 1, l.trim().chars().take(EXCERPT_CHARS).collect::<String>()))
        .collect()
}

fn starts_a_word(line: &str, term: &str) -> bool {
    line.match_indices(term).any(|(i, _)| !line[..i].ends_with(char::is_alphanumeric))
}

/// A safety net, not a guarantee: known secret formats and "password: value".
pub fn find_secret(text: &str) -> Option<&'static str> {
    static RULES: OnceLock<Vec<(&str, Regex)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            ("private key", r"-----BEGIN [A-Z ]*PRIVATE KEY"),
            ("age key", r"AGE-SECRET-KEY-1[0-9A-Z]{20,}"),
            ("proust-brain token", r"\bproust_[A-Za-z0-9_-]{40,}"),
            ("GitHub token", r"\b(gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,})"),
            ("GitLab token", r"\bglpat-[A-Za-z0-9_-]{20,}"),
            ("npm token", r"\bnpm_[A-Za-z0-9]{36}"),
            ("AWS key", r"\b(AKIA|ASIA)[0-9A-Z]{16}\b"),
            ("AWS key", r#"(?i)aws_secret_access_key["'`* ]*[:=]["'`* ]*[a-z0-9/+]{40}"#),
            ("Google API key", r"\bAIza[0-9A-Za-z_-]{35}"),
            ("API key", r"\bsk-[A-Za-z0-9_-]{20,}"),
            ("Stripe key", r"\b[rs]k_(live|test)_[0-9A-Za-z]{20,}"),
            ("Slack token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
            ("Telegram bot token", r"\b[0-9]{8,10}:AA[A-Za-z0-9_-]{32,}"),
            ("JWT", r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\."),
            ("credentials in a URL", r"[a-z][a-z0-9+.-]*://[^\s/:@]+:[^\s/@]{6,}@"),
        ]
        .map(|(name, re)| (name, Regex::new(re).expect("secret pattern")))
        .into()
    });
    if let Some((name, _)) = rules.iter().find(|(_, re)| re.is_match(text)) {
        return Some(name);
    }
    // "key: value", "KEY=value", "Bearer value" and, for passwords only, "password is value".
    static ASSIGN: OnceLock<[Regex; 3]> = OnceLock::new();
    let [assign, bearer, loose] = ASSIGN.get_or_init(|| {
        [
            r#"(?i)(mot de passe|mdp|password|passwd|secret|token|api[_ -]?key|cl[eé] api)(?:[_-](?:access[_-])?key)?(?: +(?:est|is))?["'`* ]*[:=]["'`* ]*([^\s"'`]{8,})"#,
            r"(?i)\bbearer +([A-Za-z0-9._~+/=-]{16,})",
            r#"(?i)(?:mot de passe|mdp|password|passwd)(?: +(?:est|is) +|[ _-]+)["'`*]*([^\s"'`]{8,})"#,
        ]
        .map(|re| Regex::new(re).expect("assignment pattern"))
    });
    let trim = |value: &str| value.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '*']).to_string();
    let found = |re: &Regex, secret: fn(&str) -> bool| re.captures_iter(text).any(|c| secret(&trim(&c[1])));
    let assigned = assign.captures_iter(text).any(|c| {
        let (keyword, value) = (c[1].to_lowercase(), trim(&c[2]));
        // Only a password is expected to be words: "token: GoogleSecretManager" says where it is.
        let password = ["mot", "mdp", "pass"].iter().any(|p| keyword.starts_with(p));
        is_value(&value) || (password && is_passphrase(&value))
    });
    (assigned || found(bearer, is_mixed) || found(loose, is_strong)).then_some("password or key")
}

fn is_mixed(value: &str) -> bool {
    value.chars().any(|c| c.is_ascii_digit()) && value.chars().any(char::is_alphabetic)
}

/// Letters and digits in both cases: what a generated secret looks like.
fn looks_random(value: &str) -> bool {
    is_mixed(value) && value.chars().any(char::is_lowercase) && value.chars().any(char::is_uppercase)
}

/// Without `:` or `=`, anything less than a random-looking value is taken for prose.
fn is_strong(value: &str) -> bool {
    // "1Password", "Argon2id", "SHA512crypt": a product or an algorithm. Digits at the end stay a password.
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| {
        Regex::new(r"^([0-9][A-Z][a-z]{3,}|([A-Z][a-z]{2,}|[A-Z]{3,})[0-9]{1,3}[a-z]{2,5})$").expect("name pattern")
    });
    looks_random(value) && !name.is_match(value) && !is_reference(value)
}

/// What follows `:` or `=`: letters with digits.
fn is_value(value: &str) -> bool {
    is_mixed(value) && !is_reference(value)
}

/// Several words glued together, such as "CorrectHorseBattery".
fn is_passphrase(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let humps = chars.windows(2).filter(|w| w[0].is_lowercase() && w[1].is_uppercase()).count();
    chars.len() >= 16 && humps >= 2 && chars.iter().all(|c| c.is_alphabetic())
}

/// Where a secret is stored, not the secret: a placeholder, a link, a path or an address.
fn is_reference(value: &str) -> bool {
    value.contains("[[")
        || value.contains("://")
        || value.starts_with(['$', '<', '{', '/', '~', '.'])
        // A path, unless one of its parts looks random.
        || (value.contains('/') && !value.split('/').any(|part| looks_random(part) && !is_numbered_name(part)))
}

/// An entry such as "Server1" or "NAS-02": words, then a short number.
fn is_numbered_name(part: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| Regex::new(r"^([A-Z]+|([A-Z]?[a-z]{2,})+)[-_]?[0-9]{1,3}$").expect("numbered name pattern"));
    name.is_match(part)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for p in ["../x.md", "a/../b.md", "/etc/x.md", ".git/x.md", "a//b.md", "a.txt", "a\\b.md", "", "-x.md", "a/\n.md"] {
            assert!(check_path(p).is_err(), "{p:?}");
        }
        for p in ["index.md", "projects/my-project.md", "homelab/Café network.md"] {
            assert!(check_path(p).is_ok(), "{p:?}");
        }
    }

    #[test]
    fn rules_and_templates_are_protected() {
        for p in ["AGENTS.md", "AGENTS.override.md", "a/Agents.Override.md", "Claude.md", "README.md", "templates/project.md", "Templates/x.md", "projects/CLAUDE.md", "a/b/agents.md", "index.md"] {
            assert!(check_writable(p).is_err(), "{p}");
        }
        assert!(check_writable("projects/index.md").is_ok());
    }

    #[test]
    fn front_matter_subset() {
        let n = Note::new("a.md", "---\ntype: project\nstatus: active # idea | active\nstack: [Rust, \"C#\"]\nalias:\n  - One\n  - Two\nrepo:\n---\n# A");
        assert_eq!(n.field("status"), "active");
        assert_eq!(n.meta["stack"], ["Rust", "C#"]);
        assert_eq!(n.meta["alias"], ["One", "Two"]);
        assert_eq!(n.field("repo"), "");
    }

    #[test]
    fn front_matter_block_values() {
        for marker in [">", "|", ">-", "|+", "> # short"] {
            let n = Note::new("a.md", &format!("---\nsummary: {marker}\n  Two lines:\n  - not an item\n\n  and the end # kept\nstatus: active\n---\n# A"));
            assert_eq!(n.meta["summary"], ["Two lines: - not an item and the end # kept"], "{marker}");
            assert_eq!(n.field("status"), "active", "{marker}");
        }
        let n = Note::new("a.md", "---\ndepends_on: >\n  [[a]]\n  [[b]]\nsummary: |\n---\n");
        assert_eq!(n.meta["depends_on"], ["[[a]]", "[[b]]"]);
        assert_eq!(n.field("summary"), "");
    }

    #[test]
    fn front_matter_continued_values() {
        let n = Note::new(
            "a.md",
            "---\nsummary: foo\n  bar # comment\n  # another\n\n  http://x\nowner: # who\n  someone\ntitle: \"one\n  two: #3\"\n\
             alias:\n- first\n  half\n- second\nstack: [a,\n  b]\nnested:\n  child: kept\n---\n",
        );
        assert_eq!(n.field("summary"), "foo bar http://x");
        assert_eq!(n.field("owner"), "someone");
        assert_eq!(n.field("title"), "one two: #3");
        assert_eq!(n.meta["alias"], ["first half", "second"]);
        assert_eq!(n.meta["stack"], ["a", "b"]);
        assert_eq!(n.field("child"), "kept");
    }

    #[test]
    fn front_matter_hash_in_quotes() {
        let n = Note::new(
            "a.md",
            "---\nsummary: \"ticket #12\" # comment\nsingle: 'it''s #1'\nescaped: \"say \\\"#2 #3\"\nlist: [\"a #1\", 'b #2'] # c\n\
             alias:\n  - \"ticket #4\"\nplain: it's here # comment\nopen: \"a # b\n---\n",
        );
        assert_eq!(n.field("summary"), "ticket #12");
        assert_eq!(n.field("single"), "it''s #1");
        assert_eq!(n.field("escaped"), r##"say \"#2 #3"##);
        assert_eq!(n.meta["list"], ["a #1", "b #2"]);
        assert_eq!(n.meta["alias"], ["ticket #4"]);
        assert_eq!(n.field("plain"), "it's here");
        assert_eq!(n.field("open"), "\"a");
    }

    #[test]
    fn front_matter_block_in_list() {
        let n = Note::new("a.md", "---\nalias:\n  - >\n    two\n    lines # kept\n  - |-\n    other\n  - last\nstatus: active\n---\n");
        assert_eq!(n.meta["alias"], ["two lines # kept", "other", "last"]);
        assert_eq!(n.field("status"), "active");
    }

    #[test]
    fn front_matter_empty_dash_item() {
        for dash in ["- ", "-"] {
            for indent in ["", "  "] {
                let n = Note::new("a.md", &format!("---\nalias:\n{indent}{dash}\nsummary: foo\n  {dash}\n---\n"));
                assert!(n.meta["alias"].is_empty(), "{indent:?}{dash:?}");
                assert_eq!(n.meta["summary"], ["foo"], "{indent:?}{dash:?}");
            }
        }
        assert_eq!(Note::new("a.md", "---\nsummary: \"a\n  -\n  b\"\n---\n").field("summary"), "a - b");
    }

    #[test]
    fn front_matter_quotes() {
        let read = |raw: &str| Note::new("a.md", &format!("---\nsummary: {raw}\n---\n")).field("summary").to_string();
        for kept in [r#"Base: relais "été""#, r#""été" et "hiver""#, "Les 'relais'", r#""open"#] {
            assert_eq!(read(kept), kept);
        }
        assert_eq!(read(r#""Base: relais""#), "Base: relais");
        assert_eq!(read("'l''été'"), "l''été");
        assert_eq!(read(r#""say \"hi\"""#), r#"say \"hi\""#);
    }

    #[test]
    fn relations() {
        let text = "---\nhosted_on: [[NAS]]\ndepends_on: [\"[[authentik]]\", '[[traefik|the proxy]]']\nstack: [rust]\n---\n\
            # My title\nSee [[Café#vlan]] and [[nas]].\n```sh\n[[fake]]\n```\nCode `[[fake]]`, `if [[ -f x ]]` and [[ -f y ]].";
        let r = Note::new("projects/a.md", text).relations();
        let r: Vec<(&str, &str)> = r.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        assert_eq!(r, [("depends_on", "authentik"), ("depends_on", "traefik"), ("hosted_on", "nas"), ("mentions", "cafe")]);
        assert_eq!(Note::new("projects/a.md", text).names(), ["projects/a", "a", "my title"]);
        assert_eq!(Note::new("a.md", "---\ndepends_on: [[a]], [[b]]\n---\n").relations().len(), 2);
    }

    #[test]
    fn body_without_front_matter() {
        assert_eq!(body("---\na: b\n---\n# T\n---\nx"), "# T\n---\nx");
        assert_eq!(body("# T\n---\nx"), "# T\n---\nx");
        assert_eq!(body(""), "");
    }

    #[test]
    fn excerpts_rank_body_lines_by_distinct_word_starts() {
        let text = "---\nstatus: active\nsummary: Accès à la machine de sauvegarde\nalias: [coffre]\n---\n\
            # Sauvegarde\nDémarrage automatique de la machine.\nAccès remote de début.\nLe compte admin.\n\
            Mot de passe à changer après la première connexion.";
        let find = |query: &str| excerpts(text, &crate::index::search_terms(query).unwrap());
        let found = find("mot de passe à changer");
        assert_eq!(found[0], "l.10: Mot de passe à changer après la première connexion.");
        assert_eq!(found.len(), 3);
        assert!(!found.iter().any(|e| e.starts_with("l.2:") || e.starts_with("l.3:")), "{found:?}");
        // Word starts only: "mot" is not found inside "remote".
        assert_eq!(find("mot"), ["l.10: Mot de passe à changer après la première connexion."]);
        // The front matter still answers when the body cannot.
        assert_eq!(find("coffre"), ["l.4: alias: [coffre]"]);
    }

    #[test]
    fn secrets() {
        for s in [
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "mot de passe : Azerty1234",
            "**Token** = `abcd1234efgh`",
            "postgres://user:hunter22@db/x",
            &format!("ghp_{}", "a1".repeat(18)),
        ] {
            assert!(find_secret(s).is_some(), "{s}");
        }
        for s in [
            "Secret: in the password manager",
            "token: secret/homelab/app1",
            "password: ${DB_PASSWORD1}",
            "The token expires after 3600 seconds",
            "git@github.com:example/notes.git",
        ] {
            assert!(find_secret(s).is_none(), "{s}");
        }
    }
}
