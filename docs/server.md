# Membrick server

`server` exposes a JSON-over-HTTP memory API backed by `MemoryService`. The
storage engine is an implementation detail; clients should use the memory
endpoints rather than depend on `IndexStore`. It is a standalone HTTP interface
for applications and services. `POST /add/batch` accepts up to 128 add
requests and stages them as one durable transaction. Each request still
enforces the 1,024-message limit.

See the [Memory API reference](api/index.md) for endpoint schemas, examples,
and per-operation behavior.

Identity is an API concern: `MemoryService` translates `user_id` into a generic
document filter, while `IndexStore` and segmented indexing remain unaware of
users. `group_id`/`session_id` is the core segmentation key and must not be
treated as a user identifier.
In project mode, HTTP memory endpoints (`/add`, `/v1/memories`, and the
memory lifecycle routes) write to the captured-memory `MemoryService`, separate
from the refreshable workspace-file service. Workspace re-indexing therefore
cannot remove memories written through the API. Search uses the published
composed view and applies the API's user filter.
Persistent `MemoryService` instances append content-free mutation records to
`mutations.jsonl` beside `receipts.json`. Entries contain the timestamp,
operation, owner, request ID when available, and affected memory IDs; they do
not contain memory text. The journal covers API add, batch add, update, delete,
supersede, expiry, pack imports, `enrich_doc` changes, and provider-hook capture
publication.
Capture events use an action such as `capture:codex`; their request ID field
contains the session ID. An `enrich_doc` call is recorded as `supersede` when it
retires a document, with both document IDs, and as `enrich` otherwise.

Queued adds, pack imports and `enrich_doc` changes are recorded before they are accepted. If
the record cannot be written, the change is rejected and can be retried.
`receipts.jsonl` is only a cache of adjudication receipts: a failed append is
retried with the next receipt, and a missing receipt is rebuilt from the stored
documents, so it never fails a write.
it does not require Claude Code, Codex, Gemini CLI, or Antigravity.

## Run locally

Use an explicit index directory for a persistent evaluation instance:

```bash
cargo run --release --bin server -- --settings .membrick/server.toml
```

The server reads `.membrick/server.toml` under the current directory by
default. Set `project_root` to select a workspace root, or use `--settings PATH`
to select a settings file directly. Command-line flags override values from
the file. See [Server configuration](server-configuration.md) for all
recognized settings, defaults, and examples, including authentication,
resident listener, ignore paths, and freshness options.

Keep secrets in a user-private settings file and restrict its filesystem
permissions. The server does not read configuration from environment variables.

`--bind` defaults to `127.0.0.1:8080`. If `--index` is omitted, the server
discovers indexes under `<project-root>/.membrick` and uses the shared
`workspace-memory` store when present, falling back to a legacy Codex MCP index,
another legacy MCP index, or creates persistent `workspace-memory` when no
index exists. Use `--index` to select the workspace backing store explicitly.
Bekind linguistic enrichment is disabled by default. Pass `--bekind` to enable
its optional index-time tags and query-time analysis; when disabled, the server
does not call or prewarm the Bekind daemon.
Provider lifecycle telemetry is read from `<project-root>/.membrick/provider-telemetry`;
the project root defaults to the server's current directory and can be set with
`--project-root` or the `project_root` setting.
See [Telemetry](telemetry.md) for the telemetry streams, retention bounds,
provider coverage, privacy behavior, and dashboard endpoints.
With only `--project-root`, one server can inspect the shared workspace store
and the shared memory store in the dashboard. A project now uses this
layout:

```text
.membrick/
  workspace-memory/   # code and documentation, indexed once for the project
  memory/             # session memories, shared by all agents
```

