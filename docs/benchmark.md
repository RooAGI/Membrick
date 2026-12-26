# Benchmark overview

This page is the web version of the repository's benchmark README. It covers
the standalone retrieval, corpus-scale, and LongMemEval benchmark commands.

For the full fair AgentMemory comparison, see the [Comparison](comparison.md)
page.

For explanations of routing, adaptive retrieval, intent retrieval, and fusion,
see [LongMemEval segmented retrieval strategies](longmemeval-strategies.md).

## Reproduce the published retrieval result

You need Rust and Python 3.9 or later. There are no API keys, embeddings or LLM.
Run everything from the repository root.

1. Download the two public datasets. Both are pinned to one revision and checked
   by SHA-256. LoCoMo is converted to the LongMemEval format, with the dataset's
   image captions and image search words kept as text.

    ```bash
    python3 benchmark/download_longmemeval_raw.py --dataset longmemeval-original
    python3 benchmark/download_longmemeval_raw.py --dataset locomo
    ```

2. Run every question with the server's default search:

    ```bash
    cargo run --release --locked --bin haystack_scoped_benchmark -- \
      --longmemeval benchmark/data/longmemeval_s_raw.json \
      --k 5 --k 10 --k 20 --ner-provider heuristic \
      --index-mode segmented --segment-router coverage-local \
      --segment-top-n 5 --fuse-global \
      --out benchmark/data/membrick_longmemeval_scoped_results.json

    cargo run --release --locked --bin haystack_scoped_benchmark -- \
      --longmemeval benchmark/data/locomo.json \
      --k 5 --k 10 --k 20 --ner-provider heuristic \
      --index-mode segmented --segment-router coverage-local \
      --segment-top-n 5 --fuse-global \
      --out benchmark/data/membrick_locomo_scoped_results.json
    ```

3. Score the results and compare every question with the published report. The
   command fails if any question scores differently:

    ```bash
    python3 benchmark/score_retrieval.py \
      --dataset benchmark/data/longmemeval_s_raw.json \
      --membrick benchmark/data/membrick_longmemeval_scoped_results.json \
      --published comparison/results/session-recall-locomo-longmemeval-2026-12-25.json

    python3 benchmark/score_retrieval.py \
      --dataset benchmark/data/locomo.json \
      --membrick benchmark/data/membrick_locomo_scoped_results.json \
      --published comparison/results/session-recall-locomo-longmemeval-2026-12-25.json
    ```

The published result uses the original LongMemEval-S file. Its authors have since
replaced it with a cleaned file, which can score differently. To try that one, use
`--dataset longmemeval-cleaned`, which writes
`benchmark/data/longmemeval_s_cleaned.json`.

The `--ner-provider` flag selects the Tier1 NER backend (`heuristic` or `spacy`,
default `spacy`). The published numbers use the heuristic release backend.

After reviewing a new session recall report, refresh the README, website and
release notes headline with:

```bash
python3 scripts/update_benchmark_results.py comparison/results/<report>.json
```

The updater changes only the marked current-result sections in `README.md`,
`docs/index.md`, this page, and `docs/benchmark-results.md`. It leaves dated
historical and comparison-track results unchanged.

Structured-fact retrieval is enabled by default, matching production. Use
`--no-structured-fact-retrieval` for a lexical-only baseline. The positive
`--structured-fact-retrieval` flag remains available to make that setting
explicit in scripts.

To compare against AgentMemory with the identical evaluator:

```bash
python3 benchmark/score_retrieval.py \
  --dataset benchmark/data/longmemeval_s_raw.json \
  --membrick benchmark/data/membrick_longmemeval_scoped_results.json \
  --agentmemory /path/to/agentmemory/benchmark/data/longmemeval_results_bm25.json
```

The complete source README, scripts, and recorded JSON artifacts remain in the
repository's [`benchmark/`](https://github.com/RooAGI/Membrick/tree/main/benchmark)
and [`comparison/`](https://github.com/RooAGI/Membrick/tree/main/comparison)
directories.

## Our verified results

Each question searches only its own sessions, with the heuristic backend and no
embeddings.

The table below is the current headline, also shown in the README, on the
homepage and in the release notes. It uses the server's default search. Earlier
runs are in [Search quality history](benchmark-history.md) and
[Server speed history](throughput-history.md).

**Any-hit Recall@K** is the percentage of questions where at least one
correct answer session appears in the top *K* results. **Fractional Recall@K**
is the average fraction of all correct answer sessions recovered in the top
*K* results. Any-hit measures whether the search found usable evidence;
fractional recall measures how much of the relevant evidence it found.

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
