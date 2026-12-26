# Server speed history

Earlier server speed measurements and diagnostics, kept for reference. They used
older versions or different setups. For the most recent server measurements, see
[HTTP server benchmarks](http-server-benchmarks.md). "Current" and "latest" in
the text below mean at the time of each run.

## Comparison runs

### HTTP search load

The normalized service run used 23,366 records, 100 requests per cell,
`top_k`/`limit` 20, and a keyword query on the same local machine. The Membrick
rows are the historical v0.1.9 single-index baseline. They predate the v0.2.0
Axum/snapshot refactor and do not describe the current release.

| System | Concurrency | p50 | p90 | p99 | Throughput |
|---|---:|---:|---:|---:|---:|
| Membrick | 1 | 6.96 ms | 7.65 ms | 28.17 ms | 140 req/s |
| AgentMemory | 1 | 7.04 ms | 10.53 ms | 16.94 ms | 130 req/s |
| Membrick | 10 | 10.23 ms | 11.87 ms | 12.52 ms | 952 req/s |
| AgentMemory | 10 | 58.81 ms | 60.35 ms | 61.33 ms | 171 req/s |

In this historical run at concurrency 10, Membrick delivered about 5.6× the
throughput. This measures service behavior, not retrieval quality; the endpoint
implementations and corpus contents are not identical. The full run is in
[`latency-23366.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/latency-23366.json).
There is no separate throughput run against the exact v0.2.1 release artifact.

### v0.2.0 layout throughput

The current uncached layout run is recorded in
[`throughput-layout-v0.2.0.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-layout-v0.2.0.json).
It used release mode, 23,366 records, 100 requests per cell, `top_k: 20`, and
the query `deployment configuration system decision`. The machine was an Intel
Core i7-7700K with 8 logical CPUs running Ubuntu 22.04.5 LTS (kernel
5.15.0-177-generic) with Rust 1.94.1.

| Layout | C=1 req/s | C=10 req/s | C=10 p50 |
|---|---:|---:|---:|
| Single index | 50.02 | 261.72 | 38.36 ms |
| Global segmented | 83.19 | 385.81 | 25.54 ms |
| Routed segment | 88.10 | 433.32 | 22.28 ms |

These are local uncached measurements. The `single`, `global`, and `segment`
runner commands are documented in `comparison/README.md`.

#### Historical v0.2.0 macOS rerun (2026-09-17)

A fresh rerun was performed on 2026-09-17 against the current server build. It
used the same 23,366-record corpus, 100 requests per cell, `top_k: 20`, keyword
query, and disabled query cache. The corpus was seeded through `POST /add/batch`
and the search measurements used the standard `comparison/http_latency.py`
client through `uv`.

| Layout | C=1 req/s | C=10 req/s | C=10 p50 | C=10 p99 |
|---|---:|---:|---:|---:|
| Single index | 148.42 | 997.62 | 8.87 ms | 18.39 ms |
| Global segmented | 237.82 | 1,306.82 | 6.30 ms | 12.39 ms |
| Routed segment | 237.84 | 1,512.31 | 5.91 ms | 11.97 ms |

The machine was a MacBook Pro (Mac17,9) with an Apple M5 Pro chip (15 cores)
and 24 GB RAM, running macOS 26.6.2. The toolchain was Rust 1.96.0, Cargo
1.96.0, and uv 0.12.7. These results are local uncached measurements and
should not be compared directly with the Ubuntu results above without matching
the hardware and software environment. The provider MCP watcher is not
initialized by this standalone HTTP benchmark; the run validates the current
server build but is not an isolated watcher-overhead measurement.

#### Tantivy 0.25.0 throughput verification (2026-10-04)

The current dependency remains Tantivy 0.25.0. This matched five-run release
comparison used 23,366 records across five sessions, 1,000 measured requests
and 100 warm-ups per concurrency cell, `top_k: 20`, and the same keyword query.
The table reports median throughput across runs:

| Layout | Tantivy | C=1 req/s | C=10 req/s |
|---|---:|---:|---:|
| Single index | 0.25.0 | 376.70 | 2,246.69 |
| Routed segments | 0.25.0 | 332.79 | 888.86 |
| Single index | 0.26.2 | 601.71 | 2,769.53 |
| Routed segments | 0.26.2 | 354.91 | 901.29 |

The 0.26.2 upgrade had higher measured throughput, but the 500-question
LongMemEval rerun showed lower retrieval quality, so this project stays on
0.25.0. These rates describe this specific machine and workload; they are not
directly comparable with the shorter 100-request v0.2.0 runs above. Full
measurements, latency percentiles, binary hashes, and protocol are in
[`throughput-tantivy-upgrade-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-tantivy-upgrade-2026-10-04.json)
and the [Tantivy verification notes](releases/tantivy-0.26.2-verification.md).

#### Single-index optimization diagnostic

On 2026-10-03, a single-index build with the current query-path optimizations
measured 322.59 req/s at C=1 and 1,723.67 req/s at C=10. It used 23,366
records, 100 measured requests and 10 warm-ups per concurrency level, disabled
query caching, and used the same keyword query. This was one run from a dirty
working tree on Darwin arm64; the exact hardware model was not recorded. Treat
it as a diagnostic for that source state, not as a release result or a direct
comparison with the five-run, cold-start v0.2.0 table. Details and raw values
are in
[`throughput-single-index-2026-10-03.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-single-index-2026-10-03.json).

#### Routed segment throughput and Rayon investigation (2026-10-04)

To isolate the C=10 gap, I reran one segment and 23 session segments under a
matched workload: 23,366 records, the same keyword query and `top_k: 20`, 1,000
measured requests and 250 warm-ups per concurrency cell, and five repetitions.
The multi-segment route selected five segments. The table reports median
throughput and median p50 latency across runs.