The resident service composes `workspace-memory` with the shared `memory/`
store when publishing a generation; searches retain that published view. This
composition reuses published segments. It does not reopen either store or
rebuild indexes for each query. For attribution, the provider travels on each document (`integration`, `author_agent`,
`{provider}-session:{id}` group ids) instead of in the directory layout.
Legacy per-provider stores (`claude-memory/`, `codex-memory/`,
`gemini-cli-memory/`, `agy-memory/`, `muse-memory/`) are migrated into
`memory/` on first run and removed once their migration succeeds.
Legacy `*-mcp-index` directories are recognized for compatibility but are no
longer created.

The server publishes a segmented memory index grouped by `session_id`. By
default each search ranks every segment, so its time grows with the number of
segments. `--fuse-global` is still accepted and has no additional effect.

Pass `--no-fuse-global` to search only the five most locally distinctive
segments, picked by the coverage-local router. It is faster but cannot return
anything outside those segments. See `docs/benchmark-results.md` for the
measured trade-off. With `--no-fuse-global` you can also opt into adaptive
routing: pass `--adaptive-segment-max-n N` or set `adaptive_segment_max_n` in
the server settings file, where `N` is greater than 5. Adaptive routing starts
with the same five segments and may expand up to `N` when they do not cover
enough query evidence.

Use `--single-index` for the non-segmented layout or `--global-index` to route
to every segmented shard. These modes are intended primarily for controlled
comparisons.

The routing strategy is selectable with `--segment-routing <name>`; names match
the router comparison in `docs/benchmark-results.md`:

| `--segment-routing` value | Router |
|---|---|
| `sparse` | sparse overlap |
| `local-distinctiveness` | plain local distinctiveness |
| `coverage-local` | coverage-weighted local distinctiveness (**default**) |
| `coverage-team` | coverage team selection |
| `team-coverage-local` | team coverage local distinctiveness |
| `typed-evidence-additive` | typed evidence, additive |
| `gated-coverage-local` | gated coverage-local |
| `gated-coverage-team` | gated coverage-team |

The 500-question segmented benchmark found higher recall and MRR with
coverage-local than plain local distinctiveness, with a small latency increase
for fixed top-5 routing. On the separate 13,974-document project profile, plain
local distinctiveness had a 15 ms warm-search median; gated coverage-local
took about 700 ms. That gated strategy is distinct from the coverage-local
default. Other routing values remain selectable for controlled comparisons.

Before the single-writer consolidation, on 2026-10-11 a release server
opened the existing 13,974-document workspace
in 5.53 s and returned the first Codex MCP search in 177 ms (5 results); total
process start to first results was 5.71 s. This is a cold process with the
persistent index caches already populated. The provider MCP latency harness
then ran 20 requests per concurrency after three warm-ups. At concurrency 1,
median/p99 was 101.85/103.89 ms (9.84 requests/s); at concurrency 10,
median/p99 was 239.86/333.70 ms (37.16 requests/s). These measurements include
session handling and response serialization. The resident write-visibility
checks also passed: provider and hook writes were searchable through the
published view after their write routes completed. Raw route results are in
the [provider MCP latency report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/provider-mcp-latency-refactor-2026-10-11.json).

The release query harness seeded 13,974 synthetic workspace records in 14
session groups, then ran 100 requests after 10 warm-ups. `/search` measured
478.63 requests/s at concurrency 1 (p50 2.054 ms, p99 2.457 ms) and 1,134.28
requests/s at concurrency 10 (p50 8.554 ms, p99 18.182 ms). The separate
write harness used the same seed size and two 3-second repetitions. For
single-record `/add/batch`, median accepted/published throughput was
126.97/71.67 records/s with 3.474 ms p50 latency. For 128-record batches,
throughput was 10,899.67/3,351.03 records/s with 3.987 ms p50 latency. Each
cell's final written record was searchable after flush. These synthetic
harnesses test the workspace `/search` and `/add/batch` paths; the provider MCP
latency harness above measures its route separately. Reports:
[query](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-query-refactor-2026-10-11.json),
[writes](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-refactor-2026-10-11.json).

