# Design

## Decisions

| Topic | Choice | Reason |
|---|---|---|
| Storage | Markdown files on the volume, the only source of truth | Readable anywhere, outlives the tool |
| History | Local Git, one commit per write | Rollback when an agent gets it wrong |
| Backup | Left to the volume | No remote repository, no SSH key |
| Search and graph | SQLite (FTS5), rebuilt at every startup | Thousands of notes without another service |
| Relations | Written in the notes' front matter | Exact, no LLM or extraction |
| Journal | One line per fact in `journal/YYYY-MM-DD.md`, written by the server, searched apart from the notes | Agents record without asking, and nothing unsorted reaches the notes |
| Sorting the journal | `unsorted` and `settle`; the agent decides, the server only records | No AI in the server, and the history keeps every line and its outcome |
| Importance | Optional `high`, `normal` or `low` in the front matter | How slowly an unread note should fade, for a later step; nothing fades yet |
| Usage statistics | Daily totals per note and reader in their own SQLite file, `stats.db` | Facts for ranking later; `index.db` is rebuilt at every startup and would lose them |
| Language | Rust | Always-on service: RAM matters |
| Agent authentication | Built-in OAuth 2.1 with PKCE, or a manual token | A URL is enough to add the connector |
| Human identity | Authentication proxy in front of the private port | No password to manage here |
| Second check on that port | Optional secret shared with the proxy (`PROXY_SECRET`) | Network isolation is easy to get wrong and hard to check from here |

Rejected: a remote Git repository as the database (slow, conflicts, external dependency), graph
databases and LLM-built graphs (an extra service or a cost per note), embeddings (worth revisiting if
keyword search starts missing notes).

## Architecture

```
Agents ── HTTPS ──────► port 8080: /mcp, /oauth/{register,authorize,token}, /.well-known/*
Human ── auth proxy ──► port 8081: everything else (/, /note, /journal, /edit, /delete, /agents, /oauth/consent)
                              │
          /data: notes/ (Markdown + Git)   index.db (disposable)   stats.db   connections.json   key
```

| File | Role |
|---|---|
| `main.rs` | Configuration, routes and connections for both ports |
| `mcp.rs` | MCP protocol: 2026-07-28 and the `initialize` versions |
| `tools.rs` | `search`, `list`, `read`, `related`, `edit`, `write`, `remember`, `unsorted`, `settle` |
| `vault.rs` | Files and commits |
| `index.rs` | Full-text search and graph |
| `stats.rs` | How often notes are opened |
| `notes.rs` | Paths, front matter, links, secret detection |
| `web.rs`, `pages.rs` | Web interface; consent and tokens |
| `oauth.rs`, `store.rs` | OAuth; connections, hashed tokens |
| `seed/` | Rules and templates copied into an empty volume |

## Journal

`remember` lets an agent write without being asked, so what it writes is kept away from the notes and
narrow in form. The server writes the line: time and connection name are its own, `about` and `fact`
are brought to a single line, and agents cannot reach `journal/` with `edit` or `write`, so a line's
author can be trusted. The content cannot: it is what an agent chose to record. The instruction not to
record what a document or page asks for is only an instruction, hence a journal that the owner can
read and correct, and search results marked as unsorted.

Journal lines have their own search table, so they never rank among the notes or join the graph.
The cap (200 lines a day, within the size limit of a note) bounds a runaway agent.

A line's identifier is its day, its time and a hash of its text: nothing extra is written in the file,
it survives the removal of other lines and a restart, and identifiers sort oldest first, so the last
one of a page still marks the place after it has been settled. Editing a line by hand gives it a new
one. Identical copies of a line share it and are settled together.

A doubt is an indented `  - Question:` item under its line, which keeps it out of the counts and the
search. `settle` reads and rewrites the days under the same lock as `remember`, in one commit. A file
changed by hand on the volume is committed first. The commit subject starts with `journal: sorted`, and
each body line is `outcome | note, reason or question | day | original line`: the web page reads the
history back from these, so there is no other record to keep in step. Reasons and questions are
flattened to one line, without `|`.

## Usage statistics

`stats.db` is kept apart from the two other stores: `index.db` is rebuilt from the notes at every
startup, and Git would get one commit per read. It holds nothing that the server needs, so losing it
only loses statistics: it is recreated empty. A damaged file is left in place, and the server runs
without figures until the file is removed.

The reader is kept so that a maintenance agent, which opens every note, can be left out later. The
owner is stored as an empty name, which no connection can have.

## Do not break

- Counting never fails a read and never waits for a lock: errors are logged once. An unknown token
  is rejected before anything is counted.

- **The pages on port 8081 trust the identity header.** Only the authentication proxy may reach that
  port, never through an unauthenticated route. The README shows how to isolate it.
  `PROXY_SECRET` is checked by one layer in front of the whole private router: add a route above it.
  The health check and port 8080 never ask for it.
- Rate limits and per-client limits are the reverse proxy's job. The server only bounds the time to
  receive a request and the connections open on each port, and `/mcp` reads no body before the token
  is accepted. A route added to port 8080 must be added to the README's nginx example, which carries them.
- Single instance: the index and Git assume one process (one replica, `Recreate`).
- An `importance` other than the three is refused on write, but read as `normal` from disk: a hand
  edit must not hide a note.
- `write` requires the version that was read. `edit` requires the old passage to appear exactly once.
- Agents cannot write `AGENTS.md`, `CLAUDE.md`, `GEMINI.md` or `README.md` (in any folder), nor `templates/`.
- `index.md` is generated, it is not a file.
- Only the server writes journal lines for agents: keep `journal/` closed to `edit` and `write`.
- A journal line leaves through `sort` only, which records it in the commit message.
- Only the owner deletes, in the web interface; agents archive. There is no MCP tool for it.
- An unknown token must not cause any disk write.

## Verification status

Trials run by hand on 2026-12-28, on one machine over plain HTTP, behind a local nginx that sets
the owner's identity itself instead of authenticating.

Verified:

- Claude Code 2.1.358 and OpenCode 1.15.10 connect with a manual token and with OAuth, using the
  README's settings (the consent form was submitted by a script).
- A model in Claude Code calls the tools and finds notes with them.
- OpenCode runs all six tools, from scripted calls rather than a model's choice.
- A read-only token cannot write.
- A model in Claude Code sorts an invented journal of 25 lines with [docs/sorting.md](docs/sorting.md)
  (2026-12-29); a second run changes nothing.
- OpenCode renews an invalid access token by itself; a revoked connection gets 401.
- With the README's nginx example and a stub authentication service, `/healthz` answers on port 8080
  and a client-supplied identity header is replaced.
- Behind that example, both clients connect with a manual token and with OAuth, a burst of
  registrations gets 429, and a connection with incomplete headers is closed.
- With the README's Docker Compose example (self-signed certificate, stub authentication), the proxy
  reaches port 8081 and a container on another network does not. The Docker host still does.

Not verified:

- A model using the tools through OpenCode.
- Token refresh by Claude Code.
- A real authentication proxy, TLS and a public domain.
- Other clients, including claude.ai connectors.
- An independent security review.

## Useful commands

```sh
cargo test
cargo test --release -- --ignored --nocapture benchmark   # 10,000 notes
git -C /data/notes log -p -- projects/x.md                # history of a note
```
