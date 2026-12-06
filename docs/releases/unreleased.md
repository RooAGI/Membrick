# Unreleased

## Codex hooks outside Membrick projects

- Codex lifecycle hooks are user-global. Their MCP tool hook could run in a
  project without a trusted Membrick MCP server and fail with “unknown MCP
  server `membrick`”. The installer now uses a project-aware command hook that
  safely no-ops outside an installed Membrick project. Reinstalling or
  uninstalling also removes the old direct MCP hook while preserving unrelated
  user hooks.

## Compatibility changes

- A REST add that reuses a `request_id` with different content or session now
  returns HTTP `409 Conflict`; earlier server versions returned `422
  Unprocessable Entity`. REST clients that branch on the status code must
  handle `409`. Rust, Python, and Node clients continue to classify either
  status as a rejected 4xx response.

- When an explicit `request_id` is retried after upgrading from a version that
  generated a random session for each attempt, the server can recover the old
  session if the original write remains in the same store and its messages and
  metadata match exactly. It returns the original session without duplicating
  the write. Changed payloads and different explicit sessions still conflict.