By default the server binds to loopback, such as `127.0.0.1:8080` or
`[::1]:8080`. To bind another network interface, set
`allow_non_loopback = true` in `.membrick/server.toml` or pass
`--allow-non-loopback`, and configure `server_token`, `server_token_file`, or
`jwt_secret` in the server settings file. This option cannot be combined with
`--allow-unauthenticated`.

A resident that an agent starts automatically gets no command-line flags, so
for `resident_http_bind` the settings file is the only way to opt in. Without
it, a non-loopback `resident_http_bind` such as `0.0.0.0:8599` makes the
resident exit at startup with `refusing non-localhost bind address` in
`.membrick/runtime/resident.log`. For example:

```toml
resident_http_bind = "0.0.0.0:8599"
allow_non_loopback = true
server_token_file = "/path/to/server-token"
```

Agents on the same machine keep using the local socket. Requests over the
network listener must send the token. The listener uses plain HTTP, so keep it on a
trusted network or place remote access behind an authenticated, encrypted
proxy. See
[Run Membrick with Docker](docker.md) for a localhost-only Compose setup.

For a single-tenant deployment, also set `--tenant-id TENANT` or the
`tenant_id` setting. Requests whose `user_id` does not match this configured
tenant are rejected; this prevents a bearer token from being used to select
another tenant by changing the request body.

For dashboard startup and use, see the [Observability guide](observability.md).
The listener uses plain HTTP. Do not expose it directly to the public internet;
use a TLS-terminating proxy or secure tunnel for remote access.

Primary adds are admitted to a bounded queue and processed by one writer.
Adds arriving during refresh wait; a full queue returns `429`. Synchronous
lifecycle mutations also serialize through the mutable owner. Searches retain
the published read view throughout a rebuild.

For per-user authentication, set `jwt_secret` in the server settings file. The server accepts HS256 JWTs
with a non-empty `sub` claim and a valid `exp` claim; that subject is treated
as the authenticated `user_id` and must match the request scope. The JWT secret
takes precedence over the shared `server_token` mode.

### Teams with signed identity passes

To serve several teams from one server, let your sign-in service issue a short
signed pass for each person. Membrick checks the pass on every request and
opens only that team's store. It holds public keys only, so it cannot issue
passes itself.

```toml
[identity]
issuer = "https://login.example.com"
audience = "membrick"
jwks_file = "/etc/membrick/identity-keys.json"
```

`jwks_file` is a JSON Web Key Set with RSA (RS256), EC P-256 (ES256) or Ed25519
(EdDSA) public keys. Give each key a `kid` when there is more than one. The
file is read again when it changes, so keys can be rotated without a restart.
If the new file is broken, the server logs an error and keeps the previous
keys.

Send the pass as `Authorization: Bearer <pass>`. It is a JWT with these claims:

| Claim | Meaning |
|---|---|
| `iss`, `aud` | Must equal the configured `issuer` and `audience`. |
| `sub` | The person. Used as `user_id`. `mcp` is reserved. |
| `team` | The team: 1 to 64 lowercase letters, digits or hyphens. |
| `role` | `member` or `admin`. `member` when left out. |
| `iat`, `exp` | Issue and expiry time, at most one hour apart. |

A pass cannot be cancelled before it expires, so keep passes short.

| Access | Member | Admin |
|---|---|---|
| Own memories: `/v1/memories*` and the older memory routes | Yes | Yes |
| Agent tools `search`, `get_memory`, `list_memories`, `add_memory` | Yes | Yes |
| Agent tool `delete_memory` | No | Yes |
| Review: `/api/memories`, `/api/memories/review` | No | Yes |
| Everything else, including hooks, transcript capture, boards and telemetry | No | No |

- Memories saved with `add_memory` are shared by the team, and record who saved
  them as `recorded_by`. Pass a `session_id` with `add_memory`.
- Memories saved through `/v1/memories` belong to one person. Agent tools do
  not return them to anyone. A team admin can see them on the review routes.
