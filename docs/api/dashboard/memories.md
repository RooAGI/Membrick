# Review memories

List what was recorded in the workspace, and approve or reject it. The
dashboard's **Memories** page uses these routes.

A memory is `pending` until a person decides. Pending and approved memories are
both searchable. Agents have no MCP tool for reviewing.

## List memories

- **Method:** `GET`
- **URL:** `/api/memories`

| Query parameter | Default | Description |
| --- | --- | --- |
| `state` | all | `pending`, `approved` or `rejected` |
| `query` | none | Text the memory must contain, ignoring case |
| `offset` | `0` | Memories to skip |
| `page_size` | `25` | From 1 to 100 |

The response has `memories`, newest first, `offset` and `total`. Each memory has
`id`, `state`, `source`, `author`, `content`, `truncated`, `recorded_at` and
`reviewed_at`. Content is cut at 2,000 characters.

## Review a memory

- **Method:** `POST`
- **URL:** `/api/memories/review`

```json
{"memory_id": "doc:memory:v2:...", "state": "rejected"}
```

The response has the new `state` and `memory_ids`. A decision covers every
memory of the same owner with the same text, ignoring case and spacing.

| State | Effect |
| --- | --- |
| `approved` | Search results carry `"review": "approved"`. Ranking does not change. |
| `rejected` | Hidden from search, lists, facts and exported packs, for any date. If it replaced another memory, that one is current again. The same text stays hidden if it is written again. |
| `pending` | Undoes either decision. |

Changing the text of a memory returns it to pending. Deleting a rejected memory
also forgets that its text was rejected. To keep it out, leave it rejected.

Rejection compares whole texts. A reworded version, or a longer conversation
that repeats the statement, is a different memory and needs its own review.

Workspace files are not listed. Edit or ignore the file instead.

### Errors

| Status | Meaning |
| --- | --- |
| `401` | Missing or invalid credentials |
| `403` | A JWT was used |
| `404` | No recorded memory has this id |

## Example

```bash
curl -H "Authorization: Bearer $MEMBRICK_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"memory_id":"doc:memory:v2:...","state":"rejected"}' \
  http://127.0.0.1:8080/api/memories/review
```

On a local server without a token, any program on the computer can call these
routes, agents included. Set a server token to prevent that.
