# Unreleased

## Better search results

- The best match now ranks first more often, on both benchmarks and in lookups
  of function, type, file and error names from a real project.
- A search ranks every segment once. Before, it merged that ranking with one of
  the five most promising segments, which kept better matches from other
  sessions out of the top results. `--no-fuse-global` still searches only those
  five, and `adaptive_segment_max_n` now applies only together with it.
- The text of a memory counts for more. The terms and names extracted from it
  no longer outweigh the text itself.
- A code or file name in a question, such as `run_search` or `query.rs`, now
  favors memories that contain that exact name. Before, memories that only
  contained its words often came first.
- In sessions recorded from Codex and Claude Code, an agent's own replies rank
  somewhat higher than tool output and pasted text, unless the output contains a
  name from the question.
- The same search no longer returns results in a different order after a
  restart, which could happen for names and terms found in very many memories.
- A common word such as "the" is no longer taken for a name.
- See [Query modes](../benchmark-results.md#query-modes) for the measurements.

## Search as of an earlier date

- Search accepts `valid_at`, for what was true on a date, and `known_at`, for
  what had been recorded by a date. They work together, in HTTP, the MCP
  `search` tool, and the Python, Node.js and Rust clients. Replacement and
  expiry are worked out for that date, so a memory corrected later is found as
  it stood. See [Search](../search.md#search-as-of-an-earlier-date).
- The `add_memory` tool accepts `valid_from`, for something that became true
  before it was recorded.
- When a replacement link is added to a memory that is already stored, the time
  of the link is recorded. Links added this way by earlier versions count from
  the time their document was recorded.

## Review memories

- The dashboard has a **Memories** page to read what was recorded, and approve
  or reject it. The same actions are available over HTTP. See
  [Review memories](../api/dashboard/memories.md).
- A rejected memory is hidden from search, lists, facts and exported packs. The
  same text stays hidden if it is written again, and a memory it had replaced
  is current again.
- Search results show which memories a person approved.

## Teams

- One server can hold several teams. With `[identity]` in the server settings,
  each request carries a short signed pass that names a person, a team and a
  role, and reaches only that team's own store. See
  [Teams with signed identity passes](../server.md#teams-with-signed-identity-passes).

## Fixes

- With `jwt_secret` set, a user's JWT could read a recorded agent search result
  through `/api/mcp-search-response` by giving its search id. That route now
  needs the server token, and user JWTs are refused on every route that is not
  a user memory route.
- The MCP `search` and `list_memories` tools no longer return expired
  memories. HTTP search already hid them. On large stores the check makes an MCP
  search slightly slower.
- `list_memories` now includes memories saved with `add_memory`. It showed only
  those captured from agent sessions. It lists the newest first and returns
  each memory's `id`.

## Less memory

- Large projects take noticeably less memory. The files on disk do not change.
- Each segment's word lookup is now a sorted list instead of a tree, and segments
  no longer keep lists that search does not read.
- Words, entity names and document ids that repeat across memories are kept in
  memory once.
- Each memory's details, such as its filters and dates, are kept in memory once
  instead of twice.
- A long memory is searched in parts. The parts now point into the memory's text
  instead of each holding a copy.

## Restarts reuse the search index

- Memories added while Membrick is running no longer make the next start
  rebuild their part of the search index. Each checkpoint now saves the parts
  that changed.
- Saved parts load in parallel.
- Stored memories load in parallel too, so large projects restart faster.
- The first start after upgrading from v0.10 or earlier still rebuilds the
  index once, because those versions did not mark it as reusable. This can take
  a minute or more for a large store.

## Compatibility

- Searches can return different results, or the same ones in another order. The
  search index does not need a rebuild.
- In Rust, `SearchOptions` and `SearchRequestWithFilterAst` have a new field,
  `as_of`. `SearchMemory` has `valid_from`, `recorded_at` and `review`,
  `MemoryRecord` has `review`, and `WriteAdjudicationReceipt` has
  `rejected_doc_ids`. Code that builds them as struct literals must set them.