- Any `workspace` in the request is ignored. The pass decides the store.
- Each team is stored in `.membrick/teams/<team>`, created on first use. Open
  teams count toward `--max-active-workspaces`, 8 by default, and stay open
  until the server stops. Past the limit, a new team gets `429`.
- A configured `server_token` is the operator's key. It reaches the server's
  own project, not the teams.
- Programs on the same machine that use the project's local socket reach the
  server's own project without a pass, as before.

`[identity]` cannot be combined with `jwt_secret`, `tenant_id` or
`--allow-unauthenticated`. Membrick does not sign people in. The installed agent
integrations and hooks do not send passes yet, so for now a client has to call
the HTTP routes itself.

The server exposes memory, provider, operations, and telemetry routes. See the
[HTTP API overview](api/http-overview.md) for the current route inventory,
authentication requirements, shared limits, and status codes. Endpoint schemas
and behavior are documented in the linked route references. The server may
also expose board and flow endpoints when those extensions are enabled.

Provider-memory routes use a resident `MemoryService` owner for each canonical
project root. Providers do not open writable indexes themselves. The legacy
`/provider-memory/add/batch` route has no workspace field and targets the
primary workspace; use workspace-aware MCP or hook routes for additional
project roots.

### Resident `MemoryService` ownership

For each active workspace, the server has one mutable `MemoryService` owner,
one bounded `StagedWriter` queue, and one published immutable search view. The
service owns the captured-memory store and a boxed workspace service. Server
state contains no separately writable workspace or provider owner. A registry
maps canonical project roots to these resident runtimes.

```mermaid
flowchart LR
    Clients[MCP tools, hooks, HTTP mutations] --> Queue[Per-workspace bounded write queue]
    Watcher[Workspace watcher] --> Queue
    Queue --> Writer[Per-workspace writer]
    Writer --> Owner[Resident MemoryService for that workspace]
    Owner --> Workspace[Private workspace store]
    Owner --> Captured[Private shared captured-memory store]
    Owner --> Builder[One frozen generation builder]
    Builder -->|return completed generation| Owner
    Owner -->|publish combined snapshot| Published[Published immutable search view]
    Search[Search requests] --> Published
```

Workspace and captured-memory operations use target facades over the same
queue. A facade does not create another writer, owner, or publication gate.
`MemoryService` selects the backing store internally. MCP adds, hook upserts,
board creation and posting, update/delete/supersede/expire operations,
key-phrase backfill, and watcher reconciliation all use this queue.

The writer tracks accepted, published, checkpointed, and visible revisions
for each backing store. A workspace-wide flush captures both stores' target
revisions and waits until both are published and checkpointed. At most one
background generation builds at a time across the stores; the writer can
continue admitting staged adds while that frozen generation builds. Existing
journal recovery, receipt idempotency, and staged acknowledgement behavior
are preserved. Synchronous lifecycle and board commands drain prior staged
writes through the owner and publish the combined view before replying.
Clean stores do not require another checkpoint for every board write.

### Multiple project workspaces

One server process can serve multiple project roots. The startup
`--project-root` is opened immediately as the primary workspace. MCP tool
calls, provider hook upserts, and provider-memory searches include their
workspace root; the server canonicalizes that path and lazily opens one
resident runtime for it. The primary root is allowed by default. Additional
roots must be listed with repeatable `--workspace-root` options. Matching is
exact after canonicalization, so a request for a parent directory or an
unlisted sibling is rejected before the server opens or indexes it. For
example:

```bash
cargo run --release --bin server -- \\
  --project-root /Users/louis/sources/Membrick \\
  --workspace-root /Users/louis/sources/roo-agent-builder \\
  --max-active-workspaces 8
```

