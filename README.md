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

Both ports share one domain: your reverse proxy routes the paths. Then add
`https://brain.example.org/mcp` as a connector in your agent, or create a token on `/agents`.

| Variable | Purpose | Default |
|---|---|---|
| `PUBLIC_URL` | Public address, without a path | required |
| `OWNER` | Your username, as sent by the proxy | required |
| `USER_HEADER` | Header in which the proxy puts that username | `x-authentik-username` |
| `ALLOWED_ORIGINS` | Extra web origins, comma-separated | empty |
| `DATA_DIR` | Data folder | `/data` |
| `PUBLIC_ADDR`, `PRIVATE_ADDR` | Listening addresses | `0.0.0.0:8080`, `0.0.0.0:8081` |

## Security

- **Port 8081 trusts the identity header it receives.** It must only be reachable through an
  authentication proxy (such as Authentik) that sets this header itself and overwrites the client's.
- The server has no rate limiting: add it in the proxy.
- Secret detection is a safety net, not a guarantee. Do not store passwords here.
- Run a single instance, and back up the volume.

## Development

Use `nix develop`, or install Rust and Git, then run `cargo test`. The architecture and the reasons
behind it are in [DESIGN.md](DESIGN.md).

## License

[MIT](LICENSE)
