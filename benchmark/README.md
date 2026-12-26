# Benchmark Suite

This directory holds the retrieval benchmarks for `membrick`, including
haystack-style corpora, LongMemEval-S runs, and agent integration performance
scaffolds.

For the reproducible Membrick versus AgentMemory service comparison, including
latency scripts, seeders, recorded JSON results, and methodology, see
[`comparison/`](../comparison/).

## Strong evaluation (pillars 1–4)

The full evaluation protocol — retrieval quality, efficiency/cost, write-path
scaling, and LLM-judged answer quality — lives in
[`strong_eval/`](strong_eval/). Five independent runs per pillar, mean ± std
dev, with pinned dataset SHA, code commit, and hardware. Start there for any
published claim.

## Conversation Recency Benchmark

Run the controlled end-to-end freshness evaluation with:

```bash
cargo run --release --bin recency_benchmark
```

The benchmark creates identical fresh (0–30 days), warm (31–90 days), and
cold (91+ days) conversation memories for five topics. It reports whether the
fresh memory is ranked first or within the top three, its mean rank, the
recency score contribution, and the freshness distribution of top-1 results.
This is intended as a deterministic regression check for ranking behavior and
does not require external datasets or model downloads.

To evaluate the real persisted Membrick project memory corpus instead:

```bash
cargo run --bin project_memory_recency_benchmark -- \
  --semantic-dir .membrick/memory/semantic
```

This reports the corpus freshness distribution and the freshness distribution
of the top-1 and top-5 results for representative project-memory queries. The
real corpus has no gold answer labels, so this measures freshness behavior and
does not claim semantic answer accuracy.

The pipeline also includes a regression case for Markdown-like project guidance
whose wording changes between revisions. It asks a natural-language ownership
question and verifies that newer guidance outranks older, still-relevant wording
while retaining the temporal score signal. This guards the current-state use case
independently of the LongMemEval conversation benchmark.

Benchmark subdirectories:

- `claude_code/`: Claude Code A/B scenarios and parser scaffold
- `codex_code/`: Codex A/B scenarios and parser scaffold

## Corpus-scale benchmark

Measure how build and retrieval behavior changes as the indexed corpus grows:

```bash
cargo run --release --bin corpus_scale_benchmark -- \
  --longmemeval benchmark/data/longmemeval_s_raw.json \
  --sizes 1000,5000,10000,25000 --queries 100
```

The output is CSV with unique session count, eligible labeled queries, index
build time, p50/p95 query latency, and top-k any-hit recall. Queries use the
dataset's candidate-session IDs as a filter against the global index, matching
the scoped retrieval contract while measuring a single large index. A query is eligible
only when all of its labeled answer sessions are present in the corpus slice;
this avoids penalizing smaller slices for missing gold records. This is a global
corpus stress test, not the question-scoped retrieval benchmark reported above,
and it does not claim production capacity. Rerun it on the target machine when
comparing hardware or revisions.

## Benchmark results

The current numbers are in [`docs/benchmark-results.md`](../docs/benchmark-results.md).
Earlier runs are in [`docs/benchmark-history.md`](../docs/benchmark-history.md) and
[`docs/throughput-history.md`](../docs/throughput-history.md).

## Dataset format

Provide a JSON file with this shape:

```json
{
  "documents": [
    {
      "doc_id": "doc-1",
      "source": "docs/alpha.md",
      "content": "# Title\nDocument text...",
      "concept": "optional-concept",
      "headings": ["Title"],
      "links": ["docs/beta.md"],
      "timestamp": "2026-04-25T00:00:00Z",
      "author_agent": "optional"
    }
  ],
  "queries": [
    {
      "id": "q-1",
      "query": "what does alpha say",
      "relevant_doc_ids": ["doc-1"],
      "relevant_chunk_ids": []
    }
  ]
}
```

Notes:
- `relevant_doc_ids` and `relevant_chunk_ids` are both optional arrays.
- If only `relevant_chunk_ids` are provided, the benchmark resolves them to `doc_id` via indexed chunk metadata.

## Haystack Run

```bash
cargo run --bin haystack_benchmark -- \
  --dataset benchmark/sample_dataset.json \
  --k 1 --k 3 --k 5 --k 10 \
  --out benchmark/results.json
```

To run the academic LongMemEval-S corpus directly and index each session as turn-level chunks, use the raw Hugging Face copy:

```bash
cargo run --bin haystack_benchmark -- \
  --longmemeval benchmark/data/longmemeval_s_raw.json \
  --limit 20 \
  --k 5 --k 10 --k 20 \
  --out benchmark/results.json
```

To download that file from Hugging Face and verify it, run `python3 benchmark/download_longmemeval_raw.py --dataset longmemeval-original`. Without `--dataset`, the script downloads the cleaned file that replaced it to `benchmark/data/longmemeval_s_cleaned.json`.

If you want question-scoped haystack retrieval, where each query only searches the sessions attached to that question:

```bash
cargo run --release --bin haystack_scoped_benchmark -- \
  --longmemeval benchmark/data/longmemeval_s_raw.json \
  --k 5 --k 10 --k 20 \
  --out benchmark/data/membrick_longmemeval_scoped_results.json
```

Scoped LongMemEval reporting includes both `recall@k` and `recall_any@k`. The any-hit metric matches the interpretation used by the current LongMemEval-S release notes and README.

To reproduce the published headline for LongMemEval-S and LoCoMo, follow the
steps in [`docs/benchmark.md`](../docs/benchmark.md#reproduce-the-published-retrieval-result).
They use the server's default search, not the single index above.

To compare with AgentMemory, use the three cutoffs above and score both
per-question outputs with the shared evaluator:

```bash
python3 benchmark/score_retrieval.py \
  --dataset benchmark/data/longmemeval_s_raw.json \
  --membrick benchmark/data/membrick_longmemeval_scoped_results.json \
  --agentmemory /path/to/agentmemory/benchmark/data/longmemeval_results_bm25.json
```

The comparison repository records the exact Membrick and AgentMemory artifacts
and reports the resulting any-hit Recall@5/10/20, MRR, and NDCG@10. Do not
compare a run that only requested top-10 with the top-20 headline.

For a full 500-question segmented comparison, use the separate segmented
benchmark. It evaluates segmented variants alongside a same-harness global
single-index control:

```bash
cargo run --release --features experimental --bin segment_scoped_benchmark -- \
  --longmemeval benchmark/data/longmemeval_s_raw.json \
  --segment-compare \
  --segment-top-n 5 \
  --adaptive-segment-max-n 12 \
  --segment-router coverage-local \
  --ner-provider heuristic \
  --k 1 --k 3 --k 5 --k 10 --k 20 \
  --out comparison/results/segment-longmemeval-500-2026-10-04.json.gz
```

The segmented benchmark reports experimental segment variants,
segment-specific enrichment diagnostics, and router-miss failure analysis.

## Report Metrics

- `recall_at_k`: average recall at each configured K.
- `recall_any_at_k`: 1.0 when any gold session is in the top K, otherwise 0.0.
- `mrr`: mean reciprocal rank.
- `ndcg_at_10`: normalized DCG at 10.

The output JSON includes both aggregate metrics and per-query details.