The active-workspace limit includes the primary root and defaults to 8. A
request for an allowed root beyond the resident limit returns `429`; restart
the server to release resident workspaces. Idle eviction is not implemented.
Concurrent first-open attempts reserve capacity, and only one initialization
is performed per canonical root. The runtime owns that project's workspace store,
shared provider-memory store, `MemoryService`, staged writer, published search
view, and workspace watcher. Later requests for the same canonical root reuse
that runtime. Different roots initialize independently, so opening one project
does not block searches against an already-open project.

For HTTP clients, this lets several project workspaces use the same server.
Keep it bound to loopback for a single-user setup. The primary workspace still
controls the dashboard and legacy requests that omit a workspace. HTTP MCP
clients send the workspace on each request, and writes and searches for that
root reach the same resident owner. Bundled Rust MCP adapters and hooks use the
per-workspace local IPC endpoint instead. Each active workspace remains
resident until the server exits. Do not run a second server process against the
same workspace stores; the on-disk writer is single-process. See
[Index concurrency](index-concurrency.md) for the registry, per-workspace
writer, and publication model, and [Local IPC server architecture](local-ipc-architecture.md)
for the local request path.

`POST /provider-memory/add/batch` is a compatibility exception: its request
does not contain a workspace and it writes to the primary workspace. Use the
workspace-aware MCP upsert and hook routes for additional project roots.

### Single-writer guarantee

