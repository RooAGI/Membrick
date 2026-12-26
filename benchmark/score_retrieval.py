#!/usr/bin/env python3
"""Score ranked session IDs with one shared LongMemEval metric implementation.

System evaluators should only produce per-question ranked_session_ids. This
script owns the labels, cutoff handling, and metric formulas for comparisons.

With --published, it also compares Membrick question by question with a report
from comparison/results/, and fails when any question scores differently.
"""
import argparse
import json
import math
from pathlib import Path


def dcg(rels):
    return sum((1.0 if rel else 0.0) / math.log2(i + 2) for i, rel in enumerate(rels))


def score(ranked, gold):
    gold = set(gold)
    out = {}
    for k in (5, 10):
        out[f"recall_any_at_{k}"] = float(bool(set(ranked[:k]) & gold))
    out["recall_any_at_20"] = float(bool(set(ranked[:20]) & gold))
    out["recall_all_at_5"] = float(gold <= set(ranked[:5]))
    first = next((i + 1 for i, sid in enumerate(ranked) if sid in gold), None)
    out["mrr"] = 1.0 / first if first else 0.0
    rels = [sid in gold for sid in ranked[:10]]
    ideal = [True] * min(10, len(gold))
    out["ndcg_at_10"] = dcg(rels) / dcg(ideal) if ideal else 0.0
    return out


def mean(values, metric):
    return sum(x[metric] for x in values) / len(values)


def different_from_published(scores, path):
    """Question IDs whose published hits, strict result or first rank differ."""
    published = {
        row["question_id"]: row
        for run in json.loads(Path(path).read_text())["runs"]
        if run["mode"] == "all-segments"
        for row in run["per_query"]
    }
    return [
        qid
        for qid, ours in scores.items()
        if (theirs := published.get(qid)) is None
        or any(ours[f"recall_any_at_{k}"] != theirs["hit_at"][str(k)] for k in (5, 10, 20))
        or (ours["recall_all_at_5"] == 1) != (theirs["recall_at_5"] == 1)
        or round(ours["mrr"], 4) != theirs["mrr"]
    ]


def main():
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--dataset", required=True)
    ap.add_argument("--membrick", "--lintai", dest="membrick", required=True)
    ap.add_argument("--agentmemory", help="AgentMemory report to score as well")
    ap.add_argument("--published", help="published Membrick report to compare with")
    args = ap.parse_args()
    dataset = {x["question_id"]: x for x in json.loads(Path(args.dataset).read_text())}
    reports = {"Membrick": json.loads(Path(args.membrick).read_text())["per_query"]}
    if args.agentmemory:
        reports["AgentMemory"] = json.loads(Path(args.agentmemory).read_text())["per_question"]
    scores = {}
    for name, rows in reports.items():
        scores[name] = {}
        for row in rows:
            qid = row.get("id", row.get("question_id"))
            ranked = row.get("retrieved_session_ids", [])
            scores[name][qid] = score(ranked, dataset[qid]["answer_session_ids"])
        values = list(scores[name].values())
        # LongMemEval marks questions without an answer with "_abs".
        answered = [x for qid, x in scores[name].items() if not qid.endswith("_abs")]
        print(name, json.dumps({
            "questions": len(values),
            "recall_any_at_5": mean(values, "recall_any_at_5"),
            "recall_any_at_10": mean(values, "recall_any_at_10"),
            "recall_any_at_20": mean(values, "recall_any_at_20"),
            "mrr": mean(values, "mrr"),
            "ndcg_at_10": mean(values, "ndcg_at_10"),
            "questions_with_answer": len(answered),
            "recall_all_at_5_with_answer": mean(answered, "recall_all_at_5"),
        }, sort_keys=True))
    if args.published:
        missing = dataset.keys() - scores["Membrick"].keys()
        if missing:
            raise SystemExit(f"{len(missing)} questions of the dataset have no result")
        different = different_from_published(scores["Membrick"], args.published)
        if different:
            raise SystemExit(f"{len(different)} questions score differently from the published "
                             f"report: {', '.join(different[:20])}")
        print(f"All {len(scores['Membrick'])} questions score as published.")


if __name__ == "__main__":
    main()