| Layout | C=1 req/s | C=1 p50 | C=10 req/s | C=10 p50 |
|---|---:|---:|---:|---:|
| One segment | 392.81 | 2.481 ms | 2,477.54 | 3.726 ms |
| 23 segments, route 5 | 484.43 | 2.035 ms | 1,274.95 | 7.686 ms |

The route scorer is not the main cost. In a separate instrumented profile at
C=10, query-term preparation had a 0.012 ms median, route scoring 0.066 ms, and
selected-segment execution 6.003 ms. The profile has 750 samples per stage,
including 250 warm-ups and 500 measured requests, and must not be used as a
throughput measurement because the timers add overhead. It also corrects earlier
instrumentation descriptions: `filter_ms` times document filtering, while the
old `default_segment_execution_ms` included coordinator setup as well as query
execution.

We tested whether limiting each request's Rayon fan-out would improve C=10
throughput. Under the same five-segment route and five-run workload, smaller
caps made throughput worse:

| Per-request fan-out cap | C=1 req/s | C=10 req/s |
|---:|---:|---:|
| 1 | 205.43 | 1,011.25 |
| 2 | 297.45 | 1,060.68 |
| 8 (current cap) | 484.43 | 1,274.95 |

Rayon uses a shared, bounded worker pool. Ten HTTP requests can enqueue segment
tasks concurrently, but do not create 50 Rayon workers. The evidence does not
support changing pool size based on HTTP concurrency or shrinking the
per-request fan-out. The expensive part is doing multiple segment searches per
request.

We then measured route widths 1, 2, 3, and 5. Narrower routes raised C=10
throughput, but lowered Recall@5 on the 100-question LongMemEval-S diagnostic
subset:

| Segments searched | C=10 req/s | Recall@5 | Any-hit Recall@5 |
|---:|---:|---:|---:|
| 1 | 2,336.67 | 0.534 | 0.68 |
| 2 | 1,565.83 | 0.723 | 0.85 |
| 3 | 1,424.67 | 0.811 | 0.89 |
| 5 (current default) | 1,274.95 | 0.886 | 0.94 |