One resident process owns and writes each workspace store. Route all writes
through that owner; do not run multiple server processes against the same
workspace. The resident serializes mutations and publishes immutable search
snapshots, allowing searches to continue on the last published generation
while updates are applied. See [Index concurrency](index-concurrency.md) for
the ownership and publication model, and [HTTP server benchmarks](http-server-benchmarks.md#single-writer-consolidation-verification-2026-10-11)
for the dated correctness checks and paired measurements.

Codex, Claude Code, Gemini, Agy, Muse, OpenClaw, and Hermes MCP memory tools
use `POST /provider-memory/mcp/tools/call`. Each request supplies the
workspace root, provider, session, and tool arguments. The server canonicalizes
the root and routes `add_memory` through that workspace's resident writer with
the captured-memory target, while searches read its published snapshot.

Provider hooks use the same workspace owner. `POST
/provider-memory/mcp/documents/upsert` accepts either one `document` or a
`documents` batch with workspace, provider, session, and user context. The
writer publishes the complete batch before acknowledging it. Roo tool-result
replay can include `replace_group` with a
filter key and value so removed chunks disappear in the same publication.
Codex, Claude, Gemini-compatible, Agy, OpenClaw, and Roo Runtime hooks use the
resident search route for retrieval. Workspace file-change captures are also
batched through the resident writer. The backend watches the configured
workspace, reconciles Markdown changes into its retained workspace store, and
publishes them through the same writer before recording the new filesystem
fingerprint.
Bundled Rust provider hooks and MCP adapters reach the resident owner through a
per-user local socket first (Unix domain socket on macOS/Linux, named pipe on
Windows), then the configured loopback HTTP listener, then a file queue in a
private meeting folder, and start the resident on the first request when none
is running. They do not read environment variables to select a transport or
server. This avoids local TCP firewall rules, works inside agent sandboxes
that block sockets, and keeps one `MemoryService` per workspace. See
[local IPC architecture](local-ipc-architecture.md) for the order and the
sandbox rules. The standalone HTTP API remains available
to external clients and is configured through its command-line options.
The local resident service writes startup and listener diagnostics to the
project's `.membrick/runtime/resident.log`; startup rotates it to one backup
when it exceeds 1 MiB.

Every Membrick process logs one line per event to stderr, with the UTC time,
level, process role and id, and the module that logged:

```text
2026-10-18T23:35:29.445Z  INFO resident[45368] membrick::executables::server: resident starting version="0.7.0" managed=true root=/path/to/project
```

The role is `resident`, `mcp`, `hook`, `server` or `cli`. Set the level in the
project's `.membrick/server.toml`:

```toml
[logging]
level = "debug"
```

Accepted levels are `off`, `error`, `warn`, `info`, `debug` and `trace`.
Background roles default to `info`. Interactive commands default to `warn`.

Hermes and OpenClaw plugins can share one HTTP server process. OpenClaw hook
payloads with a workspace directory are routed to that workspace's runtime.
Hermes currently uses the legacy `/provider-memory/add/batch` endpoint, which
writes to the primary workspace; its `/provider-memory/search` request can
include an optional `workspace` field. Configure their HTTP connection in each
provider's plugin configuration file. For remote agents, use a separately
secured tunnel or proxy.

## Secrets in memories

Membrick removes credentials from a memory before writing it to the journal,
the store or the index, whichever way it arrives: hooks, MCP tools, HTTP, the
SDKs or a memory pack. It recognizes:

- private key blocks, JWTs, and keys with a known prefix, such as `ghp_` or
  `AKIA`
- `Bearer` and `Basic` authorization values
- passwords in URLs
- values assigned to names such as `password`, `token`, `secret` or `api_key`,
  in text, metadata and filters

Only the value is replaced, with `[REDACTED]`. This is a safety net and not a
guarantee: a password written without a label cannot be recognized. Project
files are indexed as they are on disk, so keep secrets out of indexed files or
exclude those files with `ignore_paths`. Memories stored before version 0.12.0
are not rewritten; delete any that contain a secret, and replace that secret.

## Run remotely

For a server that agents or people reach over a network, use a public HTTPS
endpoint terminated by a reverse proxy or secure access gateway. Keep Membrick
on a private interface or network, and do not expose its plain HTTP listener
directly to the public internet. The proxy should restrict access to the
intended users and protect the dashboard and API routes.

For a proxy running on the same host, keep Membrick bound to loopback and
configure API authentication in `.membrick/server.toml`:

```toml
bind = "127.0.0.1:8080"
index = "/var/lib/membrick/memory-index"
server_token_file = "/path/to/server-token"
```

See [Server configuration](server-configuration.md) for the available
settings and their defaults.

Start the server with this settings file (from a source checkout):

```bash
cargo run --release --bin server -- --settings /etc/membrick/server.toml
```

Configure the proxy's public route, such as
`https://memories.example.com/dashboard`, to forward to
`http://127.0.0.1:8080`.

The proxy can authenticate users through OAuth/OIDC and forward an
`Authorization: Bearer <token>` header to Membrick. Alternatively, a user can
enter the Membrick API token in the dashboard's **API token** field. Protect
both `/dashboard` and its `/api/*` requests; OAuth login at the proxy does not
replace Membrick's API authentication. Choose a configured shared token or
HS256 JWT authentication. When `jwt_secret` is set, JWT authentication takes
precedence. The JWT must have a non-empty `sub`, a valid `exp`, and a subject
matching the requested user scope. Membrick does not implement the OAuth login
flow itself. See the
[Observability guide](observability.md#remote-dashboard-access-and-oauth) for
the dashboard-specific details.

If the reverse proxy runs on another host or in a separate network namespace,
bind Membrick to an interface reachable by that proxy and explicitly allow the
non-loopback listener:

```toml
bind = "0.0.0.0:8080"
allow_non_loopback = true
server_token_file = "/path/to/server-token"
```

Restrict the listener with a firewall or private network so only the proxy can
reach it. The server requires authentication for non-loopback listeners, and
the listener itself uses HTTP; terminate TLS at the trusted proxy. For
containerized or Kubernetes deployments, follow [Run Membrick with
Docker](docker.md), which includes persistent storage, secret configuration,
and a localhost-only default port mapping.

## Dashboard and observability

The dashboard is a read-only operational view of index health, search behavior,
and observed provider activity. Its telemetry and metrics endpoints are
documented in the [Observability guide](observability.md); provider coverage,
retention, and privacy details are in [Telemetry details](telemetry.md).

Search requests retain an independently published immutable generation. A
single mutable owner serializes writes and refreshes, while searches continue
against the last published view. Primary `/add` and `/add/batch` calls persist
and stage changes by default. Publication is triggered after 250 ms or 512
pending documents; full checkpoints run every 30 seconds. Refresh duration can
extend visibility delay beyond the scheduling interval.

Use `?wait_for_visibility=true` for an add response with immediate visibility
and final adjudication. `POST /flush` or `POST /v1/memories/refresh` publishes and
checkpoints previously accepted writes. See [the write flow and recovery
contract](index-concurrency.md#staged-writes-through-http-or-ipc) for settings, queue bounds,
shutdown, recovery and the single-process ownership requirement.

## Performance

See [HTTP server benchmarks](http-server-benchmarks.md). Older measurements and
diagnostics are in [Server speed history](throughput-history.md).

## Memory lifecycle and request limits

Memory lifecycle fields are optional on each `/add` message. Set
`expires_at_ms` to hide a memory after a Unix-millisecond deadline. Set
`supersedes_id` to mark an older memory as replaced. Lifecycle operations are
scoped by `user_id`:

```json
{"user_id":"user-0","doc_id":"memory-id"}
{"user_id":"user-0","replacement_id":"new-id","old_id":"old-id"}
{"user_id":"user-0"}
```

These are the request bodies for `/delete`, `/supersede`, and `/expire`,
respectively. Delete is idempotent; expire removes all expired memories for
the user. Search omits expired and superseded memories.

`/search` accepts `query`, `user_id`, and `top_k` (capped at 100); its optional
`options` field is retained for client compatibility. `/add` requires a
non-empty `messages` array, and each message must have a `role` of `user` or
`assistant` plus non-empty `content`. Identifiers are scoped and validated by
the server, so callers should use the same `user_id` for adding and searching
that user's memories. An add request accepts at most 1,024 messages; each
message is capped at 1 MiB, and identifiers are capped at 256 bytes.

`/add` is idempotent by `(user_id, request_id)`. The stored fingerprint is a
SHA-256 digest over the canonical `session_id` and messages; message content is
not copied into filter metadata. Reusing a request ID with a different session
or message payload is rejected.

The server token accepts `X-Api-Key`, `Authorization: Bearer <token>`, or the
raw token in `Authorization`. Configure the token in `server_token` or pass
`--server-token`.

Non-loopback binds require an explicit opt-in, either `allow_non_loopback =
true` in the settings file or `--allow-non-loopback`, and configured token or
JWT authentication. The option is rejected when combined
with `--allow-unauthenticated`. `--allow-unauthenticated` is intended for
single-user localhost use only.

The server limits request bodies to 16 MiB and concurrent in-flight requests to
128. Requests time out after 30 seconds.
Malformed JSON or invalid request fields return `422`; missing or invalid
credentials return `401`; an authenticated subject or configured tenant that
does not match `user_id` returns `403`; unknown routes return `404`; an
oversized body returns `413`; a busy mutation writer returns `429`; timed-out
requests return `408`; and internal search, persistence, or publication
failures return `500`.

## Local contract smoke test

```bash
curl -sS http://127.0.0.1:8080/health

curl -sS -X POST http://127.0.0.1:8080/add \
  -H "X-Api-Key: replace-with-your-server-token" \
  -H 'Content-Type: application/json' \
  --data '{
    "request_id": "local-run:session-0:chunk-0",
    "messages": [{"role": "user", "content": "I prefer dark mode."}],
    "user_id": "local-run:user-0",
    "session_id": "local-run:session-0"
  }'

curl -sS -X POST http://127.0.0.1:8080/search \
  -H "X-Api-Key: replace-with-your-server-token" \
  -H 'Content-Type: application/json' \
  --data '{
    "query": "What interface preference does the user have?",
    "user_id": "local-run:user-0",
    "top_k": 100
  }'
```
