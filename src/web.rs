//! The owner's interface: browse, read and fix notes. Private port only.
use crate::{
    App,
    index::{Direction, Filter, Index, Item},
    notes::{self, Note},
    pages::{check_form, check_user, csrf, message, page},
    stats::{self, Figures, RECENT_DAYS},
    tools::{self, Outcome},
    util::{content_version, date, html, now},
};
use axum::{
    extract::{Form, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag};
use std::{collections::HashMap, sync::Arc};

const MAX_RESULTS: usize = 50;
const MAX_MOST_OPENED: usize = 20;
const MAX_UNOPENED: usize = 50;
/// Without an opening for this long, a note is listed as not opened for a long time.
const UNOPENED_DAYS: u32 = 90;
/// Lines shown on the journal page; older days are only linked.
const MAX_JOURNAL_SHOWN: usize = 500;
const SORTED_DAYS: u32 = 30;
const MAX_SORTED_SHOWN: usize = 500;
type Params = HashMap<String, String>;

fn get<'a>(params: &'a Params, key: &str) -> &'a str {
    params.get(key).map_or("", String::as_str)
}

/// Works for URL paths and query parameters alike.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_./".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn link(path: &str) -> String {
    format!("<a href=\"/note/{}\">{}</a>", encode(path), html(path))
}

fn items(list: &[Item]) -> String {
    let row = |i: &Item| {
        let mut details = vec![i.status.clone(), tools::level(i)];
        details.retain(|d| !d.is_empty());
        let details = if details.is_empty() { String::new() } else { format!(" ({})", html(&details.join(", "))) };
        format!("<li>{}{details}<br><span>{}</span></li>", link(&i.path), html(&i.summary))
    };
    format!("<ul class=\"notes\">{}</ul>", list.iter().map(row).collect::<String>())
}

fn times(n: u32) -> String {
    if n == 1 { "1 time".into() } else { format!("{n} times") }
}

fn day(day: u32) -> String {
    date(u64::from(day) * 86_400)
}

/// The figures leave out the visit being shown, which would otherwise always be the last one.
fn usage_line(seen: Figures) -> String {
    let text = match seen.last {
        None => "No opening recorded before this visit.".to_string(),
        Some(last) => format!("Before this visit: opened {} in the last {RECENT_DAYS} days, last on {}.", times(seen.recent), day(last)),
    };
    format!("<p class=\"usage\">{text}</p>")
}

