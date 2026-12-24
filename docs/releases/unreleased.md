# Unreleased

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

## Compatibility

- Searches without the new options return the same results as before.
- In Rust, `SearchOptions` and `SearchRequestWithFilterAst` have a new field,
  `as_of`, and `SearchMemory` has `valid_from` and `recorded_at`. Code that
  builds them as struct literals must set them.
