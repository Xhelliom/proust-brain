# proust-brain

A personal technical memory for your AI agents: projects, homelab, machines. Notes are plain Markdown
files that any agent can read and update through a remote MCP server. A small web interface lets you
read, fix and delete them yourself.

One container, one volume, a few MB of RAM. No LLM and no database to install.

> **Prototype.** Its security was reviewed by an AI agent, not by an independent person, and it has not
> been proven in real use. Read the [Security](#security) section before exposing it to the Internet.

## What it does

- **MCP tools**: `search`, `list`, `read`, `related`, `edit`, `write`, `remember`, `unsorted`, `settle`.
- **Journal**: agents with write access record facts as they learn them, apart from your notes, and sort them
  into the notes when you ask, or on a [schedule](docs/sorting.md).
- **Graph**: relations are declared in the notes' front matter, and `related` follows them both ways.
  For example: "what depends on this machine?" Beyond the first level, it only chains `hosted_on` and
  `depends_on`.
- **History**: one local Git commit per write.
- **Access**: OAuth 2.1 with PKCE, or one token per agent, read-only or read-write.

```yaml
---
type: service
status: active
summary: Database for my projects
hosted_on: ["[[nas]]"]
depends_on: ["[[network]]"]
---
```

Notes can be written in any language; search ignores case and Latin accents.

### Importance

A note may carry `importance: high`, `normal` or `low` in its front matter; without the field it is
`normal`. It says how slowly the note should fade when nobody reads it, not how useful it is today.
Nothing fades yet. `list` and `search` can filter on it, and lists show it when it is not `normal`.
Any other value is refused on write; in a file already on disk, it counts as `normal`.

The rules and templates are copied into an empty volume only, so an upgrade leaves yours as they are.
To teach your agents the levels on an existing volume, open `AGENTS.md` in the web interface ("Rules
for agents"), press Edit, and paste in the "Importance" section of
[`seed/AGENTS.md`](seed/AGENTS.md). If you want the field in your templates too, edit
`/note/templates/project.md`, `service.md` and `machine.md` the same way, following
[`seed/templates`](seed/templates).

### Journal

An agent with write access records what it learns with `remember`, without asking you each time:
decisions, causes of failures and their fixes, changes to a project or machine, your preferences. It
takes a `fact` (500 characters at most) and optionally what it is `about`. A read-only agent has
neither the tool nor the instruction to use it.

Each fact is one line in the day's file, `journal/YYYY-MM-DD.md` (UTC), signed by the server with the
time and the connection's name, with one Git commit. Secret detection applies, the same fact about the
same thing is written once a day, and a day holds 200 lines.

The journal is not part of the notes. `search` shows its lines after the notes, marked as unsorted;
`read` opens a day; `list`, `index.md` and the reports of isolated notes and missing links leave it
out. The "Journal" page of the web interface shows it newest first; open a day there to correct or
remove lines.

#### Sorting it into the notes

Ask an agent with write access to "sort the journal". The server sorts nothing on its own: the server holds no
AI, and the agent decides what becomes of each line.
To have it done every night, use these [scheduled sorting instructions](docs/sorting.md).

- `unsorted` lists the waiting lines of all days, oldest first, each with an identifier, 50 at a time
  (100 at most). Read-only connections have it too.
- `settle` gives an outcome to up to 100 of them: `kept`, with the note that now holds the fact, which
  must exist; `dropped`, with a short reason; `doubt`, with a question for you.

Kept and dropped lines leave the journal, in one Git commit per call whose message holds each line and
its outcome, so nothing is lost. A line in doubt stays, with its question under it. An unknown or
already settled identifier is reported and the others go through. A past day with no line left is
removed from the disk, not from the history. Secret detection applies to reasons and questions.

The "Journal" page shows the lines in doubt first, each with its question and two buttons, to drop the
line or to clear the doubt. To answer a question, tell your agent. At the bottom, the page lists what
was sorted in the last 30 days. An agent reading notes in order to sort passes `sorting` to `read`, so
that these openings are not counted in the statistics.

Agents cannot write or edit files under `journal/` otherwise. If you already had notes in a folder of
that name, move them elsewhere: they are now treated as journal files.

An agent decides what to record, so read the journal now and then. To teach an existing volume's
`AGENTS.md` about it, paste in the "Journal" section of [`seed/AGENTS.md`](seed/AGENTS.md).

### What is recorded

To tell later which notes are really used, the server counts how often each one is opened: when an
agent reads it with `read`, unless it says it reads for sorting, and when you open it in the web interface. Search results, lists,
`related`, `index.md`, edit forms and refused or missing notes are not counted. Nothing is ranked yet.

It stores one total per note, day and reader (the connection's name, or you), with the note's path:
no query text and no content. The totals are in `stats.db` in the data folder, never in Git. Daily
totals are dropped after 400 days, and those of a note when you delete it in the web interface.

A note's page shows how often it was opened in the last 30 days and when it was last opened, and
"Usage" lists the most opened notes and those not opened in the last 90 days.

If `stats.db` cannot be used, notes are still served and the server logs the first error. Removing the
file only loses the statistics; if it is damaged, stop the server, remove `stats.db` and its
`stats.db-wal` and `stats.db-shm` files, and start it again.

## Running it

The image is published for amd64. `v0.1.2` is a pre-release and there is no `latest` tag, so give the
version number:

```sh
docker run -v brain:/data \
  -e PUBLIC_URL=https://brain.example.org \
  -e OWNER=my-username \
  -e PROXY_SECRET \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:8081:8081 ghcr.io/xhelliom/proust-brain:v0.1.2
```

On another architecture, build the image from a clone of this repository, then use `proust-brain` as
the image name, here and in the Compose example below:

```sh
docker build -t proust-brain .
```

| Port | For | Protection |
|---|---|---|
| 8080 | Agents: `/mcp`, `/oauth/register`, `/oauth/authorize`, `/oauth/token`, `/.well-known/*` | Token |
| 8081 | You: everything else, including `/oauth/consent` | An authentication proxy, and `PROXY_SECRET` |

Both ports share one domain: your [reverse proxy](#reverse-proxy) routes the paths. Then
[connect an agent](#connecting-an-agent).

`GET /healthz` on port 8080 answers `ok` without a token, for your health checks. It only tells that
the process is serving requests.

| Variable | Purpose | Default |
|---|---|---|
| `PUBLIC_URL` | Public address, without a path | required |
| `OWNER` | Your username, as sent by the proxy | required |
| `USER_HEADER` | Header in which the proxy puts that username | `x-authentik-username` |
| `PROXY_SECRET` | Shared with the proxy, which sends it in `X-Proxy-Secret`: at least 32 characters. See below | not set |
| `ALLOWED_ORIGINS` | Extra web origins, comma-separated | empty |
| `DATA_DIR` | Data folder | `/data` |
| `PUBLIC_ADDR`, `PRIVATE_ADDR` | Listening addresses | `0.0.0.0:8080`, `0.0.0.0:8081` |

**Set `PROXY_SECRET` everywhere**, even where port 8081 is isolated. With it, every request on that
port must carry the same value in the `X-Proxy-Secret` header as well as the username, or gets 403.
Generate one with `openssl rand -hex 32` and export it as `PROXY_SECRET` before `docker run` (with
Compose, a `.env` file also works): the examples pass it on. Give the same value to the proxy, as in
its [example](#reverse-proxy), and keep both copies private. The server does not start if it is set
but empty or too short. Without it, a warning is printed at startup.

## Reverse proxy

An nginx example. `127.0.0.1:9000/verify` stands for your authentication service, which here answers
2xx with the username in `X-Auth-User`, or 401. Adapt both to yours, including how it sends you to
its login page. TLS settings are left out.

```nginx
# Per client address. Registration needs no token, so it gets a much lower rate.
limit_req_zone  $binary_remote_addr zone=brain_requests:1m rate=10r/s;
limit_req_zone  $binary_remote_addr zone=brain_register:1m rate=5r/m;
limit_conn_zone $binary_remote_addr zone=brain_connections:1m;

server {
    listen 443 ssl;
    server_name brain.example.org;

    limit_req  zone=brain_requests burst=20 nodelay;
    limit_conn brain_connections 20;
    limit_req_status  429;
    limit_conn_status 429;

    client_header_timeout 10s;
    client_body_timeout   10s;
    send_timeout          30s;
    keepalive_timeout     30s;
    proxy_connect_timeout 5s;
    proxy_read_timeout    30s;

    # Agents: no proxy authentication, the server checks their tokens.
    location = /mcp              { proxy_pass http://127.0.0.1:8080; }
    location = /oauth/register {
        limit_req zone=brain_register burst=5 nodelay;
        proxy_pass http://127.0.0.1:8080;
    }
    location = /oauth/authorize  { proxy_pass http://127.0.0.1:8080; }
    location = /oauth/token      { proxy_pass http://127.0.0.1:8080; }
    location /.well-known/oauth- { proxy_pass http://127.0.0.1:8080; }

    # You: everything else.
    location / {
        auth_request /auth;
        auth_request_set $auth_user $upstream_http_x_auth_user;
        # Replaces whatever the client sent. The name is USER_HEADER.
        proxy_set_header X-Authentik-Username $auth_user;
        # Also replaces it. Put the value of PROXY_SECRET here.
        proxy_set_header X-Proxy-Secret "<PROXY_SECRET>";
        proxy_pass http://127.0.0.1:8081;
    }

    location = /auth {
        internal;
        proxy_pass http://127.0.0.1:9000/verify;
        proxy_pass_request_body off;
        proxy_set_header Content-Length "";
    }
}
```

The limits count by client address: behind a CDN or another proxy, set up nginx's `real_ip` module,
or all clients share one quota.

### Isolating port 8081

**Only the proxy may reach port 8081.** Without `PROXY_SECRET`, whoever else reaches it can send the
identity header and act as you: read, edit and delete notes, and create tokens. Publishing it on
`127.0.0.1`, as `docker run` does above, still lets every process of that machine in. The secret is a
second check, not a reason to open the port.

To shut them out, run the proxy in a container too, publish no port of proust-brain, and give the two
a network of their own. With Docker Compose:

```yaml
services:
  proust-brain:
    image: ghcr.io/xhelliom/proust-brain:v0.1.2
    environment:
      PUBLIC_URL: "https://brain.example.org"
      OWNER: my-username
      PROXY_SECRET: "${PROXY_SECRET:?}"   # from your shell or a .env file
    volumes: ["brain:/data"]
    networks: [brain]            # no "ports"
  proxy:
    image: nginx:alpine
    volumes:
      - ./brain.conf:/etc/nginx/conf.d/default.conf:ro
      - ./certs:/etc/nginx/certs:ro
    ports: ["443:443"]
    networks: [brain, default]   # "default" leads to the outside and your authentication service
volumes:
  brain:
networks:
  brain:
    internal: true
```

`brain.conf` is the example above with its TLS settings, `proust-brain` instead of `127.0.0.1` for
ports 8080 and 8081, and the address of your authentication service. Attach no other container to
`brain`. The machine's administrator, and anyone who controls Docker, can still reach the port. On
Kubernetes, use a NetworkPolicy that lets only the proxy's pods reach it. It may not filter traffic
from the node that runs the pod, so it does not replace `PROXY_SECRET`.

## Connecting an agent

The address is `https://brain.example.org/mcp`. An agent signs in with OAuth, where you choose read
only or read and write, or uses a token created on `https://brain.example.org/agents` (valid one
year). Another agent that supports remote MCP servers only needs the address.

To let your agent do the setup, replace the address and paste this to it:

```text
Add the remote MCP server https://brain.example.org/mcp under the name proust-brain, for my whole user
account, not only this project. Sign in with OAuth, with read only access. Never ask me for a token
and never print one in this chat. Do not fill in or approve the sign-in page yourself: tell me to
choose "Read only" there, and wait for me. If you must be restarted to load the server, say so. Then
check that it works by listing the notes.
```

### Claude

A custom connector added on claude.ai with this address
[also appears in Claude Code](https://code.claude.com/docs/en/mcp#use-mcp-servers-from-claude-ai)
signed in with the same account, so do not add it twice. This needs a claude.ai subscription login in
Claude Code, not an API key. claude.ai connects from Anthropic's servers: yours must be reachable
from the Internet, on port 443.

### Claude Code

With OAuth:

```sh
claude mcp add --transport http --scope user proust-brain https://brain.example.org/mcp
claude mcp login proust-brain    # add --no-browser over SSH
```

With a token, which Claude Code stores in its configuration file:

```sh
claude mcp add --transport http --scope user proust-brain https://brain.example.org/mcp \
  --header "Authorization: Bearer $PROUST_BRAIN_TOKEN"
```

`claude mcp list` shows whether it is connected.

### OpenCode

In `~/.config/opencode/opencode.json` (format of OpenCode 1.x), with OAuth:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "proust-brain": { "type": "remote", "url": "https://brain.example.org/mcp" }
  }
}
```

Then run `opencode mcp auth proust-brain`.

With a token, read from the `PROUST_BRAIN_TOKEN` environment variable:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "proust-brain": {
      "type": "remote",
      "url": "https://brain.example.org/mcp",
      "oauth": false,
      "headers": { "Authorization": "Bearer {env:PROUST_BRAIN_TOKEN}" }
    }
  }
}
```

`opencode mcp list` shows whether it is connected.

### Codex

With OAuth:

```sh
codex mcp add proust-brain --url https://brain.example.org/mcp    # starts the sign-in
codex mcp login proust-brain    # to sign in later
```

Over SSH, stop the first command once it shows the sign-in address (the server stays added), then run
the second with `--no-browser`.

With a token, read from the `PROUST_BRAIN_TOKEN` environment variable:

```sh
codex mcp add proust-brain --url https://brain.example.org/mcp \
  --bearer-token-env-var PROUST_BRAIN_TOKEN
```

Both commands write to `~/.codex/config.toml`, which you can also edit yourself. Leave out the last
line to use OAuth:

```toml
[mcp_servers.proust-brain]
url = "https://brain.example.org/mcp"
bearer_token_env_var = "PROUST_BRAIN_TOKEN"
```

`codex mcp list` shows how it signs in.

### Standing instructions

So that your agent thinks of using the memory, add this to its instruction file for all projects, such
as `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` or `~/.config/opencode/AGENTS.md`:

```markdown
## Memory (proust-brain)

- Before answering about my projects or machines, look in the memory.
- If you have write access, record lasting facts with `remember` as you learn them, without asking.
- Edit the notes themselves only when I ask.
```

## Security

- **Only the proxy may reach port 8081**, which trusts the identity header it receives. The proxy
  (such as Authentik) sets this header itself and overwrites the client's: see the
  [example](#reverse-proxy) and how to [isolate the port](#isolating-port-8081). Set `PROXY_SECRET`
  too, so that the port does not rely on network isolation alone.
- The server closes incomplete or idle connections within 30 seconds and caps how many are open on
  each port. It has no rate limiting and no per-client limit: the proxy provides them, as in the
  example. Do not expose port 8080 without it.
- Secret detection is a safety net, not a guarantee: it looks for known formats in the content, the
  file name, the change summary, and the reasons and questions given when sorting the journal. Do not store passwords here. If one got in, see
  [Purging a secret](#purging-a-secret).
- Notes, their history, the index and the statistics are readable by the user running the server only. Existing
  volumes are tightened at startup.
- Run a single instance, and back up the volume.

### Purging a secret

Editing or deleting a note does not remove a secret from the local Git history, which also holds file
names and change summaries.

1. **Change the secret first.** Agents may already have read it.
2. In the web interface, remove it from the note. If it is in the file name, delete the note and
   create it again under another name.
3. Stop the server, remove the whole history, and start it again. This works with `docker run` and
   with [Compose](#isolating-port-8081): `--volumes-from` picks the volume that the container really
   uses, whatever its name. `docker ps` gives the container's name; note it before stopping it, and do
   not remove the container.

   ```sh
   docker stop <container>
   docker run --rm --volumes-from <container> alpine:3 rm -r /data/notes/.git
   docker start <container>
   ```

   If `rm` reports that there is no such file, nothing was purged: check the container's name, and
   `DATA_DIR` if you changed it.

The server then starts a new history from the current notes. **All earlier versions are lost**,
including those of deleted notes. Copies made before, such as volume backups or snapshots, still
hold the secret: delete them too.

## Development

Use `nix develop`, or install Rust and Git, then run `cargo test`. The architecture and the reasons
behind it are in [DESIGN.md](DESIGN.md).

## License

[MIT](LICENSE)