/// Checks the identity, then works off the event loop.
async fn owner_only(
    app: Arc<App>,
    headers: HeaderMap,
    work: impl FnOnce(&App) -> Result<Response, String> + Send + 'static,
) -> Response {
    if let Err(r) = check_user(&app, &headers) {
        return r;
    }
    match tokio::task::spawn_blocking(move || work(&app)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => message(StatusCode::BAD_REQUEST, &e),
        Err(_) => message(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error."),
    }
}

pub async fn home(State(app): State<Arc<App>>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    owner_only(app, headers, move |app| {
        let query = get(&params, "q");
        let index = app.vault.lock();
        let mut body = format!(
            "<form><input type=\"text\" name=\"q\" value=\"{}\" placeholder=\"Search\" aria-label=\"Search\"></form>\
             <p>New note: <a href=\"/edit?template=project\">project</a>, <a href=\"/edit?template=service\">service</a>, \
             <a href=\"/edit?template=machine\">machine</a>. Rules for agents: {}.</p>",
            html(query),
            link("AGENTS.md")
        );
        if !query.trim().is_empty() {
            let (hits, _) = index.search(query, &Filter::default(), MAX_RESULTS)?;
            body += &if hits.is_empty() { "<p>No note found.</p>".into() } else { items(&hits) };
            return Ok(page(StatusCode::OK, "Notes", &body));
        }
        let all = index.list(&Filter::default())?;
        let folder = |i: &Item| i.path.split_once('/').map_or("top level", |(f, _)| f).to_string();
        let mut folders: Vec<String> = all.iter().map(folder).collect();
        folders.sort();
        folders.dedup();
        for name in folders {
            let inside: Vec<Item> = all.iter().filter(|i| folder(i) == name).cloned().collect();
            body += &format!("<h2>{} ({})</h2>{}", html(&name), inside.len(), items(&inside));
        }
        let broken = index.broken(None)?;
        if !broken.is_empty() {
            let rows: String = broken.iter().map(|(from, to)| format!("<li>{} → {}</li>", link(from), html(to))).collect();
            body += &format!("<h2>Links to missing notes ({})</h2><ul>{rows}</ul>", broken.len());
        }
        Ok(page(StatusCode::OK, "Notes", &body))
    })
    .await
}

pub async fn show(State(app): State<Arc<App>>, headers: HeaderMap, Path(path): Path<String>) -> Response {
    owner_only(app, headers, move |app| {
        let path = notes::check_path(&path)?;
        let Some(text) = app.vault.read(&path)? else {
            return Ok(message(StatusCode::NOT_FOUND, "This note does not exist."));
        };
        let index = app.vault.lock();
        let note = Note::new(&path, &text);
        let meta: String = note
            .meta
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("<tr><th>{}</th><td>{}</td></tr>", html(k), html(&v.join(", "))))
            .collect();
        let relations: String = index
            .related(&path, 1, Direction::Both)?
            .0
            .iter()
            .map(|e| {
                let name = |p: &str| if p == path { "this note".to_string() } else { link(p) };
                format!("<li>{} → {} → {}</li>", name(&e.from), html(&e.relation), name(&e.to))
            })
            .collect();
        let delete = if notes::is_content(&path) { format!("<a href=\"/delete?path={}\" class=\"button danger\">Delete</a>", encode(&path)) } else { String::new() };
        let mut body = format!("<p class=\"actions\"><a href=\"/edit?path={}\" class=\"button\">Edit</a>{delete}</p>", encode(&path));
        // Counting waits on the disk: not while the notes are locked.
        let rendered = render(&index, notes::body(&text));
        drop(index);
        if !notes::is_journal(&path) {
            if let Some(seen) = app.stats.of(&path) {
                body += &usage_line(seen);
            }
            app.stats.record(&path, stats::OWNER);
        }
        if !meta.is_empty() {
            body += &format!("<table class=\"meta\">{meta}</table>");
        }
        body += &rendered;
        if !relations.is_empty() {
            body += &format!("<h2>Relations</h2><ul>{relations}</ul>");
        }
        Ok(page(StatusCode::OK, &path, &body))
    })
    .await
}

/// One journal line as a list item's content.
fn fact(line: &str) -> String {
    match notes::journal_entry(line) {
        Some([time, name, about, fact]) => {
            let about = if about == "-" { String::new() } else { format!(" · {}", html(about)) };
            format!("{}<br><span>{} · {}{about}</span>", html(fact), html(time), html(name))
        }
        // Changed by hand: shown as it is.
        None => html(line.strip_prefix("- ").unwrap_or(line)),
    }
}

