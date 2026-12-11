# Run Membrick on Floo

[Floo](https://getfloo.com) runs web apps in production for your agent, with
managed hosting, secrets, file storage, and logs. This guide deploys the
Membrick HTTP server on Floo the same way the [Docker guide](docker.md) runs
it locally: one server process, a persistent index, and token-file
authentication.

## Requirements

- A Floo account and API key
- An agent connected to the Floo MCP server (below)
- A terminal in the Membrick repository

## Connect your agent to Floo

Add the Floo MCP server to your agent's MCP configuration. It is a remote
Streamable HTTP server; authenticate with OAuth, or with your Floo API key as
a bearer token:

```json
{
  "mcpServers": {
    "floo": {
      "url": "https://api.getfloo.com/mcp",
      "headers": {
        "Authorization": "Bearer ${FLOO_KEY}"
      }
    }
  }
}
```

See the [Floo MCP guide](https://getfloo.com/docs/guides/mcp) for per-agent
setup.

## Prepare the token and settings

Generate a private server token, the same way the Docker guide does:

```bash
openssl rand -hex 32
```

Store the result as a secret on your Floo app (for example named
`MEMBRICK_SERVER_TOKEN`). Do not commit it to the repository. The server does
not read its settings from environment variables, so have your agent
materialize the secret as a token file at deploy time and point
`server_token_file` at it.

Use settings modeled on
[`deploy/docker/server.toml`](https://github.com/RooAGI/Membrick/blob/main/deploy/docker/server.toml),
with the index on persistent storage:

```toml
bind = "0.0.0.0:8080"
index = "/data/index"
server_token_file = "/run/secrets/server-token"
allow_non_loopback = true
```

Two details from the Docker and Helm setups carry over unchanged:

- **Persistent storage.** Attach Floo persistent storage for `/data`, the
  same path the Docker `membrick-data` volume mounts, so the index at
  `/data/index` survives restarts and redeploys. Do not keep the index on an
  ephemeral app filesystem.
- **One replica.** Run a single server instance. One Membrick server process
  owns writes to its index, which is why the Helm chart also runs one replica.

Listening beyond loopback requires authentication, so `allow_non_loopback`
must be paired with the token file (or a configured JWT secret) and cannot be
combined with `--allow-unauthenticated`. See
[Server configuration](server-configuration.md) for all settings.

## Deploy

Ask your agent to deploy the server from this repository, for example:

```text
Deploy the Membrick HTTP server from this repository on Floo. Build the
release server binary (see the Dockerfile), run it with a settings file that
binds 0.0.0.0:8080, keeps the index at /data/index on persistent storage,
reads the server token from a token file materialized from the
MEMBRICK_SERVER_TOKEN secret, and sets allow_non_loopback = true. Run a
single instance and give me the public HTTPS URL.
```

Floo serves the app over HTTPS, so clients reach Membrick at the deployed URL
rather than `http://127.0.0.1:8080`. The dashboard is included and served by
the same process at `/dashboard` on that URL; no separate app, port, or
dashboard flag is needed. See the [Observability guide](observability.md)
for what it displays.

## Check that it started

Set `MEMBRICK_URL` to your deployed URL and `MEMBRICK_TOKEN` to the token you
stored as a secret:

```bash
export MEMBRICK_URL="https://your-membrick-app.example.com"
export MEMBRICK_TOKEN="<your server token>"

curl "$MEMBRICK_URL/health"
```

Add and search a memory:

```bash
curl -X POST "$MEMBRICK_URL/add" \
  -H "X-Api-Key: $MEMBRICK_TOKEN" \
  -H 'Content-Type: application/json' \
  --data '{
    "request_id": "floo-demo:session-1:chunk-1",
    "messages": [{"role": "user", "content": "I prefer concise answers."}],
    "user_id": "floo-demo-user",
    "session_id": "floo-demo-session"
  }'

curl -X POST "$MEMBRICK_URL/search" \
  -H "X-Api-Key: $MEMBRICK_TOKEN" \
  -H 'Content-Type: application/json' \
  --data '{
    "query": "How should I format answers?",
    "user_id": "floo-demo-user",
    "top_k": 5
  }'
```

This uses the same routes as the [HTTP API](api/http-overview.md), including
`POST /add/batch` for adding up to 128 memory requests in one call. Open
`$MEMBRICK_URL/dashboard` and enter the token in the dashboard's **API token**
field to view memory index health, search activity, and agent activity.

## Manage data and access

Redeploying or restarting the app keeps the stored memories as long as the
persistent storage stays attached. To permanently delete the stored index,
delete that storage as well as the app, the equivalent of
`docker compose down --volumes` in the Docker guide. Back up the `/data`
storage before upgrades if you cannot afford to lose the index.

Keep the token secret private and rotate it by updating the Floo secret and
redeploying. HTTPS termination at Floo protects the token in transit, but it
does not replace Membrick's own API authentication: keep the token file
configured, and restrict who can reach the deployed URL if the memories are
sensitive. For the general remote-access requirements, see
[Run remotely](server.md#run-remotely).
