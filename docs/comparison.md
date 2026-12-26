# Comparison

This comparison asks a specific question: how does Membrick's retrieval layer
perform against another reproducible, retrieval-oriented memory system? It does
not claim that every memory product or agent runtime can be reduced to one
Recall@K score.

The complete scripts and machine-readable artifacts live in the repository's
[`comparison/`](https://github.com/RooAGI/Membrick/tree/main/comparison)
directory.

For a dedicated breakdown of the current `POST /search`, `POST /add`,
`POST /add/batch`, and mixed read/write server measurements, see
[HTTP server benchmarks](http-server-benchmarks.md).

## HTTP throughput at a glance (2026-10-05)

These are three different workloads and their rates are not interchangeable.
Read throughput counts completed `POST /search` requests against a seeded
corpus. Write acknowledgement throughput counts records accepted by the durable
staging journal. Completed write throughput includes the final flush, so it
accounts for accepted work that became searchable before the run ended.

| Workload | Endpoint and load | Observed median rate | What the rate means |
|---|---|---:|---|
| Read only | `POST /search`, C=10, 23,366 seeded records | 2,246.69 searches/s | Five-run Tantivy 0.25.0 single-index measurement; no concurrent writes. |
| Single-record write | `POST /add`, one writer | 222.52 accepted records/s; 212.36 completed records/s | Latest direct-endpoint run: three 65-second repetitions, no 429 responses. Ack p50/p95/p99: 3.996/4.336/6.964 ms. |
| Batched write | `POST /add/batch`, 128 records per call | 2,528.46 accepted records/s; 1,977.12 completed records/s | Latest default-schedule batch run: three 65-second repetitions; 19.75 successful calls/s. It rejected about 25,500–26,700 requests per run, so the accepted rate is a burst result, not sustainable capacity. |
| Sparse mixed load | Ten search workers and one `/add` per second | 1,248.69 searches/s during writes; 1,209.01 without writes | Latest concentrated-write run; three paired repetitions, 65 writes per run, no 429s, and final writes searchable. |

The read-only, single-write, batch-write, and mixed-load figures are different
workloads and should not be compared as if they ran together. The batch rate is
not sustainable because admission rejected excess requests. Raw artifacts:
[read layout/version run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-tantivy-upgrade-2026-10-04.json),
[direct `/add` run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-add-endpoint-2026-10-05.json),
[128-record default-schedule run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-temporal-incremental-2026-10-05.json),
and [concentrated sparse mixed-load run](https://github.com/RooAGI/Membrick/blob/main/comparison/results/throughput-write-publication-mixed-concentrated-2026-10-05.json).

## System selection and scope

We select comparison systems using four requirements:

1. The project must be available for local, reproducible evaluation.
2. It must expose a retrieval layer that returns ranked memory records.
3. It must run against the same dataset, query set, and scoring formulas.
4. The result must not depend on a hosted-only service or undisclosed model
   configuration.

This scope compares retrieval layers. Full agent runtimes should instead be
compared with end-to-end tasks that measure answer accuracy, memory decisions,
token use, and latency.

| System | Role | Direct retrieval without a model? | Model required? | Embeddings required? | In this comparison? |
|---|---|---:|---:|---:|---:|
| Membrick | File-based retrieval and memory layer | Yes | No | No | Yes |
| AgentMemory | Retrieval-oriented memory layer | Yes, in BM25 mode | No | No, in BM25 mode | Yes |
| Mem0 | Model-assisted memory layer | No, for its standard semantic pipeline | Yes | Yes | No |
| LangMem | Memory toolkit for LangGraph | No | Yes | Yes | No |
| Letta | Stateful agent runtime with self-managed memory | No; evaluate end to end | Yes | Yes | No |

“Yes” and “No” describe the standard configuration used for a fair semantic
memory comparison. A project may provide additional backends, but those must
be documented and tested separately rather than mixed into this result.

## Selected comparator: AgentMemory

AgentMemory is the selected comparator because it meets the retrieval-layer
requirements without requiring a model or embedding provider in its BM25 mode.
Both systems can therefore be evaluated on the same 500-question
LongMemEval-S set using the same any-hit Recall@K, MRR, and NDCG@10 scorer.

The comparison uses AgentMemory's local `POST /agentmemory/smart-search`
endpoint and its BM25 result artifact. Membrick uses local `POST /search` with
the same query set and top-k cutoffs (5, 10, and 20). Hosted Mem0 results and
agent-runtime results are intentionally excluded because they answer a
different evaluation question.

## Detailed comparison

### Retrieval quality

The shared retrieval track contains 500 LongMemEval-S questions. The table
reports **any-hit recall**: the percentage of questions where at least one
correct answer session appears in the top K results.

| System | Any-hit Recall@5 | Any-hit Recall@10 | Any-hit Recall@20 | MRR | NDCG@10 |
|---|---:|---:|---:|---:|---:|
| Membrick 0.13.0 | 97.8% | 99.2% | 99.8% | 92.5% | 92.1% |
| AgentMemory, September 2026 | 87.0% | 94.8% | 98.4% | 71.6% | 73.0% |

Membrick uses the server's default search. The AgentMemory row is our run of its
BM25 mode from September 2026, scored with the same script. We have not rerun it
since. For the newer results AgentMemory publishes itself, see
[Compared with other systems](benchmark-results.md#compared-with-other-systems).

Follow [Reproduce the published retrieval result](benchmark.md#reproduce-the-published-retrieval-result)
to run and score Membrick again. The September comparison, with the Membrick
version of that time, is in `comparison/results/retrieval-longmemeval-500.json`.

### Reproduce the comparison

See [`comparison/README.md`](https://github.com/RooAGI/Membrick/blob/main/comparison/README.md)
for setup, corpus seeding, AgentMemory instructions, and all caveats. To run
the Membrick HTTP client after starting the server:

```bash
python3 comparison/http_latency.py \
  --url http://127.0.0.1:8080/search \
  --payload '{"query":"deployment configuration system decision","user_id":"bench-user","top_k":20}'
```

For the layout throughput run, use `uv` with a repository-local temporary
directory on macOS. This avoids `/tmp` resolving through a symlink, which the
server rejects for safety:

```bash
mkdir -p .benchmark-tmp
TMPDIR="$PWD/.benchmark-tmp" uv run python comparison/throughput.py \
  --mode single --no-cache
```

Repeat with `--mode global` and `--mode segment` for the complete comparison.

Earlier server speed runs, including the ones against AgentMemory, are in
[Server speed history](throughput-history.md).
