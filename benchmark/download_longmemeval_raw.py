#!/usr/bin/env python3
"""Download a benchmark dataset, pinned to one revision and checked by SHA-256.

  longmemeval-cleaned   LongMemEval-S as its authors now publish it (default)
  longmemeval-original  the first LongMemEval-S file, used for the published result
  locomo                LoCoMo, converted to the LongMemEval format
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import re
import sys
import urllib.request
from pathlib import Path


# name: (download URL, SHA-256 of the download, number of questions, output file)
DATASETS = {
    "longmemeval-cleaned": (
        "https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/"
        "resolve/98d7416c24c778c2fee6e6f3006e7a073259d48f/"
        "longmemeval_s_cleaned.json?download=true",
        "d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442",
        500,
        "benchmark/data/longmemeval_s_cleaned.json",
    ),
    "longmemeval-original": (
        "https://huggingface.co/datasets/xiaowu0162/longmemeval/"
        "resolve/3449de782e9476a92bc665983e9c4bfa4c46a162/longmemeval_s?download=true",
        "08d8dad4be43ee2049a22ff5674eb86725d0ce5ff434cde2627e5e8e7e117894",
        500,
        "benchmark/data/longmemeval_s_raw.json",
    ),
    "locomo": (
        "https://raw.githubusercontent.com/snap-research/locomo/"
        "cbfbc1dba6bc53d00625212a0f22d55ffee7c1fc/data/locomo10.json",
        "79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4",
        1536,
        "benchmark/data/locomo.json",
    ),
}
LOCOMO_TYPES = {1: "multi-hop", 2: "temporal", 3: "open-domain", 4: "single-hop"}
LOCOMO_ADVERSARIAL = 5


def locomo_date(text: str) -> datetime.datetime:
    return datetime.datetime.strptime(text.replace(",", ""), "%I:%M %p on %d %B %Y")


def locomo_message(turn: dict) -> dict:
    """One line of the conversation, with the dataset's description of any image."""
    text = f"{turn['speaker']}: {turn['text']}"
    if turn.get("blip_caption"):
        text += f" [image: {turn['blip_caption'].strip()}]"
    if turn.get("query"):
        text += f" [image topic: {turn['query'].strip()}]"
    return {"role": "user", "content": text}


def convert_locomo(samples: list) -> list:
    """Each question searches its whole conversation, one document per session.

    Adversarial questions, which have no answer, and questions whose evidence
    does not name an existing session are left out.
    """
    questions = []
    for sample in samples:
        conversation, name = sample["conversation"], sample["sample_id"]
        numbers = sorted(
            int(match[1])
            for key in conversation
            if (match := re.fullmatch(r"session_(\d+)", key)) and conversation[key]
        )
        dates = [locomo_date(conversation[f"session_{n}_date_time"]) for n in numbers]
        sessions = [[locomo_message(t) for t in conversation[f"session_{n}"]] for n in numbers]
        for position, question in enumerate(sample["qa"]):
            if question["category"] == LOCOMO_ADVERSARIAL:
                continue
            needed = {
                int(number)
                for evidence in question.get("evidence", [])
                for number in re.findall(r"D:?(\d+):\d+", evidence)
            }
            answers = [f"{name}::session_{n}" for n in sorted(needed) if n in numbers]
            if not answers:
                continue
            questions.append({
                "question_id": f"{name}_q{position}",
                "question_type": LOCOMO_TYPES[question["category"]],
                "question": question["question"],
                "answer": str(question.get("answer", "")),
                "question_date": max(dates).strftime("%Y/%m/%d (%a) %H:%M"),
                "haystack_session_ids": [f"{name}::session_{n}" for n in numbers],
                "haystack_dates": [d.strftime("%Y/%m/%d (%a) %H:%M") for d in dates],
                "haystack_sessions": sessions,
                "answer_session_ids": answers,
            })
    return questions


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--dataset", choices=DATASETS, default="longmemeval-cleaned")
    parser.add_argument("--url", help="download from here instead of the pinned URL")
    parser.add_argument("--out", type=Path, help="output file (default: under benchmark/data/)")
    parser.add_argument("--skip-verify", action="store_true",
                        help="skip the SHA-256 and question-count checks")
    args = parser.parse_args()
    pinned_url, expected_sha256, expected_questions, default_out = DATASETS[args.dataset]
    url, out = args.url or pinned_url, args.out or Path(default_out)

    print(f"downloading {url}", flush=True)
    with urllib.request.urlopen(url) as response:
        data = response.read()
    sha256 = hashlib.sha256(data).hexdigest()
    if not args.skip_verify and sha256 != expected_sha256:
        print(f"sha256 mismatch: expected {expected_sha256}, got {sha256}", file=sys.stderr)
        return 1

    questions = json.loads(data)
    if args.dataset == "locomo":
        questions = convert_locomo(questions)
        data = json.dumps(questions).encode()
    if not args.skip_verify and len(questions) != expected_questions:
        print(f"expected {expected_questions} questions, got {len(questions)}", file=sys.stderr)
        return 1

    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_bytes(data)
    print(f"wrote {out} ({len(questions)} questions, download sha256={sha256})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
