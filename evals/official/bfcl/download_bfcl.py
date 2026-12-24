"""Download official Gorilla Berkeley Function Calling Leaderboard (BFCL v4) JSONL datasets
and ground-truth `possible_answer/` files into `evals/.cache/bfcl/` (gitignored).

Source:
  https://github.com/ShishirPatil/gorilla/tree/main/berkeley-function-call-leaderboard/bfcl_eval/data
"""

from __future__ import annotations

import argparse
import json
import urllib.request
from pathlib import Path

EVALS_DIR = Path(__file__).resolve().parents[2]
CACHE_DIR = EVALS_DIR / ".cache" / "bfcl"

BASE_URL = (
    "https://raw.githubusercontent.com/ShishirPatil/gorilla/main/"
    "berkeley-function-call-leaderboard/bfcl_eval/data"
)

# Official core non-live categories on Gorilla `main` (BFCL v4 filenames)
CATEGORIES: dict[str, dict[str, str | None]] = {
    "simple_python": {
        "data": "BFCL_v4_simple_python.json",
        "answer": "possible_answer/BFCL_v4_simple_python.json",
    },
    "multiple": {
        "data": "BFCL_v4_multiple.json",
        "answer": "possible_answer/BFCL_v4_multiple.json",
    },
    "parallel": {
        "data": "BFCL_v4_parallel.json",
        "answer": "possible_answer/BFCL_v4_parallel.json",
    },
    "parallel_multiple": {
        "data": "BFCL_v4_parallel_multiple.json",
        "answer": "possible_answer/BFCL_v4_parallel_multiple.json",
    },
    "irrelevance": {
        "data": "BFCL_v4_irrelevance.json",
        "answer": None,  # Ground truth for irrelevance is 0 tool calls
    },
}


def _download_file(rel_path: str, dest: Path, force: bool = False) -> int:
    if dest.exists() and not force:
        return sum(1 for ln in dest.read_text(encoding="utf-8").splitlines() if ln.strip())
    dest.parent.mkdir(parents=True, exist_ok=True)
    url = f"{BASE_URL}/{rel_path}"
    req = urllib.request.Request(url, headers={"User-Agent": "xgbot-official-bfcl-eval"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        raw = resp.read()
    dest.write_bytes(raw)
    return sum(1 for ln in raw.decode("utf-8").splitlines() if ln.strip())


def download_all(categories: list[str] | None = None, force: bool = False) -> dict[str, int]:
    selected = categories or list(CATEGORIES.keys())
    counts: dict[str, int] = {}
    for cat in selected:
        if cat not in CATEGORIES:
            raise ValueError(f"Unknown BFCL category {cat!r} (choices: {', '.join(CATEGORIES)})")
        spec = CATEGORIES[cat]
        data_rel = str(spec["data"])
        n_q = _download_file(data_rel, CACHE_DIR / data_rel, force=force)
        ans_rel = spec["answer"]
        n_a = 0
        if ans_rel:
            n_a = _download_file(ans_rel, CACHE_DIR / ans_rel, force=force)
            if n_a != n_q:
                print(f"[bfcl] WARNING: {cat} questions={n_q} vs answers={n_a}")
        counts[cat] = n_q
        print(f"[bfcl] {cat:<20} {n_q:>4} tasks" + (f" ({n_a} ground-truth answers)" if ans_rel else " (irrelevance: expect 0 calls)"))

    manifest = {
        "source": BASE_URL,
        "categories": counts,
        "total_tasks": sum(counts.values()),
    }
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    (CACHE_DIR / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    print(f"[bfcl] Total official BFCL tasks cached in {CACHE_DIR}: {manifest['total_tasks']}")
    return counts


def main() -> int:
    parser = argparse.ArgumentParser(description="Download official Gorilla BFCL v4 datasets into evals/.cache/bfcl/")
    parser.add_argument(
        "--categories",
        nargs="+",
        choices=list(CATEGORIES.keys()),
        default=None,
        help="Subset of categories to download (default: all 5 core categories)",
    )
    parser.add_argument("--force", action="store_true", help="Re-download even if cached")
    args = parser.parse_args()
    download_all(args.categories, force=args.force)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