/// What left the journal lately, from the history: newest first.
fn sorted(app: &App) -> Result<String, String> {
    let mut rows = Vec::new();
    for (time, author, message) in app.vault.sorts_since(now().saturating_sub(u64::from(SORTED_DAYS) * 86_400))? {
        for entry in message.lines().skip(1) {
            let mut parts = entry.splitn(4, " | ");
            let (Some(what), Some(detail), Some(day), Some(line)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
            let what = match what {
                "kept" => format!("kept in {}", link(detail)),
                "dropped" => format!("dropped: {}", html(detail)),
                // A doubt is shown with its line, which is still there.
                _ => continue,
            };
            rows.push(format!("<li>{}<br><span>Recorded {} · {what} · {}, {}</span></li>", fact(line), html(day), date(time), html(&author)));
        }
    }
    if rows.is_empty() {
        return Ok(String::new());
    }
    let more = if rows.len() > MAX_SORTED_SHOWN { "<p>… and more, in the Git history.</p>" } else { "" };
    rows.truncate(MAX_SORTED_SHOWN);
    Ok(format!("<h2>Sorted in the last {SORTED_DAYS} days</h2><ul class=\"notes\">{}</ul>{more}", rows.concat()))
}

/// Lines in doubt, then what agents recorded, newest first, then what was sorted.
/// A day's title opens its file, to fix or remove a line.
pub async fn journal(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    owner_only(app, headers, move |app| {
        let mut body = "<p>Facts recorded by agents, not yet sorted into the notes. Times are UTC.</p>".to_string();
        let days = app.vault.journal_days();
        if days.is_empty() {
            body += "<p>Nothing recorded yet.</p>";
        }
        let token = csrf(app);
        let mut shown = 0;
        let (mut doubts, mut recorded, mut older) = (String::new(), String::new(), String::new());
        for path in days {
            let anchor = format!("<a href=\"/note/{}\">{}</a>", encode(&path), html(notes::day_of(&path)));
            let text = app.vault.read(&path)?.unwrap_or_default();
            let mut rows = Vec::new();
            for w in notes::journal_waiting(&path, &text).into_iter().rev() {
                let Some(question) = w.question else {
                    rows.push(format!("<li>{}</li>", fact(w.line)));
                    continue;
                };
                doubts += &format!(
                    "<li>{}<br><span>Recorded {anchor}</span><br><strong>{}</strong>\
                     <form method=\"post\" action=\"/journal\"><input type=\"hidden\" name=\"csrf\" value=\"{token}\">\
                     <input type=\"hidden\" name=\"id\" value=\"{}\"><p class=\"actions\">\
                     <button name=\"action\" value=\"clear\" class=\"secondary\">Clear the doubt</button>\
                     <button name=\"action\" value=\"drop\" class=\"danger\">Drop the line</button></p></form></li>",
                    fact(w.line),
                    html(question),
                    html(&w.id),
                );
            }
            if rows.is_empty() {
                continue;
            }
            if shown >= MAX_JOURNAL_SHOWN {
                older += &format!("<li>{anchor}</li>");
                continue;
            }
            shown += rows.len();
            recorded += &format!("<h2>{anchor}</h2><ul class=\"notes\">{}</ul>", rows.concat());
        }
        if !doubts.is_empty() {
            body += &format!("<h2>In doubt</h2><ul class=\"notes\">{doubts}</ul>");
        }
        body += &recorded;
        if !older.is_empty() {
            body += &format!("<h2>Older days</h2><ul>{older}</ul>");
        }
        body += &sorted(app)?;
        Ok(page(StatusCode::OK, "Journal", &body))
    })
    .await
}

/// The owner drops a line in doubt, or lifts the doubt.
pub async fn sort_line(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<Params>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    owner_only(app, headers, move |app| {
        let outcome = match get(&form, "action") {
            "drop" => Outcome::Dropped("by the owner".into()),
            "clear" => Outcome::Clear,
            _ => return Err("Unknown action.".into()),
        };
        let done = tools::sort(app, &format!("{} (web)", app.owner), &[(get(&form, "id").into(), Ok(outcome))])?;
        if done.iter().any(Result::is_err) {
            return Err("This line is no longer in the journal: reload the page.".into());
        }
        Ok((StatusCode::SEE_OTHER, [(header::LOCATION, "/journal")]).into_response())
    })
    .await
}

/// The most opened notes, and those nobody has opened for a long time.
pub async fn usage(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    owner_only(app, headers, move |app| {
        let notes = app.vault.lock().list(&Filter::default())?;
        let Some(seen) = app.stats.all() else {
            return Ok(message(StatusCode::OK, "Statistics are unavailable: see the server logs."));
        };
        let figures: Vec<(&str, Figures)> = notes.iter().map(|i| (i.path.as_str(), seen.get(&i.path).copied().unwrap_or_default())).collect();
        let rows = |list: &[(&str, Figures)], detail: &dyn Fn(Figures) -> String| {
            let rows: String = list.iter().map(|(path, f)| format!("<li>{}<br><span>{}</span></li>", link(path), detail(*f))).collect();
            format!("<ul class=\"notes\">{rows}</ul>")
        };
        let last = |f: Figures| f.last.map_or("never recorded".to_string(), |d| format!("last on {}", day(d)));

        let mut most: Vec<_> = figures.iter().copied().filter(|(_, f)| f.recent > 0).collect();
        most.sort_by(|a, b| b.1.recent.cmp(&a.1.recent).then(a.0.cmp(b.0)));
        most.truncate(MAX_MOST_OPENED);
        let since = stats::today() - UNOPENED_DAYS;
        let mut unopened: Vec<_> = figures.iter().copied().filter(|(_, f)| f.last.is_none_or(|d| d <= since)).collect();
        unopened.sort_by(|a, b| a.1.last.cmp(&b.1.last).then(a.0.cmp(b.0)));

        let mut body = format!("<p>What agents read and what you open here. Searches and lists do not count.</p><h2>Most opened in the last {RECENT_DAYS} days</h2>");
        body += &if most.is_empty() {
            "<p>No note opened.</p>".to_string()
        } else {
            rows(&most, &|f| format!("{}, {}", times(f.recent), last(f)))
        };
        body += &format!("<h2>Not opened in the last {UNOPENED_DAYS} days ({})</h2>", unopened.len());
        body += &rows(&unopened[..unopened.len().min(MAX_UNOPENED)], &last);
        if unopened.len() > MAX_UNOPENED {
            body += &format!("<p>… and {} more.</p>", unopened.len() - MAX_UNOPENED);
        }
        Ok(page(StatusCode::OK, "Usage", &body))
    })
    .await
}

/// Markdown to HTML. Notes are written by agents: raw HTML is shown as text, links are filtered.
fn render(index: &Index, markdown: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_WIKILINKS;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
            let dest_url = if matches!(link_type, LinkType::WikiLink { .. }) { wiki_url(index, &dest_url) } else { safe_url(dest_url) };
            Event::Start(Tag::Link { link_type: LinkType::Inline, dest_url, title, id })
        }
        Event::Start(Tag::Image { dest_url, title, id, .. }) => {
            Event::Start(Tag::Image { link_type: LinkType::Inline, dest_url: safe_url(dest_url), title, id })
        }
        other => other,
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

/// A link to a missing note searches for its name.
fn wiki_url(index: &Index, target: &str) -> CowStr<'static> {
    let name = target.split('#').next().unwrap_or(target);
    match index.resolve(name).ok().and_then(|found| found.into_iter().next()) {
        Some(path) => format!("/note/{}", encode(&path)).into(),
        None => format!("/?q={}", encode(name)).into(),
    }
}

fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    let low = url.to_lowercase();
    if ["https://", "http://", "mailto:", "#"].iter().any(|p| low.starts_with(p)) { url } else { "#".into() }
}

fn editor(app: &App, path: &str, version: &str, content: &str, error: &str) -> Response {
    let notice = if error.is_empty() { String::new() } else { format!("<p class=\"box\" role=\"alert\">{}</p>", html(error)) };
    // Browsers drop the first newline of a <textarea>, hence the one added here.
    let body = format!(
        "{notice}<form method=\"post\" action=\"/edit\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input type=\"hidden\" name=\"version\" value=\"{}\">\
         <label>Path<input type=\"text\" name=\"path\" value=\"{}\" placeholder=\"projects/my-project.md\" required{}></label>\
         <label>Content<textarea name=\"content\" spellcheck=\"false\">\n{}</textarea></label><button>Save</button></form>",
        csrf(app),
        html(version),
        html(path),
        if version.is_empty() { "" } else { " readonly" },
        html(content),
    );
    let status = if error.is_empty() { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    page(status, if version.is_empty() { "New note" } else { "Edit" }, &body)
}

pub async fn edit_form(State(app): State<Arc<App>>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    owner_only(app, headers, move |app| {
        let (path, template) = (get(&params, "path"), get(&params, "template"));
        if path.is_empty() {
            let text = if template.is_empty() { None } else { app.vault.read(&notes::check_path(&format!("templates/{template}.md"))?)? };
            return Ok(editor(app, "", "", &text.unwrap_or_default(), ""));
        }
        let path = notes::check_path(path)?;
        let text = app.vault.read(&path)?;
        let version = text.as_deref().map(content_version).unwrap_or_default();
        Ok(editor(app, &path, &version, &text.unwrap_or_default(), ""))
    })
    .await
}

pub async fn save(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<Params>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    owner_only(app, headers, move |app| {
        let (path, version) = (get(&form, "path").trim(), get(&form, "version"));
        let content = get(&form, "content").replace("\r\n", "\n");
        let saved = notes::check_path(path).and_then(|path| {
            if path == notes::INDEX {
                return Err("index.md is generated: pick another name.".into());
            }
            tools::replace(app, &path, &format!("{} (web)", app.owner), &format!("{path}: manual edit"), &content, version)
        });
        Ok(match saved {
            Ok(_) => (StatusCode::SEE_OTHER, [(header::LOCATION, format!("/note/{}", encode(path)))]).into_response(),
            // The submitted text comes back with the error, so nothing is lost.
            Err(e) => editor(app, path, version, &content, &e),
        })
    })
    .await
}

/// Asks for confirmation, naming the notes that point to this one.
pub async fn delete_form(State(app): State<Arc<App>>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    owner_only(app, headers, move |app| {
        let path = notes::check_path(get(&params, "path"))?;
        if !notes::is_content(&path) {
            return Err(format!("{path} is a rules file, a template, part of the journal or the index: it cannot be deleted."));
        }
        let Some(text) = app.vault.read(&path)? else {
            return Ok(message(StatusCode::NOT_FOUND, "This note does not exist."));
        };
        let (edges, truncated) = app.vault.lock().related(&path, 1, Direction::Incoming)?;
        let mut sources: Vec<String> = edges.into_iter().map(|e| e.from).collect();
        sources.sort();
        sources.dedup();
        let backlinks = if sources.is_empty() {
            "<p>No note points to it.</p>".to_string()
        } else {
            let rows: String = sources.iter().map(|p| format!("<li>{}</li>", link(p))).collect();
            let more = if truncated { "<p>This list is incomplete: there are more.</p>" } else { "" };
            format!("<p>These notes point to it, and their links will lead nowhere:</p><ul>{rows}</ul>{more}")
        };
        let body = format!(
            "<p>Delete {}? Its content stays in the Git history.</p>{backlinks}\
             <form method=\"post\" action=\"/delete\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
             <input type=\"hidden\" name=\"version\" value=\"{}\"><input type=\"hidden\" name=\"path\" value=\"{}\">\
             <p class=\"actions\"><button class=\"danger\">Delete</button>\
             <a href=\"/note/{}\" class=\"button secondary\">Cancel</a></p></form>",
            link(&path),
            csrf(app),
            content_version(&text),
            html(&path),
            encode(&path),
        );
        Ok(page(StatusCode::OK, "Delete a note", &body))
    })
    .await
}

pub async fn delete(State(app): State<Arc<App>>, headers: HeaderMap, Form(form): Form<Params>) -> Response {
    if let Err(r) = check_form(&app, &headers, &form) {
        return r;
    }
    owner_only(app, headers, move |app| {
        let path = notes::check_path(get(&form, "path"))?;
        app.vault.delete(&path, &format!("{} (web)", app.owner), &format!("{path}: deleted"), get(&form, "version"))?;
        app.stats.forget(&path);
        Ok((StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response())
    })
    .await
}