This is a 100-question diagnostic, not a basis for changing the default. Keep
the current route width of five and Rayon cap of eight for now. A promising
follow-up is to search two segments first and expand toward five when the
results look weak; validate any change on the complete 500-question set.
Compile-time sweep values were restored afterward. These measurements were
made on a modified working tree, so they are diagnostics rather than release
claims. Earlier trials fixed redundant corpus-wide ID allow-list construction
in the filter path, then used Instruments to inspect candidate scoring and
allocation. Partial ranking reduced a small ranking timer but yielded only a
modest throughput change; removing candidate-ID materialization changed an
internal timer but did not show a repeatable end-to-end gain. The detailed
trial record and related artifacts are in the
[server performance notes](#multi-segment-routed-filter-cost).

Artifacts: [matched one-vs-five run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-one-vs-five-2026-10-04.json),
[fan-out and route-width sweep](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-concurrency-breadth-sweep-2026-10-04.json),
[query-stage profile](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-query-stage-profile-2026-10-04.json),
and [LongMemEval width 1](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-route-width-1-100-2026-10-04.json.gz),
[2](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-route-width-2-100-2026-10-04.json.gz),
[3](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-route-width-3-100-2026-10-04.json.gz),
and [5](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-route-width-5-100-2026-10-04.json.gz).

#### Mixed HTTP read/write load

The layout throughput run above measures reads after seeding the corpus. For
read performance during writes, use the mixed-load runner. It seeds an
isolated temporary corpus, measures a read-only control, then runs ten search
workers concurrently with batch writers. Search terms vary by request to avoid
reusing the same prepared-query cache entry. The report includes read/write
throughput and latency percentiles, rejected writes, and a check that a record
accepted during the mixed phase can be retrieved after that phase.

```bash
python3 comparison/mixed_load.py \
  --seconds 15 --readers 10 --writers 1 --write-batch 8 \
  --repetitions 3 \
  --output comparison/results/throughput-mixed-read-write-latest.json
```

The paired control and mixed workload run against the same server and corpus;
each repetition starts with a fresh temporary index. See the latest mixed-load
artifact at
[`throughput-mixed-read-write-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-mixed-read-write-2026-10-04.json).

The October 4 artifact is retained as historical diagnostic evidence. Its
readers used `mixed-bench-user` while the seed belonged to `bench-user`, so its
6,053 req/s control measured empty-scope queries. It cannot be compared with
populated-corpus throughput. The corrected runner searches `bench-user`,
records empty responses and measures final flush time. See the staged-write
results below for the corrected workload.

#### Write-only diagnostic (2026-10-05)

One sequential writer ran with no concurrent searches against a release server
using Tantivy 0.25.0 on an Apple M5 Pro. Each cell used a fresh index seeded
with 23,366 records, five warm-up calls, an eight-second measured phase, and
three repetitions. Batch size is the number of add requests in each
`/add/batch` HTTP call.

| Add requests per batch | HTTP req/s | Records/s | p50 latency | p95 latency |
|---:|---:|---:|---:|---:|
| 1 | 3.42 | 3.42 | 293.614 ms | 306.294 ms |
| 8 | 1.72 | 13.76 | 579.729 ms | 591.153 ms |
| 32 | 0.83 | 26.58 | 1,203.081 ms | 1,217.001 ms |
| 128 | 0.74 | 94.20 | 1,340.838 ms | 1,387.500 ms |

Batching increased record throughput as batch size grew; 128 adds per request
delivered about 27.5 times the single-add record rate, with higher request
latency. No writes failed, and a final search found the last written record in
every repetition. This is a working-tree diagnostic, not a release capacity
claim. The [raw results](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-2026-10-05.json)
include environment and per-repetition details; reproduction instructions are
in the [comparison README](https://github.com/RooAGI/Membrick/blob/main/comparison/README.md#write-only-http-throughput).

#### Write path optimization profile (2026-10-05)

A macOS `sample` profile during the workload attributed about 44% of sampled
write-path CPU time to rebuilding and persisting the full semantic record
snapshot, and about 35% to refreshing segmented indexes and routing summaries.
We changed both semantic JSON files to compact serialization while preserving
the documented `chunk_lifecycle.json` sidecar. Receipt persistence now appends
only newly created receipts to `receipts.jsonl`; existing `receipts.json` files
remain readable, and retries can reconstruct missing receipts from stored
documents.

A full three-repetition rerun on the same Apple M5 Pro setup measured 3.91
records/s for one add per request, versus 3.42 in the earlier baseline. The
median p50 fell from 293.614 ms to 255.507 ms. Batches of 128 measured 94.03
records/s versus 94.20, with p50 latency of 1,346.843 ms versus 1,340.838 ms.
The single-add improvement is directional; the largest batch shows no
meaningful gain. All 12 cells had zero errors and the last record was visible
to search. These are working-tree diagnostics, not release capacity claims.
The earlier exploratory run that skipped the lifecycle sidecar is not used as
the comparison because it changed a documented persisted artifact. See the
[compatibility-preserving rerun](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-compact-records-2026-10-05-rerun.json),
[exploratory compact run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-compact-records-2026-10-05.json),
and [receipt-journal comparison](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-receipt-journal-2026-10-05.json).

#### Staged write flow (2026-10-05)

The primary HTTP server now persists adds to a synced journal, accumulates them
in the mutable store and publishes an independent read view. Defaults are a
250 ms publication trigger, 512 pending documents and a 30-second checkpoint
cadence. [The concurrency document](index-concurrency.md#staged-writes-through-http-or-ipc)
explains visibility, flush, recovery and ownership.

The write-only runner separately reports durable acknowledgement rate and
published record rate. Published rate includes the final flush and checkpoint;
it avoids treating an unfinished backlog as completed work. The previous
synchronous diagnostic acknowledged already published writes, so compare it
with the new published rate when assessing completed-work throughput.

The final write-only rerun used the same 23,366-record seed, 23 session groups,
five warm-up requests, eight seconds per cell and three repetitions. No build
or test process ran alongside this rerun. All writes succeeded and the last
record was searchable in all six cells.

| Add requests per HTTP batch | Previous published records/s | Staged ack records/s | Published records/s including flush | Ack p50 | Ack p99 |
|---:|---:|---:|---:|---:|---:|
| 1 | 3.91 | 44.22 | 42.53 | 3.990 ms | 1,115.332 ms |
| 128 | 94.03 | 307.50 | 259.98 | 4.959 ms | 1,851.218 ms |

Completed-work throughput increased about 10.9 times for single adds and
2.8 times for batches of 128. Final flush took roughly 0.34 seconds for single
adds and 1.65 seconds for batches of 128. These short runs show the effect of
accumulation and deferred checkpoints; sustained capacity needs a longer run
that includes multiple periodic checkpoints.

The corrected mixed run used 23,366 seeded records, 23 session groups, ten
readers, one writer, batches of eight and three paired 10-second repetitions.
Its median populated-corpus read-only rate was 1,145.63 req/s, with 8.602 ms
p50. During writes, median search rate was 788.59 req/s, with 11.033 ms p50
and 22.606 ms p95. Writes acknowledged at 188.00 records/s (23.50 HTTP req/s)
and completed at 181.75 records/s including final flush. Median write p50 was
4.102 ms; p99 was 1,665.212 ms. Every search returned results, all operations
succeeded, and the final written record was searchable in every repetition.

Readers now retain the previous generation during refresh, so refresh no longer
holds their service lock. CPU contention remains: rebuilds consume CPU and the
single writer pauses ingestion during publication. The high write p99 is an
expected limitation of this simple sequential design, and the 250 ms trigger
is not a 250 ms visibility guarantee. These are working-tree diagnostics on
an Apple M5 Pro with Tantivy 0.25.0, not release capacity claims.

Raw reports: [write-only](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-staged-2026-10-05-final.json)
and [corrected mixed workload](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-mixed-read-write-staged-2026-10-05.json).

Reproduce the staged measurements after building the release server:

```bash
cargo build --release --bin server
python3 comparison/write_only.py --batch-sizes 1 128 --seconds 8 --repetitions 3 \
  --output comparison/results/throughput-write-only-staged-latest.json
python3 comparison/mixed_load.py --seconds 10 --readers 10 --writers 1 \
  --write-batch 8 --repetitions 3 \
  --output comparison/results/throughput-mixed-read-write-staged-latest.json
```

#### Sustained staged-write profile and rerun (2026-10-05)

We profiled the single mutable writer during a 65-second, one-writer/no-reader
HTTP run on the same 23,366-record, 23-session corpus. The first profile showed
`SemanticAggregate::remove_doc` consuming 5,119 of 8,367 writer-thread samples.
Every changed document called it, including new documents absent from the
aggregate; it scanned all posting maps even when there was nothing to remove.
An early return when `doc_to_chunks` has no entry reduced this to one sample in
the matched follow-up profile. The check also handles existing documents with
zero chunks because insertion stores an empty `doc_to_chunks` entry.

The next profile showed repeated per-document sorting while appending semantic
postings. Inserts now append and mark changed keys; the immutable index builder
sorts those posting lists once immediately before publication. The profile
after this change no longer showed `insert_doc_state` sorting in the refresh
stack. Segmented catalog and routing-summary refresh remain the largest sampled
costs, so publication can still stall the single writer.

The release-mode, three-repetition default-schedule run used Tantivy 0.25.0,
five warm-up requests, 65 measured seconds per cell, a 250 ms refresh trigger,
512 pending documents, and a 30-second checkpoint interval. Each run flushed
after measurement and found its last record through search. The earlier
baseline artifact used the same schedule and corpus but only one run per cell.

| Add requests per HTTP batch | Earlier ack records/s | Earlier published records/s | Current ack records/s | Current published records/s | Current p50 | Current p95 | Current p99 |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 44.99 | 44.71 | 49.12 | 48.77 | 3.955 ms | 4.181 ms | 1,066.625 ms |
| 128 | 211.20 | 204.06 | 304.13 | 293.56 | 4.951 ms | 1,921.721 ms | 2,063.493 ms |

At batch size 128, acknowledgement throughput improved 44% and published
throughput improved 44%; p99 fell from 2,845.844 ms to 2,063.493 ms. Single
adds improved by about 9%. The comparison is directional because the baseline
has one repetition while the updated run has three. These remain local
working-tree diagnostics, not release-capacity claims.

A separate three-repetition diagnostic set the refresh threshold to 32,768
documents to isolate amortized write cost while retaining the 30-second
checkpoint. It measured 1,454.98 acknowledged and 1,299.84 published
records/s for batches of 128, with 4,114.138 ms p99. This threshold is an
experimental setting, not the production default; it trades publication
frequency for longer visibility delays and larger refresh stalls.

Raw reports: [default schedule](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-staged-long-default-3rep-2026-10-05.json),
[large-threshold diagnostic](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-staged-long-batch32768-batched-sort-3rep-2026-10-05.json),
and [earlier baseline](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-staged-long-baseline-2026-10-05.json).
Reproduce with the benchmark schedule flags:

```bash
python3 comparison/write_only.py --batch-sizes 1 128 --seconds 65 --repetitions 3 \
  --output comparison/results/throughput-write-only-staged-long-latest.json
```

#### Background publication diagnostic (2026-10-05)

After moving index preparation and checkpoint serialization to the background
publisher, we ran three 65-second repetitions per HTTP batch size against the
same seeded corpus. This release binary was built from working-tree changes on
revision `a1907ffe66ae8fb26e082845986a0b29b53b4096`, with Tantivy 0.25.0, one
writer, no readers, a 250 ms refresh trigger, 512-document refresh batches,
and a 30-second checkpoint interval.

| Add requests per batch | Accepted records/s (median) | Completed records/s including final flush (median) | p50 | p95 | p99 | Final flush |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 221.05 | 212.30 | 3.996 ms | 4.643 ms | 5.945 ms | 2.68 s |
| 128 | 2,528.43 | 1,983.57 | 1.480 ms | 3.855 ms | 6.168 ms | 17.86 s |

The batch-128 load exceeded publisher capacity: each run accepted 164,352
records, then returned 25,478–25,766 HTTP 429 responses as the pending-write
limit applied. Its acknowledgement rate is therefore burst throughput, not a
sustainable no-rejection rate. Publication lagged acceptance, and the final
flush took about 18 seconds. Single-add runs had no 429 responses. Every run
returned a successful flush and the benchmark found its last accepted record
through search, but it does not yet verify every accepted ID. Treat these as
local diagnostics, not a capacity guarantee or a like-for-like historical
comparison.

The complete raw report records the binary SHA-256, seed size, latency values,
errors, and each repetition: [background publication write-only report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-long-2026-10-05.json).

The runner's completed-work rate is accepted records divided by measurement
duration plus final-flush duration. It is useful for comparing the full run and
drain, but it is not a direct measurement of the background publisher's steady
service rate. The reports do not yet expose per-generation build throughput or
the pending-document high-water mark.

#### Copy-on-write capture rerun (2026-10-05)

After sharing the source-document, record, and chunk-lifecycle maps across
publication capture, we repeated the same three 65-second cells with a rebuilt
release binary (SHA-256 `969f7ad50da09656cb7a8b29caf3ec4a41f737d81fff398396e89cd8ffac0d02`).
Single-add throughput measured 225.21 accepted and 215.46 completed records/s
at the median, versus 221.05 and 212.30 before the map-sharing change. Median
p50/p95/p99 latency was 3.995/4.257/6.024 ms. All three single-add runs had no
429s, successful flushes, and searchable final writes. The observed throughput
gain is small and should be treated as within local run variation until paired
repetitions confirm it.

With 128 records per request, the median remained 2,528 accepted records/s,
while median completed-work throughput was 1,927.65 records/s. This saturated the
pending-write limit, with 24,992–27,110 rejected requests per run and final
flushes of 17.0–23.8 seconds. It remains a burst measurement, not a sustainable
write rate. [Copy-on-write rerun report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-cow-long-2026-10-05.json)
contains all repetitions and per-run outcomes.

The completed-work rate is accepted records divided by measurement time plus
final-flush time. It does not directly measure publisher service capacity.

#### Temporal append and coalescing diagnostics (2026-10-05)

An append-only temporal-fact path avoids sorting and rebuilding existing facts
when new records follow the corpus date/document order. Replacements, deletes,
and out-of-order writes keep the full-rebuild fallback. Three 65-second release
runs measured 224.37 accepted / 217.54 completed single records/s, effectively
unchanged from the copy-on-write run. Batch-128 median was 2,528.46 accepted /
1,977.12 completed records/s, with 25,501–26,673 rejected requests. The temporal
rebuild was not the dominant write bottleneck for this benchmark. [Temporal
append report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-temporal-incremental-2026-10-05.json)
contains the binary hash and per-run results.

We then raised the publication trigger from 250 ms / 512 documents to 1 second
/ 4,096 documents for three 65-second batch-128 runs. Median accepted rate was
2,583.54 records/s; completed-work rate was 2,077.75 records/s. Final flushes
took 14.5–16.3 seconds, and each run still rejected 26,760–27,128 requests.
Coalescing reduced rebuild overhead modestly but did not eliminate saturation.
All flushes succeeded and the final accepted write was searchable. This is a
diagnostic schedule, not a new default. [Coalescing report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-coalesced-2026-10-05.json)
records the schedule and binary hash.

The write-only harness uses the production segmented layout and seeds 23
session segments. Its default writer round-robins records across those same 23
sessions, so a 128-request publication touches every segment. A paired
three-run, 15-second probe compared that pattern with writes pinned to the
existing `bench-session-0` segment. Round-robin measured 6,058 accepted / 3,531
completed records/s; concentrated writes measured 5,683 / 3,945. These short
cells still saturated admission (about 9,000 and 6,700–6,800 rejections per
run respectively), and corpus growth makes them directional only. The completed
rate includes final flush. Both reports contain raw run data:
[round-robin](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-distribution-probe-2026-10-05.json)
and [concentrated](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-concentrated-probe-2026-10-05.json).
The write-only runner now accepts `--writer-session-group` for this comparison.

#### Direct `/add` endpoint (2026-10-05)

The earlier 225 records/s single-write measurement used `/add/batch` with one
request per HTTP call. We repeated the same 65-second, three-repetition load
against the actual `/add` endpoint using the same release binary. `/add`
measured 222.52 accepted records/s and 212.36 completed-work records/s at the
median, with 3.996 ms p50, 4.336 ms p95, and 6.964 ms p99 acknowledgement
latency. There were no 429s; every flush succeeded and the last accepted record
was searchable. Both routes use the same durable staged writer, so this
confirms the single-add API itself accepts about 220 writes/s under this local
configuration. Acknowledgement means the journal was synced; search visibility
is provided by later publication/flush. [Direct `/add` report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-add-endpoint-2026-10-05.json)
includes the binary hash and per-run results.

#### Read-heavy mixed-load checks (2026-10-05)

To model an infrequently changing corpus, we paired three 65-second read-only
phases with three phases using ten search workers and one writer submitting one
single-document add per second. Each pair used the same seeded 23,366-record
corpus and fresh server process. Read throughput medians were 1,171 searches/s
without writes and 1,118 searches/s with sparse writes; the median paired
change was about -2%. Median search p99 changed from 16.953 ms to 17.965 ms.
All 195 writes were accepted, there were no 429s, each flush completed in
0.261–0.298 seconds, and the final accepted record was searchable in every run.
The per-run read throughput varied, so treat this as a directional local
measurement.

We also ran one intentionally saturated probe with ten readers and an
unrestricted batch-8 writer. Search throughput fell from 1,277 to 305
searches/s, 13,803 write requests were rejected with 429, and the explicit
flush hit the server's 30-second HTTP timeout (408); the last accepted record
was not yet searchable when checked. That overload result is not representative
of one write per second, but it shows the bounded publisher correctly applies
backpressure while heavy writers compete with searches.

Raw reports: [sparse mixed load](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-mixed-sparse-2026-10-05.json)
and [saturated probe](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-mixed-probe-2026-10-05.json).
The mixed-load runner supports `--write-interval-ms` to reproduce sparse rates.

After adding a fixed writer-session option, we repeated the same paired
three-repetition run on the current release binary with one single-document
write per second pinned to the existing `bench-session-0` segment. Median
read throughput was 1,209 searches/s in control and 1,249 searches/s with
writes; median search p99 changed from 17.445 to 18.352 ms. All 195 writes were
accepted with no 429s, flushes took 0.212–0.215 seconds, and every final write
was searchable. This measured no meaningful read-throughput loss for sparse,
concentrated writes. [Concentrated mixed-load report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-mixed-concentrated-2026-10-05.json)
records the paired data, writer-segment distribution, and binary hash.

The write-path changes also passed a retrieval control: a release-mode,
single-index rerun on the same 500 LongMemEval questions with `k=1,3,5,10,20`
matched the Tantivy 0.25.0 control's top-10 session ranking for all 500
questions. Recall@5/10/20 was 94.2%/96.8%/97.6%, MRR 0.86965, and NDCG@10
0.85115 in both reports. The rerun and control are available as [write-path
rerun](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-current-2026-10-05-write-publication-k20.json.gz)
and [Tantivy 0.25.0 control](https://github.com/RooAGI/Membrick/blob/main/comparison/results/retrieval-longmemeval-current-2026-10-05-tantivy-0.25.0-control.json.gz).

## Server diagnostics

These are HTTP service-load measurements, not retrieval-quality measurements.
Each row identifies the server state and workload. Do not treat a package
release's date as proof that a benchmark ran against that exact release: the
v0.2.1 release has no separately recorded throughput run.

The cross-system baseline is from v0.1.9. It used a 23,366-record corpus,
100 `POST /search` requests per concurrency level, `top_k: 20`, the query
`deployment configuration system decision`, and a release-mode, file-backed
single index. Latency is milliseconds; throughput is completed requests per
second.

| Concurrent requests | p50 | p90 | p99 | Throughput |
|---:|---:|---:|---:|---:|
| 1 | 6.96 ms | 7.65 ms | 28.17 ms | 139.52 req/s |
| 10 | 10.23 ms | 11.87 ms | 12.52 ms | 952.07 req/s |

The first post-refactor v0.2.0 routed-segment run used the same corpus and
query, but a different server/index implementation:

| Concurrent requests | p50 | p90 | p99 | Throughput |
|---:|---:|---:|---:|---:|
| 1 | 10.39 ms | 10.90 ms | 12.21 ms | 95.00 req/s |
| 10 | 23.71 ms | 38.02 ms | 45.89 ms | 386.55 req/s |

The v0.1.9 numbers are historical and are not a like-for-like comparison with
the segmented v0.2.0 server.

The published v0.2.0 layout comparison is the five-repetition, uncached
cold-start run from 2026-09-17. It used 23,366 records, 100 requests per cell,
`top_k: 20`, the query above, and no warm-up requests. The machine was a
MacBook Pro (Mac17,9), Apple M5 Pro (15 cores), 24 GB RAM, macOS 26.6.2, with
Rust 1.96.0, Cargo 1.96.0, and uv 0.12.7. Values are medians across the five
runs:

| Layout | C=1 throughput | C=10 throughput | C=10 p50 | C=10 p99 |
|---|---:|---:|---:|---:|
| Single index | 148.42 req/s | 997.62 req/s | 8.87 ms | 18.39 ms |
| Global segmented | 237.82 req/s | 1,306.82 req/s | 6.30 ms | 12.39 ms |
| Routed segment | 237.84 req/s | 1,512.31 req/s | 5.91 ms | 11.97 ms |

The five-run summary and raw repetitions are in
[`throughput-layout-latest.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-layout-latest.json).
An earlier five-run cold-start experiment is preserved separately in
[`throughput-layout-cold-start-2026-09-17.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-layout-cold-start-2026-09-17.json);
it produced different medians and must not be merged with the later run.

### Single-index diagnostic on the server

On 2026-10-03, the optimized single-index working tree was measured once with
the same 23,366-record query workload. This is a diagnostic run, not a tagged
release result or a five-run release benchmark. It used the release server
with `agent-integrations`, 100 measured requests and 10 warm-up requests per
concurrency level, cache disabled, `top_k: 20`, and the query
`deployment configuration system decision`:

| Concurrency | p50 | p90 | p99 | Mean | Throughput |
|---:|---:|---:|---:|---:|---:|
| 1 | 3.063 ms | 3.227 ms | 3.405 ms | 3.089 ms | 322.59 req/s |
| 10 | 5.382 ms | 9.060 ms | 10.908 ms | 5.558 ms | 1,723.67 req/s |

The run used a local Darwin arm64 host; the exact hardware model was not
captured. The source was the `274b5c1` checkout with uncommitted working-tree
changes, so these numbers describe that measured build only. The full result
and command are in
[`throughput-single-index-2026-10-03.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-single-index-2026-10-03.json).
Because this run used warm-ups and only one repetition, compare it with the
published v0.2.0 cold-start medians as directional evidence, not as a strict
apples-to-apples release regression or release claim.

Before the one-segment filter fix, global-index mode was measured once with the
same record count, query, cache setting, request count, and warm-up count. The
benchmark seeder gives all records one session ID, so the segmented snapshot
contains exactly one global segment:

| Concurrency | p50 | p90 | p99 | Mean | Throughput |
|---:|---:|---:|---:|---:|---:|
| 1 | 8.553 ms | 9.216 ms | 9.387 ms | 8.633 ms | 115.61 req/s |
| 10 | 11.536 ms | 14.595 ms | 23.462 ms | 12.259 ms | 786.29 req/s |

This is the pre-fix working-tree diagnostic. It had one repetition and its
exact hardware model and server feature set were not captured. The command and
full result are in
[`throughput-global-segmented-2026-10-03.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-global-segmented-2026-10-03.json).

The one-segment filter fix switched this case to the same bitmap-based filter
path used by single-index mode. The rerun used the same workload and 100
requests per concurrency cell:

| Concurrency | p50 | p90 | p99 | Mean | Throughput |
|---:|---:|---:|---:|---:|---:|
| 1 | 3.066 ms | 3.248 ms | 3.476 ms | 3.098 ms | 321.60 req/s |
| 10 | 5.021 ms | 8.137 ms | 10.728 ms | 5.470 ms | 1,775.21 req/s |

That is 2.8x the pre-fix throughput at C=1 and 2.3x at C=10 in these single
runs. The after-fix result is close to the separate single-index diagnostic;
these remain working-tree measurements, not release claims. Full results are
in
[`throughput-global-one-segment-2026-10-03.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-global-one-segment-2026-10-03.json).

#### Why the one-segment path is slower

An instrumented 10-request profile on the same workload compared this
one-segment snapshot with `--single-index`. At C=1, the global-index run
reported about 2.6–3.2 ms in filter preparation and about 3.8–4.3 ms in the
index query. The single-index control reported about 0.034–0.045 ms in filter
preparation and about 1.2–1.4 ms in the index query. The HTTP p50s in those
short profile runs were 9.18 ms versus 3.47 ms at C=1, and 21.77 ms versus
7.97 ms at C=10.

The profile explains the gap. Before the fix, when a segmented snapshot had
one segment, the query executor used `query_single_segment`, but filter
preparation still called `doc_ids_matching_filters` whenever the semantic
relation store was nonempty.
The benchmark corpus has semantic relations but no superseded documents, so
`semantic_visibility_requires_doc_ids` is false and this full string-ID
allow-list is unnecessary. The single-index path applies the user filter
directly as a bitmap. Before the fix, filter preparation took about 2.6–3.2 ms
for the segmented snapshot; after the fix it took 0.034–0.037 ms. The index
query fell from about 3.8–4.3 ms to about 1.0–1.4 ms. This confirms the
bitmap-versus-allow-list difference caused most of the gap; it is not inherent
to one segment. Relevant code is in
[`persistence.rs`](https://github.com/RooAGI/Membrick/blob/main/src/pipeline/persistence.rs)
and
[`query_plan.rs`](https://github.com/RooAGI/Membrick/blob/main/src/query_plan.rs).

#### Multi-segment routed filter cost

A follow-up profile used the same 23,366-record routed workload, once with all
records in one session segment and once spread across 23 session segments.
The query selected five segments in the multi-segment case. Filter preparation
rose from a 0.034 ms median in the one-segment case to 2.959 ms across 23
segments. Throughput fell from 304 to 124 req/s at C=1, and from 1,310 to 453
req/s at C=10. This is a short single-run diagnostic (25 requests and 3 warm-ups
per concurrency cell), not a release benchmark.

Before the fix, the multi-segment path constructed a corpus-wide set of
matching document IDs with `doc_ids_matching_filters`, then also built
per-segment filter bitmaps. The routed executor used the ID set to test segment
eligibility and intersected it into each selected segment's bitmap. When
semantic supersession does not require an ID allow-list, this duplicated
filter work. The fix now uses each segment's bitmap for eligibility and local
filtering, materializing IDs only when semantic visibility requires them.

After the fix, filter preparation measured 0.046 ms median across 23 segments,
down from 2.959 ms in the earlier short profile. A three-run, 100-request
benchmark then measured 410.72 req/s at C=1 and 1,041.78 req/s at C=10 for 23
segments; its one-segment control measured 308.09 and 1,729.84 req/s. The
multi-segment C=10 result remains lower because it executes five routed segment
queries. The earlier and follow-up runs used different request counts, so
compare their throughput only directionally. Both are working-tree diagnostics,
not release benchmarks. The result is in
[`throughput-routed-multisegment-filter-fix-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-multisegment-filter-fix-2026-10-04.json);
the earlier baseline profile is in
[`throughput-routed-multisegment-profile-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-multisegment-profile-2026-10-04.json).

The standalone HTTP benchmark does not initialize provider MCP watchers. Query
telemetry is recorded in memory on this request path; provider MCP telemetry
continues to use the persisted project ledger. All measurements are local
loopback results, not an internet-facing SLA; they exclude network distance,
TLS termination, and client-side processing. Benchmark scripts, workload
definitions, and artifacts are in
[`comparison/README.md`](https://github.com/RooAGI/Membrick/blob/main/comparison/README.md).

A warmed Instruments Time Profiler capture of the fixed 23-segment route ran
under C=10 load for 17 seconds (20,013 requests, 1,177 req/s, p50 8.64 ms,
p95 13.08 ms). Resolved query frames were concentrated in
`MemoryIndex::query_with_lexical_hits_timed` and its temporal-context caller.
Self samples prominently included allocator operations, hashing, stable sort,
and memory copy/compare functions. This points the next investigation toward
shard-local candidate scoring and ranking. Only 32.5% of sample rows had
resolved symbols, so the profile is directional and its raw sample counts
should not be read as CPU percentages. See
[`throughput-routed-multisegment-time-profile-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-multisegment-time-profile-2026-10-04.json).

The first ranking optimization replaces full candidate sorts with partial
selection of the top 100 candidates for reranking and top 200 for final group
building, using the same deterministic comparator. In a paired three-run
23-segment diagnostic, C=1 throughput moved from 408 to 426 req/s and C=10
from 1,024 to 1,054 req/s. Median per-shard candidate-rank time moved from
0.075 ms to 0.017 ms. This is a modest throughput gain; ranking was a small
part of total query time, so further work should target candidate scoring and
accumulation. Full results are in
[`throughput-routed-partial-ranking-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-partial-ranking-2026-10-04.json).

A single-segment profile on the same 23,366-record corpus measured 356 req/s
at C=1 and 1,916 req/s at C=10. The index query reported 2,404 candidates
median, with metadata scoring at 0.416 ms, compared with 0.032 ms for ranking.
The metadata loop iterates each candidate to score topic, document type, and
claim overlap. I tried iterating the candidate map mutably to remove the
temporary candidate-ID vector and redundant map lookup. The metadata loop
median fell to 0.391 ms, but three-run throughput results were mixed: C=1
moved from 356 to 360 req/s, while C=10 moved from 1,916 to 1,773 req/s.
That is not a demonstrated end-to-end gain. The
`candidate_accumulation_ms` timing covers the same loop as `metadata_ms`, so
those values overlap and must not be added. See
[`throughput-single-segment-internal-profile-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-single-segment-internal-profile-2026-10-04.json).

A follow-up sampled one candidate in every 64 to separate candidate resolution
from topic, document-type, and claim scoring. Candidate resolution averaged
124 ns per sampled candidate, topic scoring 48 ns, document-type scoring 20 ns,
and claim scoring 14 ns. This points to the two candidate-resolution map
lookups as the largest of these measured substages, with topic scoring next.
These are directional sample timings, not CPU percentages; instrumentation
adds overhead, so per-stage estimates do not sum to the metadata-loop timing.
The profile run measured 362 req/s at C=1 and 1,896 req/s at C=10, but those
throughput figures include sampling overhead. The detailed measurements are in
the profile artifact above.

The sampled substage profiler has since been removed from the query loop. The
candidate-ID vector and `candidates.entry(doc_u32).or_default()` lookup are
restored. The historical benchmark used query timing instrumentation when
recording the 1,916 req/s run. Across three runs, the median was
374 req/s at C=1 and 1,922 req/s at C=10. C=10 ranged from 1,765 to 2,115
req/s, so the rerun is consistent with 1,916 within benchmark variation. The
earlier 371/1,850 run had timing unset and is a separate uninstrumented result.
The runner sets `MEMBRICK_DISABLE_QUERY_CACHE`, but current source does not read
it; effective cache behavior is the default, and the earlier artifact's
"disabled" cache label cannot be verified from current code. Results are in
[`throughput-single-segment-restored-profile-rerun-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-single-segment-restored-profile-rerun-2026-10-04.json)
and the uninstrumented run is recorded in
[`throughput-single-segment-revert-rerun-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-single-segment-revert-rerun-2026-10-04.json).

#### Routed throughput and shared Rayon pool

A later matched five-run workload compared a one-segment corpus with the same
records in 23 session segments, routing to five. With 1,000 measured requests
and 250 warm-ups per concurrency cell, C=10 median throughput was 2,477.54
req/s for one segment and 1,274.95 req/s for five routed segments. The route
scorer median was only 0.066 ms in a separate timed profile; selected segment
execution was 6.003 ms. Thus route scoring is not the source of the gap.

The Rayon pool is shared and bounded by worker count. Concurrent HTTP requests
enqueue segment tasks into that pool; they do not each create a new pool. A
fan-out sweep showed lower C=10 throughput when limiting each request to one
segment (1,011 req/s) or two (1,061 req/s), compared with the current cap of
eight (1,275 req/s). Keep pool sizing tied to CPU capacity, rather than HTTP
concurrency. Searching five indexes per request still incurs more total query
work than searching one, even when the segment searches run in parallel.

The route-width sweep improved throughput as width decreased, while retrieval
quality also decreased on a 100-question LongMemEval-S subset. Keep the route
width at five pending a larger quality run. A useful next experiment is to
start with two segments and expand toward five when results provide weak
evidence. Full benchmark tables and artifacts are in the
[throughput comparison](#routed-segment-throughput-and-rayon-investigation-2026-10-04).

The separate stage timer supersedes older labels: `filter_ms` describes
document filtering, not route scoring, and `default_segment_execution_ms`
included coordinator setup. See the
[`throughput-routed-query-stage-profile-2026-10-04.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-routed-query-stage-profile-2026-10-04.json)
for the definitions and full measurements.

#### Mixed read/write load

The runner seeds 23,366 records for `bench-user`, then searches that populated
user while another user writes. The earlier October 4 artifact searched an
empty user scope, so its 6,053 req/s control is not a corpus-search measurement.
The updated runner records empty responses and includes final flush time in
published write throughput. See [the corrected measurements](#staged-write-flow-2026-10-05).

#### Write-only throughput

A separate diagnostic isolated the optimized write path: one sequential writer,
no concurrent searches, a release server using Tantivy 0.25.0, and a fresh
23,366-record index per batch size. On an Apple M5 Pro, median record throughput
was 3.42 records/s with one add per request, 13.76 with batches of eight, 26.58
with batches of 32, and 94.20 with batches of 128. The largest batch delivered
about 27.5 times the single-add record rate. Median request latency ranged from
294 ms to 1,341 ms as batch size increased. All writes succeeded and each
repetition's final record was searchable. Treat these as working-tree
diagnostics, not release capacity claims. See the [full results and setup](#write-only-diagnostic-2026-10-05)
and [raw report](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-only-2026-10-05.json).

A follow-up profile attributed about 44% of sampled write-path CPU time to full
semantic snapshot persistence and about 35% to segment and routing-summary
refresh. Compact JSON serialization and append-only receipt persistence kept
the documented lifecycle sidecar intact. In a three-repetition rerun, single
adds measured 3.91 records/s (p50 256 ms), up from 3.42 records/s (p50 294 ms).
Batches of 128 measured 94.03 records/s (p50 1,347 ms), effectively unchanged
from 94.20 records/s (p50 1,341 ms). These remain working-tree diagnostics.
Details and raw reports are in the
[write-path profile](#write-path-optimization-profile-2026-10-05).

At the smaller 5,000-record scale, the same test measured 2.06 ms p50 / 2.38
ms p90 at concurrency 1 and 3.79 ms p50 / 5.21 ms p90 at concurrency 10.
The current read path uses independently published immutable snapshots;
mutation work is serialized through the mutable owner and only the final snapshot swap
briefly needs the reader-facing write lock.

An initial 8-second staged-write check completed 42.53 records/s for single
adds and 259.98 records/s for batches of 128, including final flush time. This
short run has since been superseded by longer runs and later writer changes.
See [HTTP server benchmarks](http-server-benchmarks.md) for the latest
`/search`, `/add`, `/add/batch`, and mixed-load measurements.

A 65-second, three-repetition run using the default refresh schedule measured
49.12 records/s for single adds and 304.13 records/s for batches of 128,
including final flush time. This was an earlier writer revision; subsequent
measurements and optimizations are listed in the
[HTTP server benchmark page](http-server-benchmarks.md).

## Tantivy upgrade throughput verification

The paired 0.25.0 versus 0.26.2 check uses 23,366 records, five sessions, five
repetitions and 1,000 requests per cell. Single-index C=10 medians are
2,246.69 → 2,769.53 req/s; routed medians are 888.86 → 901.29 req/s.
See [Tantivy upgrade verification](releases/tantivy-0.26.2-verification.md)
for the full protocol, compatibility qualifications and raw artifact locations.
