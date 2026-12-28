# proust-brain

A personal technical memory for your AI agents: projects, homelab, machines. Notes are plain Markdown
files that any agent can read and update through a remote MCP server. A small web interface lets you
read, fix and delete them yourself.

One container, one volume, a few MB of RAM. No LLM and no database to install.

> **Prototype.** Not yet deployed in real conditions, and not independently security-reviewed.
> Read the Security section before exposing it to the Internet.

## What it does

- **MCP tools**: `search`, `list`, `read`, `related`, `edit`, `write`.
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

## Running it

```sh
docker build -t proust-brain .
docker run -v brain:/data \
  -e PUBLIC_URL=https://brain.example.org \
  -e OWNER=my-username \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:8081:8081 proust-brain
```

| Port | For | Protection |
|---|---|---|
| 8080 | Agents: `/mcp`, `/oauth/register`, `/oauth/authorize`, `/oauth/token`, `/.well-known/*` | Token |
| 8081 | You: everything else, including `/oauth/consent` | An authentication proxy |

Both ports share one domain: your [reverse proxy](#reverse-proxy) routes the paths. Then
[connect an agent](#connecting-an-agent).

`GET /healthz` on port 8080 answers `ok` without a token, for your health checks. It only tells that
the process is serving requests.

| Variable | Purpose | Default |
|---|---|---|
| `PUBLIC_URL` | Public address, without a path | required |
| `OWNER` | Your username, as sent by the proxy | required |
| `USER_HEADER` | Header in which the proxy puts that username | `x-authentik-username` |
| `ALLOWED_ORIGINS` | Extra web origins, comma-separated | empty |
| `DATA_DIR` | Data folder | `/data` |
| `PUBLIC_ADDR`, `PRIVATE_ADDR` | Listening addresses | `0.0.0.0:8080`, `0.0.0.0:8081` |

## Reverse proxy

An nginx example. `127.0.0.1:9000/verify` stands for your authentication service, which here answers
2xx with the username in `X-Auth-User`, or 401. Adapt both to yours, including how it sends you to
its login page. TLS settings are left out.

```nginx
server {
    listen 443 ssl;
    server_name brain.example.org;

    # Agents: no proxy authentication, the server checks their tokens.
    location = /mcp              { proxy_pass http://127.0.0.1:8080; }
    location = /oauth/register   { proxy_pass http://127.0.0.1:8080; }
    location = /oauth/authorize  { proxy_pass http://127.0.0.1:8080; }
    location = /oauth/token      { proxy_pass http://127.0.0.1:8080; }
    location /.well-known/oauth- { proxy_pass http://127.0.0.1:8080; }

    # You: everything else.
    location / {
        auth_request /auth;
        auth_request_set $auth_user $upstream_http_x_auth_user;
        # Replaces whatever the client sent. The name is USER_HEADER.
        proxy_set_header X-Authentik-Username $auth_user;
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

## Connecting an agent

The address is `https://brain.example.org/mcp`. An agent signs in with OAuth, where you choose read
only or read and write, or uses a token created on `https://brain.example.org/agents` (valid one
year). Another agent that supports remote MCP servers only needs the address.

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

## Security

- **Port 8081 trusts the identity header it receives.** It must only be reachable through an
  authentication proxy (such as Authentik) that sets this header itself and overwrites the client's
  (see the [example](#reverse-proxy)).
- The server has no rate limiting: add it in the proxy.
- Secret detection is a safety net, not a guarantee. Do not store passwords here.
- Run a single instance, and back up the volume.

## Development

Use `nix develop`, or install Rust and Git, then run `cargo test`. The architecture and the reasons
behind it are in [DESIGN.md](DESIGN.md).

## License

[MIT](LICENSE)
