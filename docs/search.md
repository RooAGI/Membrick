# Search Membrick memories

Search lets an agent or application find useful project context from a natural
language question. Membrick ranks matching memories and source material, and
returns evidence with each hit so the caller can judge where an answer came
from.

## Search from an agent

When an agent is connected through MCP, it can call `search` with a question.
The connection scopes the search to the current project. Lifecycle hooks can
also retrieve context automatically when the agent starts work or reaches a
configured event.

See the [MCP tool reference](mcp-memory-server.md) and the guide to
[automatic recall and capture](agent-memory.md).

## Search from an application

The Python, Node.js, and Rust clients use the same `Memory` API. Each search
requires an owner ID; in project mode this keeps one user's memories separate
from another's.

=== "Python"

    ```python
    search = memory.search("How should answers be written?", user_id="alice", top_k=5)
    review = memory.review_search(search["search_id"], "alice")
    for hit in search["data"]:
        print(hit["content"], hit["score"])
    ```

=== "Node.js"

    ```js
    const search = await memory.search(
      'How should answers be written?',
      'alice',
      { topK: 5 },
    )
    const review = await memory.reviewSearch(search.search_id, 'alice')
    for (const hit of search.data) console.log(hit.content, hit.score)
    ```

=== "Rust"

    ```rust
    let hits = memory.search(
        "How should answers be written?",
        "alice",
        SearchOptions { top_k: 5, ..Default::default() },
    )?;
    for hit in hits.data {
        println!("{} ({:.2})", hit.content, hit.score);
    }
    ```

For HTTP, send `POST /v1/memories/search`. The request and response fields are
listed in the [Search API reference](api/search.md).

## Search options

- `top_k` limits how many results are returned. It defaults to 10.
- `filters` narrows results by indexed metadata when the selected interface
  supports those fields.
- `reference_date` anchors relative date phrases such as “last month.”
- `session_id` supplies recent conversation context to resolve follow-up
  questions. It does **not** restrict results to that session. To retrieve
  memories from one session, use the [list operation](api/list.md) with a
  `session_id` filter.
- `scope` separates conversation state from the owner ID. It does not grant
  access to another owner's memories.
- `valid_at` and `known_at` search as of an earlier date.

## Search as of an earlier date

Membrick keeps two times for every memory: when it was true, and when it was
recorded. They differ when you learn about a change after it happened.

| Question | Option |
| --- | --- |
| What was our deploy region on 1 March? | `valid_at: "2026-03-01"` |
| What did we have on record on 1 March? | `known_at: "2026-03-01"` |
| On 1 March, what did we believe about 1 February? | both |

```python
memory.search("deploy region", user_id="alice", valid_at="2026-03-01")
```

Both options accept an RFC 3339 time or a `YYYY-MM-DD` date, which covers that
whole UTC day. Any other value is an error. Agents can pass the same options to
the MCP `search` tool.

The search uses only the memories that existed then, and works out from those
which had been replaced or had expired. A memory that was corrected later is
returned as current for the time before the correction. Each result includes
`valid_from` and `recorded_at`.

A memory is true from its own `timestamp`, or from when it was recorded if it
has none. Agents can set `valid_from` in `add_memory` for something that became
true earlier. A project file counts from its modification time.

Some history cannot be recovered:

- Membrick keeps only the latest text of a memory or file. After an edit,
  `known_at` leaves it out for dates before the edit instead of showing the
  newer text.
- Deleted memories are gone from every date.
- Memories stored without a recorded time are left out of `known_at` searches.

As-of searches do not use the structured relation lookup that answers
questions such as "which place did both Ana and Ben visit".

## How results are found

Membrick groups memories into segments, usually one per session. A search
ranks the memories of every segment together. On a project with many segments,
start the server with `--no-fuse-global` to search only the five most promising
segments: it is faster but can miss memories. See the [server guide](server.md) for the trade-off and
[benchmark results](benchmark-results.md) for the measurements.

A code or file name in the question, such as `run_search`, `Store::open` or
`query.rs`, favors memories that contain that exact name over memories that only
contain its words.

A conversation that keeps coming back to the topic of the question ranks higher
than one that mentions it once. Membrick compares the question with all the
messages of each conversation together, leaving out what the assistant said.
Only memories that the search may return count. Searches that compare two things
skip this step.

In sessions recorded from Codex and Claude Code, what the agent wrote in its
replies ranks somewhat higher than tool output and pasted text. A memory that
contains a name you asked for keeps its place, whatever it is made of.

## Read the results

Each hit includes its content, a relative relevance score, and available source
metadata. Some results also include relation evidence or claim-state details.
Use those fields to verify the source and whether a claim is current. Ranking
can change as the project gains or updates information, so result order is not
a stable identifier.

For API schemas and examples, see [Search memories](api/search.md).
