"""Sparse-fetch official MiniMax Finance Last Exam (FLE v1.0) public tasks into `evals/.cache/fle/` (gitignored).

Uses `git clone --depth 1 --filter=blob:none --sparse` so individual tasks or the lightweight
4-task bundle (~1.4 MB) can be fetched on demand without downloading the full 1.07 GB repository.

Source:
  https://github.com/MiniMax-AI/Finance-Last-Exam
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
from pathlib import Path

EVALS_DIR = Path(__file__).resolve().parents[2]
CACHE_DIR = EVALS_DIR / ".cache" / "fle"
REPO_URL = "https://github.com/MiniMax-AI/Finance-Last-Exam.git"

LITE4_TASKS = [
    "cn-redemption-shock-short",
    "cn-redemption-shock-long",
    "samsonite-china-survey-short",
    "samsonite-china-survey-long",
]


def _run_git(args: list[str], cwd: Path | None = None) -> str:
    res = subprocess.run(
        ["git", *args],
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed:\n{res.stderr or res.stdout}")
    return res.stdout.strip()


def fetch_fle_tasks(tasks: list[str] | None = None, all10: bool = False, force: bool = False) -> Path:
    if CACHE_DIR.exists() and force:
        shutil.rmtree(CACHE_DIR)

    if not CACHE_DIR.exists():
        CACHE_DIR.parent.mkdir(parents=True, exist_ok=True)
        print(f"[fle] Sparse-cloning {REPO_URL} -> {CACHE_DIR} ...")
        _run_git(
            [
                "clone",
                "--depth",
                "1",
                "--filter=blob:none",
                "--sparse",
                REPO_URL,
                str(CACHE_DIR),
            ]
        )
        _run_git(["sparse-checkout", "init", "--no-cone"], cwd=CACHE_DIR)

    if all10:
        patterns = ["/public_tasks/**"]
    else:
        selected = tasks or LITE4_TASKS
        patterns = [
            "/README.md",
            "/public_tasks/README.md",
            "/public_tasks/dataset_manifest.json",
        ]
        # Preserve any previously checked-out public_tasks subdirectories so additive fetches don't drop them
        pub_dir = CACHE_DIR / "public_tasks"
        existing = set()
        if pub_dir.exists():
            for p in pub_dir.iterdir():
                if p.is_dir():
                    existing.add(p.name)
        for t in sorted(existing | set(selected)):
            patterns.append(f"/public_tasks/{t}/**")

    print(f"[fle] Applying sparse-checkout for {len(patterns)} path rules ...")
    _run_git(["sparse-checkout", "set", "--no-cone", *patterns], cwd=CACHE_DIR)

    manifest_path = CACHE_DIR / "public_tasks" / "dataset_manifest.json"
    if manifest_path.exists():
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        print(f"[fle] Loaded dataset_manifest.json ({len(manifest) if isinstance(manifest, list) else len(manifest.get('tasks', []))} entries)")

    pub_dir = CACHE_DIR / "public_tasks"
    fetched = sorted(p.name for p in pub_dir.iterdir() if p.is_dir()) if pub_dir.exists() else []
    print(f"[fle] Cached official FLE tasks ({len(fetched)}): {', '.join(fetched)}")
    return CACHE_DIR


def main() -> int:
    parser = argparse.ArgumentParser(description="Sparse-fetch official Finance Last Exam (FLE v1.0) public tasks")
    parser.add_argument(
        "--tasks",
        default="lite4",
        help="Comma-separated task names, 'lite4' (default), or 'all10'",
    )
    parser.add_argument("--force", action="store_true", help="Delete and re-clone cache")
    args = parser.parse_args()

    if args.tasks.strip().lower() == "all10":
        fetch_fle_tasks(all10=True, force=args.force)
    elif args.tasks.strip().lower() == "lite4":
        fetch_fle_tasks(tasks=LITE4_TASKS, force=args.force)
    else:
        task_list = [t.strip() for t in args.tasks.split(",") if t.strip()]
        fetch_fle_tasks(tasks=task_list, force=args.force)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
