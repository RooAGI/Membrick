# HTTP server benchmarks

These measurements exercise Membrick through its HTTP API. They describe
server throughput for specific workloads, not retrieval quality or a universal
capacity guarantee. The runs used a local release build, a seeded corpus of
23,366 records, and Tantivy 0.25.0 unless noted otherwise.

All results are medians for Membrick 0.14.0, measured on 2026-12-26.

## Search

`POST /search` with no writes: five runs of 1,000 requests after 100 warm-up
requests. The records are spread over 23 sessions, and every record matches the
query, so each search has to rank all of them.

| Search | Clients | Searches/s | p50 | p99 |
|---|---:|---:|---:|---:|
| Default: ranks every session | 1 | **229.48** | 4.3 ms | 5.2 ms |
| Default: ranks every session | 10 | **417.40** | 21.7 ms | 50.6 ms |
| `--no-fuse-global`: ranks only the sessions the router picks | 1 | 362.04 | 2.8 ms | 3.6 ms |
| `--no-fuse-global`: ranks only the sessions the router picks | 10 | 1,193.83 | 8.1 ms | 17.0 ms |

The [published recall](benchmark-results.md) is for the default search.

## Adding memories

One client that sends as fast as it can, for three runs of 65 seconds.
"Accepted" memories are saved safely on disk. "Searchable" also counts the time
until the last one can be found.

| Request | Accepted/s | Searchable/s | p50 | p99 |
|---|---:|---:|---:|---:|
| `POST /add`, one memory | **132.45** | 120.19 | 7.0 ms | 19.1 ms |
| `POST /add/batch`, 128 memories | **2,735.26** | 2,070.41 | see below | see below |

No `/add` request was refused. The batch client sent far more than the server
takes: about 72,000 to 79,000 of its requests per run were refused with HTTP
429, so its rate is a short-term peak, and its response times mostly measure
refusals.

## Searching while memories are added

Ten search clients, and one memory added every second to one session, for three
runs of 65 seconds. Each run is paired with the same searches without writes.

| Load | Searches/s | p50 | p99 |
|---|---:|---:|---:|
| Searches only | 412.54 | 23.9 ms | 52.0 ms |
| Searches with one add per second | **378.74** | 24.0 ms | 108.8 ms |

An add took 19.5 ms (p50). None was refused, and the last one was searchable in
every run.

## HTTP and the local socket

The same MCP tool calls over HTTP and over the local socket that agents use:
four search clients and one add every 500 ms, on a small workspace of 100
documents, for three runs of 10 seconds. Every request opens a new connection.

| Transport | Searches/s | Search p50 | Search p99 | Add p50 |
|---|---:|---:|---:|---:|
| HTTP | 1,844.5 | 1.7 ms | 7.3 ms | 41.5 ms |
| Local socket | 1,953.8 | 1.5 ms | 6.7 ms | 41.1 ms |
| File queue | 303.8 | 12.8 ms | 27.1 ms | 35.8 ms |

HTTP and the socket are equally fast here: single runs varied by more than the
difference between them.

## Raw results

- [Search](https://github.com/RooAGI/Membrick/blob/main/comparison/results/search-throughput-2026-12-26.json)
- [Single adds](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-add-endpoint-2026-12-26.json)
- [Batch adds](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-batch128-2026-12-26.json)
- [Searching while adding](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-mixed-sparse-2026-12-26.json)
- [HTTP and the local socket](https://github.com/RooAGI/Membrick/blob/main/comparison/results/transports-http-ipc-2026-12-26.json)

To run them yourself, see
[`comparison/README.md`](https://github.com/RooAGI/Membrick/blob/main/comparison/README.md).

## How to read these numbers

- Throughput depends on the machine, corpus, query, concurrency, and publication
  schedule. These are local measurements on an Apple M5 Pro MacBook Pro running
  macOS 26.6.2.
- The search-only benchmark measures `POST /search`; the LongMemEval retrieval
  benchmark measures answer-session recall and is documented separately in
  [Benchmark overview](benchmark.md).
- For the cross-system comparison and older runs, see
  [Comparison](comparison.md). The benchmark scripts and raw results are in
  the repository's [`comparison/` directory](https://github.com/RooAGI/Membrick/tree/main/comparison).
