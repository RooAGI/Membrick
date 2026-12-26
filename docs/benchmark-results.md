# Membrick Retrieval and Corpus Benchmarks

This is Membrick's standalone benchmark track: it measures retrieval quality,
recency behavior, and corpus-scale performance without an agent client.

## Current result

These are the numbers in the README, on the website and in the release notes.
They use the server's default search. Earlier runs are in
[Search quality history](benchmark-history.md).

<!-- BEGIN GENERATED BENCHMARK HEADLINE -->
**97.8% Recall@5 on LongMemEval-S, with no embeddings and no LLM.** This is the
highest published score we have found for search that uses neither, as of December 2026.
It also finds every needed session in the top 5 for 89.4% of the 470 questions
that have an answer, ahead of the 87.9% Uteke gets with embeddings.
[How it compares](https://github.com/RooAGI/Membrick/blob/main/docs/benchmark-results.md#compared-with-other-systems)

| Benchmark | Questions | Recall@5 | Recall@10 | Recall@20 | MRR |
|---|---:|---:|---:|---:|---:|
| LongMemEval-S | 500 | **97.8%** | **99.2%** | **99.8%** | **92.5%** |
| LoCoMo | 1,536 | **92.3%** | **96.0%** | **99.4%** | **81.2%** |

Measured 2026-12-25 with the server's default search. Recall is
any-hit: the share of questions where at least one right session is in the top
results. It measures search, not whether an agent answers correctly.
[Per-question results](https://github.com/RooAGI/Membrick/blob/main/comparison/results/session-recall-locomo-longmemeval-2026-12-25.json)
<!-- END GENERATED BENCHMARK HEADLINE -->

## Compared with other systems

LongMemEval-S Recall@5, as published by each project and read in December 2026.

- **Any-hit:** at least one needed session is in the top 5. Some projects leave
  out the 30 questions that have no answer, so Membrick is scored both ways.
- **Strict:** every needed session is in the top 5. A blank means we found no
  published number.

| System | Embeddings | LLM | Any-hit, 470 questions | Any-hit, all 500 | Strict, 470 questions |
|---|---|---|---:|---:|---:|
| **Membrick 0.13.0** | **no** | **no** | **98.3%** | **97.8%** | **89.4%** |
| [open-memex](https://unpkg.com/open-memex@0.12.0/docs/retrieval-ablation-study.md) | no | no | 97.0% | | |
| [agentmemory](https://github.com/rohitg00/agentmemory/blob/main/docs/benchmarks/2026-10-28-retrieval-evaluation.md), BM25 component | no | no | 96.2% | | 84.7% |
| [Uteke](https://github.com/codecoradev/uteke), keyword search alone | no | no | | 91.4% | |
| [Uteke](https://github.com/codecoradev/uteke) | yes | no | 98.3% | 98.2% | 87.9% |
| [MemPalace](https://github.com/MemPalace/mempalace/blob/HEAD/benchmarks/BENCHMARKS.md), raw | yes | no | | 96.6% | |

MemPalace also reports 98.4% for its hybrid mode, with embeddings and no LLM, on
450 questions it did not tune on, and higher scores when an LLM reranks the
results.

- Each project measured itself. We did not run the other systems, and we may
  have missed one. Please open an issue if you know of a higher score.
- Membrick's ranking was tuned on LongMemEval-S, so its score may be a little
  generous.

## Query modes

`fuse_global_arm` controls how many segments a search ranks. It is on in
`default_production_pipeline_options()` and in the server:

- **All segments** (default): one ranking of every segment.
- **Routed only** (`--no-fuse-global`): ranks the segments the router picked.
  Faster, but a search returns results from at most five segments, so asking
  for 10 or 20 sessions finds no more than asking for five.

Any-hit session recall with the server's default search, measured on 2026-12-25:

| Dataset | @5 | @10 | @20 | MRR |
|---|---:|---:|---:|---:|
| LoCoMo, conversations 1, 3, 5, 7, 9 (786 questions) | 93.3% | 96.7% | 99.5% | 82.3% |
| LoCoMo, conversations 2, 4, 6, 8, 10 (750 questions) | 91.3% | 95.3% | 99.3% | 80.0% |
| LongMemEval-S (500 questions) | 97.8% | 99.2% | 99.8% | 92.5% |

For the same questions on v0.12.0, see
[Search quality history](benchmark-history.md#query-modes-compared-with-v0120-2026-12-25).

LoCoMo was converted to the LongMemEval input format so both datasets run
through `haystack_scoped_benchmark` and `MemoryService`. The dataset's image
captions and image search words are kept as text. Adversarial questions
and four questions without usable evidence pointers are excluded.

Per-question results are in
[`session-recall-locomo-longmemeval-2026-12-25.json`](https://github.com/RooAGI/Membrick/blob/main/comparison/results/session-recall-locomo-longmemeval-2026-12-25.json).

## Reproduce

For the current result, follow the steps in
[Reproduce the published retrieval result](benchmark.md#reproduce-the-published-retrieval-result).
They check every question against the published report.

For the corpus-scale run:

```bash
cargo run --release --bin corpus_scale_benchmark -- \
  --longmemeval benchmark/data/longmemeval_s_raw.json \
  --sizes 1000,5000,10000,25000 --queries 100
```

For the full recorded outputs and comparison methodology, see the repository
[`comparison/`](https://github.com/RooAGI/Membrick/tree/main/comparison) folder.
