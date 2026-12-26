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

## Server speed at a glance

Membrick 0.14.0 with 23,366 records, measured on 2026-12-26. These are separate
workloads, so the rates cannot be added up or compared with each other.

| Workload | Median rate |
|---|---:|
| `POST /search`, 10 clients | 417.40 searches/s |
| `POST /add`, one memory per request | 132.45 memories/s |
| `POST /add/batch`, 128 memories per request | 2,735.26 memories/s, a short-term peak |
| `POST /search`, 10 clients, while one memory per second is added | 378.74 searches/s |

## Retrieval quality

LongMemEval-S questions that have an answer (470), both without embeddings or an
LLM. AgentMemory's numbers are the ones it published in October 2026.

| System | At least one needed session in the top 5 | Every needed session in the top 5 |
|---|---:|---:|
| Membrick 0.13.0 | **98.3%** | **89.4%** |
| [AgentMemory](https://github.com/rohitg00/agentmemory/blob/main/docs/benchmarks/2026-10-28-retrieval-evaluation.md), BM25 component | 96.2% | 84.7% |

Each project measured itself. More systems are in
[Compared with other systems](benchmark-results.md#compared-with-other-systems).
To run and score Membrick yourself, follow
[Reproduce the published retrieval result](benchmark.md#reproduce-the-published-retrieval-result).

## Reproduce the comparison

See [`comparison/README.md`](https://github.com/RooAGI/Membrick/blob/main/comparison/README.md)
for setup, corpus seeding, AgentMemory instructions, and all caveats. To run
the Membrick HTTP client after starting the server:

```bash
python3 comparison/http_latency.py \
  --url http://127.0.0.1:8080/search \
  --payload '{"query":"deployment configuration system decision","user_id":"bench-user","top_k":20}'
```

To measure search throughput, use a repository-local temporary directory. On
macOS, `/tmp` can resolve through a symlink, which the server rejects for safety:

```bash
mkdir -p .benchmark-tmp
TMPDIR="$PWD/.benchmark-tmp" uv run --no-project python comparison/throughput_harness.py \
  --requests 1000 --warmup-requests 100
```

Earlier server speed runs, including the ones against AgentMemory, are in
[Server speed history](throughput-history.md).
