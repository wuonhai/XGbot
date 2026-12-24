"""Fetch official `sierra-research/tau-bench` (Retail 115 + Airline 50 = 165 official tasks)
into `evals/.cache/tau-bench/` and ensure lightweight `pydantic` venv in `evals/.cache/tau-bench-venv/`.

Source:
  https://github.com/sierra-research/tau-bench
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import types
from pathlib import Path

EVALS_DIR = Path(__file__).resolve().parents[2]
CACHE_DIR = EVALS_DIR / ".cache" / "tau-bench"
VENV_DIR = EVALS_DIR / ".cache" / "tau-bench-venv"
REPO_URL = "https://github.com/sierra-research/tau-bench.git"


def venv_python_path() -> Path:
    if os.name == "nt":
        return VENV_DIR / "Scripts" / "python.exe"
    return VENV_DIR / "bin" / "python"


def ensure_venv() -> Path:
    py = venv_python_path()
    if py.exists():
        return py
    VENV_DIR.parent.mkdir(parents=True, exist_ok=True)
    print(f"[tau-bench] Creating lightweight venv with pydantic at {VENV_DIR} ...")
    subprocess.run(["uv", "venv", str(VENV_DIR)], check=True)
    subprocess.run(["uv", "pip", "install", "--python", str(py), "pydantic"], check=True)
    return py


def fetch_tau_bench(force: bool = False) -> Path:
    if CACHE_DIR.exists() and force:
        shutil.rmtree(CACHE_DIR)

    if not CACHE_DIR.exists():
        CACHE_DIR.parent.mkdir(parents=True, exist_ok=True)
        print(f"[tau-bench] Cloning {REPO_URL} -> {CACHE_DIR} ...")
        res = subprocess.run(
            ["git", "clone", "--depth", "1", REPO_URL, str(CACHE_DIR)],
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            raise RuntimeError(f"git clone tau-bench failed:\n{res.stderr or res.stdout}")
    else:
        print(f"[tau-bench] Using cached repo at {CACHE_DIR}")

    py = ensure_venv()
    # Verify official Retail & Airline test task counts inside the venv
    check_code = (
        "import sys, types\n"
        f"sys.path.insert(0, {str(CACHE_DIR)!r})\n"
        "m = types.ModuleType('litellm'); m.completion = lambda *a, **k: None; sys.modules['litellm'] = m\n"
        "from tau_bench.envs.retail.tasks_test import TASKS_TEST as R\n"
        "from tau_bench.envs.airline.tasks_test import TASKS as A\n"
        "print(f'[tau-bench] Official Retail test tasks : {len(R)}')\n"
        "print(f'[tau-bench] Official Airline test tasks: {len(A)}')\n"
        "print(f'[tau-bench] Total official test tasks  : {len(R) + len(A)}')\n"
    )
    subprocess.run([str(py), "-c", check_code], check=True)
    return CACHE_DIR


def main() -> int:
    parser = argparse.ArgumentParser(description="Fetch official sierra-research/tau-bench into evals/.cache/tau-bench/")
    parser.add_argument("--force", action="store_true", help="Re-clone from GitHub")
    args = parser.parse_args()
    fetch_tau_bench(force=args.force)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
