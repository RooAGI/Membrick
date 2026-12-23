# Unreleased

## Search looks beyond the routed segments

- The server now merges its routed search with a search of every segment by
  default. Before, a search returned results from at most five segments, so
  memories the router missed could not be found at any `top_k`. Any-hit
  Recall@10 rises from about 83% to 94% on LoCoMo and from 94.6% to 99.0% on
  LongMemEval-S. See [Benchmark results](../benchmark-results.md).
- Searches take longer on projects with many segments. On one project with 627
  segments, median search time is 119 ms, or 35 ms without the merge.

## Search results stay the same after a restart

- When a query word has no exact match, search can match it to a longer
  indexed word. That word was picked at random in each process, so scores and
  order could change after a restart. It is now the shortest word, then the
  first alphabetically. Documents with tied scores can still trade places.

## Automatic context leaves out retired memories

- Automatic context drops superseded and conflicted claims. When only some
  claims in a captured turn are retired, only the sentences that state them are
  left out, and the memory status says the turn is partly outdated; before, the
  whole turn was dropped. Questions about history still return superseded
  memories, labeled as historical.
- Search flags a result whose referenced source has changed, and moves it down
  by at most one place.
- The Claude Code and Codex hooks report `current` as the default memory
  status.

## Starting several clients at once works reliably

- A client that connected while the resident was still starting could fail with
  "a running resident owns this project but is reachable only through its file
  queue". The resident now publishes its socket before it announces its file
  queue, and a client tries the socket once more before it reports this error.
  The problem was introduced in v0.11.0.

## The mutation log covers every memory change

- `mutations.jsonl` now records queued adds and `enrich_doc` changes, including
  the document an `enrich_doc` call retires. If the record cannot be written,
  the change is rejected. See [Server](../server.md).

## Smaller fixes

- Temporal facts are built when a `temporal_*` method is first called, not on
  every write.
- The unused BART tokenizer, its vocabulary files, and 28 dependencies are
  removed. Only builds with the `experimental` feature contained it.
- The README no longer quotes a LoCoMo answer score that had no published
  results. It shows session recall, with per-question results in the repository.

## Search compatibility

- Merged search is on by default in `default_production_pipeline_options()`
  and in the server. Pass `--no-fuse-global` to the server to restore the
  previous behavior. `--fuse-global` is still accepted and no longer needed.
- Stores need no migration.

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
