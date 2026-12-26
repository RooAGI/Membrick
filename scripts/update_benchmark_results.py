#!/usr/bin/env python3
"""Write the current benchmark headline everywhere it is published.

Usage:
  python3 scripts/update_benchmark_results.py comparison/results/session-recall-<date>.json
  python3 scripts/update_benchmark_results.py --check comparison/results/session-recall-<date>.json

The README, the website, and the release notes of the version in Cargo.toml all
get the same numbers, calculated from the per-question results in the report.
Only generated sections are replaced; dated historical runs and other benchmark
tracks remain unchanged. With --check nothing is written, and the command fails
when a page does not match the report.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
START = "<!-- BEGIN GENERATED BENCHMARK HEADLINE -->"
END = "<!-- END GENERATED BENCHMARK HEADLINE -->"
HOMEPAGE = "docs/index.md"
TARGETS = (
    "README.md",
    HOMEPAGE,
    "docs/benchmark.md",
    "docs/benchmark-results.md",
)
# The published LoCoMo result covers both halves of its conversations.
DATASETS = (("LongMemEval-S", "longmemeval", 500), ("LoCoMo", "locomo", 1536))
CUTOFFS = (5, 10, 20)
# The headline says no other published score without embeddings or an LLM is
# higher. Look again, and update the comparison table, before changing the date.
CLAIM_CHECKED = "December 2026"
COMPARISON = (
    "https://github.com/RooAGI/Membrick/blob/main/docs/benchmark-results.md"
    "#compared-with-other-systems"
)
# Uteke's own number for the strict measure, from the same comparison table.
UTEKE_STRICT = 87.9


def replace_generated_block(text: str, body: str, path: str) -> str:
    if text.count(START) != 1 or text.count(END) != 1:
        raise ValueError(f"{path} must contain exactly one generated-results marker pair")
    start = text.index(START) + len(START)
    end = text.index(END)
    if start > end:
        raise ValueError(f"generated-results markers are reversed in {path}")
    return text[:start] + "\n" + body.rstrip() + "\n" + text[end:]


def current_release_notes() -> str:
    version = re.search(r'^version = "([^"]+)"$', (ROOT / "Cargo.toml").read_text(), re.MULTILINE)
    if version is None:
        raise ValueError("could not read the current version from Cargo.toml")
    return f"docs/releases/{version.group(1)}.md"


def summarize(report: dict, prefix: str, expected: int) -> dict[str, str]:
    """Any-hit recall at each cutoff, and MRR, over every question."""
    questions = [
        question
        for run in report["runs"]
        if run["dataset"].startswith(prefix) and run["mode"] == "all-segments"
        for question in run["per_query"]
    ]
    if len({question["question_id"] for question in questions}) != expected or len(questions) != expected:
        raise ValueError(f"report must cover exactly {expected} {prefix} questions; found {len(questions)}")
    result = {
        f"@{cutoff}": sum(bool(q["hit_at"][str(cutoff)]) for q in questions)
        for cutoff in CUTOFFS
    }
    result["MRR"] = sum(q["mrr"] for q in questions)
    return {name: f"{100 * total / expected:.1f}%" for name, total in result.items()}


def strict_sentence(report: dict) -> str:
    """How often every needed session is in the top 5, over questions with an answer."""
    questions = [
        question
        for run in report["runs"]
        if run["dataset"].startswith("longmemeval") and run["mode"] == "all-segments"
        for question in run["per_query"]
        if not question["question_id"].endswith("_abs")
    ]
    if len(questions) != 470:
        raise ValueError(f"expected 470 LongMemEval-S questions with an answer; found {len(questions)}")
    strict = 100 * sum(q["recall_at_5"] == 1 for q in questions) / len(questions)
    if round(strict, 1) <= UTEKE_STRICT:
        raise ValueError(f"strict recall {strict:.1f}% is no longer ahead of Uteke; reword the headline")
    return (
        f"It also finds every needed session in the top 5 for {strict:.1f}% of the 470 questions\n"
        f"that have an answer, ahead of the {UTEKE_STRICT}% Uteke gets with embeddings."
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", help="session recall JSON report")
    parser.add_argument("--check", action="store_true", help="fail if a page does not match the report")
    args = parser.parse_args()

    report_path = (ROOT / args.report).resolve()
    if not report_path.is_relative_to(ROOT):
        parser.error("report must be stored inside this repository")
    report = json.loads(report_path.read_text())
    if report.get("backend") != "heuristic":
        parser.error("headline updater requires the heuristic backend")

    run_date = report["measured_on"]
    raw_report = f"https://github.com/RooAGI/Membrick/blob/main/{report_path.relative_to(ROOT).as_posix()}"
    rows = [(name, count, summarize(report, prefix, count)) for name, prefix, count in DATASETS]

    longmemeval, locomo = rows[0][2], rows[1][2]
    strict = strict_sentence(report)
    table = "\n".join((
        f"**{longmemeval['@5']} Recall@5 on LongMemEval-S, with no embeddings and no LLM.** This is the",
        f"highest published score we have found for search that uses neither, as of {CLAIM_CHECKED}.",
        strict,
        f"[How it compares]({COMPARISON})",
        "",
        "| Benchmark | Questions | Recall@5 | Recall@10 | Recall@20 | MRR |",
        "|---|---:|---:|---:|---:|---:|",
        *(f"| {name} | {count:,} | " + " | ".join(f"**{value}**" for value in values.values()) + " |"
          for name, count, values in rows),
        "",
        f"Measured {run_date} with the server's default search. Recall is",
        "any-hit: the share of questions where at least one right session is in the top",
        "results. It measures search, not whether an agent answers correctly.",
        f"[Per-question results]({raw_report})",
    ))

    cards = (
        ("75%", "fewer fresh input tokens · Claude Code"),
        (longmemeval["@5"], "LongMemEval-S Recall@5"),
        (longmemeval["@10"], "LongMemEval-S Recall@10"),
        (longmemeval["MRR"], "LongMemEval-S MRR"),
        (locomo["@5"], "LoCoMo Recall@5"),
        (locomo["@10"], "LoCoMo Recall@10"),
    )
    homepage = "\n".join((
        f"<p><strong>{longmemeval['@5']} Recall@5 on LongMemEval-S, with no embeddings and no LLM.</strong> The highest "
        f"published score we have found for search that uses neither, as of {CLAIM_CHECKED}. "
        + strict.replace("\n", " ")
        + ' <a href="benchmark-results/#compared-with-other-systems">How it compares</a>.</p>',
        '<section class="proof-grid proof-grid--six" aria-label="Membrick benchmark results">',
        *(f"  <div><strong>{value}</strong><span>{label}</span></div>" for value, label in cards),
        "</section>",
        f'<p class="benchmark-note">Any-hit session recall · {run_date} · '
        '<a href="benchmark-results/">Methods</a> · <a href="performance/">Agent performance</a>.</p>',
    ))

    updated: dict[str, str] = {}
    for path in (*TARGETS, current_release_notes()):
        text = (ROOT / path).read_text()
        new = replace_generated_block(text, homepage if path == HOMEPAGE else table, path)
        if new != text:
            updated[path] = new
    if args.check:
        if updated:
            raise ValueError("out of date: " + ", ".join(updated))
        print("Every published headline matches the report.")
        return 0
    for path, content in updated.items():
        (ROOT / path).write_text(content)
        print(f"Updated {path}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, KeyError, ValueError) as error:
        print(f"benchmark results update failed: {error}", file=sys.stderr)
        raise SystemExit(1)
