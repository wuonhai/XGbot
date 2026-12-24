"""Download & inspect Official MemoryAgentBench (`HUST-AI-HYZ/MemoryAgentBench`, HF `ai-hyz/MemoryAgentBench`).

Caches:
  - evals/.cache/memory_agent_bench/repo/   (shallow git clone of official repo for templates/metrics)
  - evals/.cache/memory_agent_bench/data/   (4 official HF Parquet splits + entity2id.json)

Usage:
  python evals/official/memory_agent_bench/download_mab.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import urllib.request
from pathlib import Path
from typing import Any

OFFICIAL_DIR = Path(__file__).resolve().parents[1]
EVALS_DIR = OFFICIAL_DIR.parent
CACHE_DIR = EVALS_DIR / ".cache" / "memory_agent_bench"
REPO_DIR = CACHE_DIR / "repo"
DATA_DIR = CACHE_DIR / "data"
FLE_VENV_DIR = EVALS_DIR / ".cache" / "fle-venv"

MAB_REPO_URL = "https://github.com/HUST-AI-HYZ/MemoryAgentBench.git"
HF_BASE = "https://huggingface.co/datasets/ai-hyz/MemoryAgentBench/resolve/main"
HF_API_TREE = "https://huggingface.co/api/datasets/ai-hyz/MemoryAgentBench/tree/main"

SPLITS = [
    "Accurate_Retrieval",
    "Conflict_Resolution",
    "Test_Time_Learning",
    "Long_Range_Understanding",
]


def venv_python() -> Path:
    if os.name == "nt":
        return FLE_VENV_DIR / "Scripts" / "python.exe"
    return FLE_VENV_DIR / "bin" / "python"


def ensure_polars() -> Path:
    py = venv_python()
    if not py.exists():
        raise RuntimeError(f"Expected fle-venv at {py}; run download_fle.py first or create venv.")
    chk = subprocess.run([str(py), "-c", "import polars"], capture_output=True)
    if chk.returncode != 0:
        print("[mab] Installing polars into fle-venv ...", flush=True)
        subprocess.run(["uv", "pip", "install", "--python", str(py), "polars"], check=True)
    return py


def clone_repo() -> Path:
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    if (REPO_DIR / ".git").exists():
        print(f"[mab] Repo already cached at {REPO_DIR}", flush=True)
        return REPO_DIR
    print(f"[mab] Shallow-cloning {MAB_REPO_URL} -> {REPO_DIR} ...", flush=True)
    subprocess.run(
        ["git", "clone", "--depth", "1", MAB_REPO_URL, str(REPO_DIR)],
        check=True,
    )
    return REPO_DIR


def _download_file(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and dest.stat().st_size > 0:
        print(f"[mab] Already cached: {dest.name} ({dest.stat().st_size:,} B)", flush=True)
        return
    print(f"[mab] Downloading {url} -> {dest.name} ...", flush=True)
    req = urllib.request.Request(url, headers={"User-Agent": "XGbot-MAB-Eval/1.0"})
    tmp = dest.with_suffix(dest.suffix + ".part")
    with urllib.request.urlopen(req, timeout=180) as r, open(tmp, "wb") as f:
        while True:
            chunk = r.read(1024 * 256)
            if not chunk:
                break
            f.write(chunk)
    tmp.replace(dest)
    print(f"[mab]   saved {dest.name} ({dest.stat().st_size:,} B)", flush=True)


def _list_hf_files(subpath: str = "") -> list[dict[str, Any]]:
    url = f"{HF_API_TREE}/{subpath}" if subpath else HF_API_TREE
    req = urllib.request.Request(url, headers={"User-Agent": "XGbot-MAB-Eval/1.0"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.loads(r.read().decode("utf-8"))


def download_dataset() -> dict[str, Path]:
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    root_items = _list_hf_files("")
    data_items = _list_hf_files("data") if any(x.get("path") == "data" for x in root_items) else []
    all_items = root_items + data_items

    paths: dict[str, Path] = {}
    for item in all_items:
        p = str(item.get("path") or "")
        if item.get("type") != "file":
            continue
        if p.endswith(".parquet") or p.endswith("entity2id.json"):
            local_name = Path(p).name
            dest = DATA_DIR / local_name
            _download_file(f"{HF_BASE}/{p}", dest)
            paths[local_name] = dest

    return paths


def inspect_splits() -> dict[str, Any]:
    py = ensure_polars()
    if Path(sys.executable).resolve() != py.resolve():
        res = subprocess.run(
            [str(py), str(Path(__file__).resolve()), "--inspect-only"],
            check=True,
        )
        return {"exit_code": res.returncode}

    import polars as pl

    summary: dict[str, Any] = {}
    parquet_files = sorted(DATA_DIR.glob("*.parquet"))
    print(f"\n[mab] Inspecting {len(parquet_files)} Parquet split(s) in {DATA_DIR}:", flush=True)
    for pf in parquet_files:
        df = pl.read_parquet(pf)
        split_name = pf.stem.split("-00000")[0]
        rows = df.to_dicts()
        by_source: dict[str, dict[str, Any]] = {}
        total_qas = 0
        for row in rows:
            meta = row.get("metadata") or {}
            src = str(meta.get("source") or "unknown") if isinstance(meta, dict) else str(meta)
            ctx = str(row.get("context") or "")
            qs = row.get("questions") or []
            total_qas += len(qs)
            st = by_source.setdefault(
                src,
                {"samples": 0, "total_qas": 0, "min_ctx_chars": 10**9, "max_ctx_chars": 0, "sum_ctx_chars": 0},
            )
            st["samples"] += 1
            st["total_qas"] += len(qs)
            st["min_ctx_chars"] = min(st["min_ctx_chars"], len(ctx))
            st["max_ctx_chars"] = max(st["max_ctx_chars"], len(ctx))
            st["sum_ctx_chars"] += len(ctx)
        for src, st in by_source.items():
            st["avg_ctx_chars"] = st["sum_ctx_chars"] // max(1, st["samples"])
            del st["sum_ctx_chars"]
        summary[split_name] = {
            "file": pf.name,
            "columns": df.columns,
            "samples": len(rows),
            "total_qas": total_qas,
            "sources": by_source,
        }
        print(f"  - {split_name}: samples={len(rows)}, total_qas={total_qas}, cols={df.columns}", flush=True)
        for src, st in sorted(by_source.items()):
            print(
                f"      * {src:<34} samples={st['samples']:>3}  qas={st['total_qas']:>4}  "
                f"ctx_chars={st['min_ctx_chars']:,}..{st['max_ctx_chars']:,} (avg {st['avg_ctx_chars']:,})",
                flush=True,
            )
    manifest_path = CACHE_DIR / "splits_manifest.json"
    manifest_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"[mab] Saved manifest -> {manifest_path}", flush=True)
    return summary


def main() -> int:
    if "--inspect-only" in sys.argv:
        inspect_splits()
        return 0
    clone_repo()
    download_dataset()
    inspect_splits()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
