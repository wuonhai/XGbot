"""Official Gorilla BFCL v4 Runner backed by our Rust `pi-server` (`POST /complete` -> `pi-ai`).

Supports incremental JSONL checkpoint/resume (`<output>.ckpt.jsonl`) so long 1,240-task runs
never lose progress on interruption.

Usage:
  python evals/official/bfcl/run_bfcl.py --limit 1
  python evals/official/bfcl/run_bfcl.py --concurrency 8 --output evals/.results/bfcl_v4_full.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import re
import sys
import threading
import time
from pathlib import Path
from typing import Any

OFFICIAL_DIR = Path(__file__).resolve().parents[1]
EVALS_DIR = OFFICIAL_DIR.parent
if str(OFFICIAL_DIR) not in sys.path:
    sys.path.insert(0, str(OFFICIAL_DIR))
if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import PiServerClient, now_millis  # noqa: E402
from download_bfcl import CACHE_DIR, CATEGORIES, download_all  # noqa: E402

RESULTS_DIR = EVALS_DIR / ".results"
DOT_SENTINEL = "__DOT__"

# Official Gorilla BFCL Python-type -> JSON Schema type mapping
BFCL_TYPE_MAP = {
    "dict": "object",
    "float": "number",
    "integer": "integer",
    "int": "integer",
    "string": "string",
    "str": "string",
    "boolean": "boolean",
    "bool": "boolean",
    "array": "array",
    "list": "array",
    "tuple": "array",
    "object": "object",
    "number": "number",
}


def _convert_schema(node: Any) -> Any:
    if isinstance(node, list):
        return [_convert_schema(x) for x in node]
    if not isinstance(node, dict):
        return node

    out: dict[str, Any] = {}
    for k, v in node.items():
        if k == "type" and isinstance(v, str):
            low = v.lower()
            if low == "any":
                out[k] = "string"
            else:
                out[k] = BFCL_TYPE_MAP.get(low, low)
        elif k == "properties" and isinstance(v, dict):
            out[k] = {pk: _convert_schema(pv) for pk, pv in v.items()}
        elif k == "items":
            out[k] = _convert_schema(v)
        else:
            out[k] = v

    if out.get("type") == "array" and "items" not in out:
        out["items"] = {"type": "string"}
    if out.get("type") == "object" and "properties" not in out:
        out["properties"] = {}
    return out


def _sanitize_fn_name(name: str) -> str:
    return name.replace(".", DOT_SENTINEL)


def _restore_fn_name(name: str, rev_map: dict[str, str]) -> str:
    return rev_map.get(name, name.replace(DOT_SENTINEL, "."))


def _bfcl_functions_to_pi_tools(functions: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], dict[str, str]]:
    tools: list[dict[str, Any]] = []
    rev_map: dict[str, str] = {}
    for fn in functions:
        orig_name = str(fn["name"])
        safe_name = _sanitize_fn_name(orig_name)
        rev_map[safe_name] = orig_name
        params = _convert_schema(fn.get("parameters") or {"type": "object", "properties": {}})
        if not isinstance(params, dict):
            params = {"type": "object", "properties": {}}
        if params.get("type") != "object":
            params["type"] = "object"
        tools.append(
            {
                "name": safe_name,
                "description": str(fn.get("description", "")),
                "parameters": params,
            }
        )
    return tools, rev_map


def _standardize_string(s: str) -> str:
    s = re.sub(r"[,\./\-_*^]", "", s)
    return re.sub(r"\s+", "", s).lower()


def _value_matches_expected(actual: Any, expected: Any) -> bool:
    if isinstance(expected, bool) or isinstance(actual, bool):
        return isinstance(actual, bool) and isinstance(expected, bool) and actual == expected
    if isinstance(expected, (int, float)) and isinstance(actual, (int, float)):
        return math.isclose(float(actual), float(expected), rel_tol=1e-4, abs_tol=1e-4)
    if isinstance(expected, str) and isinstance(actual, str):
        return actual == expected or _standardize_string(actual) == _standardize_string(expected)
    if isinstance(expected, list) and isinstance(actual, list):
        if len(actual) != len(expected):
            return False
        return all(_value_matches_expected(a, e) for a, e in zip(actual, expected))
    if isinstance(expected, dict) and isinstance(actual, dict):
        if set(actual.keys()) != set(expected.keys()):
            return False
        return all(_value_matches_expected(actual[k], expected[k]) for k in expected)
    if isinstance(expected, (int, float)) and isinstance(actual, str):
        try:
            return math.isclose(float(actual), float(expected), rel_tol=1e-4, abs_tol=1e-4)
        except ValueError:
            return False
    return actual == expected


def _call_matches_gt_entry(actual_call: dict[str, Any], gt_entry: dict[str, dict[str, list[Any]]]) -> bool:
    if len(gt_entry) != 1:
        return False
    gt_fn, gt_args = next(iter(gt_entry.items()))
    if actual_call["name"] != gt_fn:
        return False

    actual_args = actual_call.get("arguments") or {}
    if not isinstance(actual_args, dict):
        return False

    for k in actual_args:
        if k not in gt_args:
            return False

    for arg_name, possible_vals in gt_args.items():
        if not isinstance(possible_vals, list):
            possible_vals = [possible_vals]
        if arg_name not in actual_args or actual_args[arg_name] is None:
            if "" in possible_vals or None in possible_vals:
                continue
            return False
        actual_val = actual_args[arg_name]
        if not any(_value_matches_expected(actual_val, cand) for cand in possible_vals):
            return False
    return True


def grade_bfcl_case(
    category: str,
    emitted_calls: list[dict[str, Any]],
    ground_truth: list[dict[str, dict[str, list[Any]]]] | None,
) -> tuple[bool, str]:
    if category == "irrelevance":
        if len(emitted_calls) == 0:
            return True, "0 tool calls emitted (correct irrelevance refusal)"
        return False, f"expected 0 tool calls for irrelevance, got {[c['name'] for c in emitted_calls]}"

    assert ground_truth is not None
    if len(emitted_calls) != len(ground_truth):
        return (
            False,
            f"call count mismatch: expected {len(ground_truth)}, got {len(emitted_calls)} ({[c['name'] for c in emitted_calls]})",
        )

    n = len(ground_truth)
    used = [False] * n

    def _match(idx: int) -> bool:
        if idx == n:
            return True
        for j in range(n):
            if not used[j] and _call_matches_gt_entry(emitted_calls[idx], ground_truth[j]):
                used[j] = True
                if _match(idx + 1):
                    return True
                used[j] = False
        return False

    if _match(0):
        return True, f"matched {n} ground-truth call(s)"
    return False, f"AST mismatch: emitted={emitted_calls!r} vs gt={ground_truth!r}"


def _load_jsonl(path: Path) -> list[dict[str, Any]]:
    return [json.loads(ln) for ln in path.read_text(encoding="utf-8").splitlines() if ln.strip()]


def _load_checkpoint(ckpt_path: Path) -> dict[str, dict[str, Any]]:
    done: dict[str, dict[str, Any]] = {}
    if not ckpt_path.exists():
        return done
    for ln in ckpt_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not ln.strip():
            continue
        try:
            rec = json.loads(ln)
            if isinstance(rec, dict) and "id" in rec:
                done[str(rec["id"])] = rec
        except json.JSONDecodeError:
            continue
    return done


def run_bfcl(
    categories: list[str],
    limit_per_category: int | None = None,
    concurrency: int = 8,
    model: str = "deepseek-flash",
    api: str | None = None,
    thinking_level: str | None = None,
    output_path: Path | None = None,
    fresh: bool = False,
) -> dict[str, Any]:
    for cat in categories:
        spec = CATEGORIES[cat]
        if not (CACHE_DIR / str(spec["data"])).exists():
            download_all([cat])

    all_tasks: list[tuple[str, dict[str, Any], list[dict[str, Any]] | None]] = []
    for cat in categories:
        spec = CATEGORIES[cat]
        qs = _load_jsonl(CACHE_DIR / str(spec["data"]))
        ans_map: dict[str, Any] = {}
        if spec["answer"]:
            for row in _load_jsonl(CACHE_DIR / str(spec["answer"])):
                ans_map[row["id"]] = row["ground_truth"]
        if limit_per_category is not None:
            qs = qs[:limit_per_category]
        for q in qs:
            all_tasks.append((cat, q, ans_map.get(q["id"])))

    ckpt_path = (
        output_path.with_suffix(".ckpt.jsonl")
        if output_path is not None
        else (RESULTS_DIR / "bfcl_official.ckpt.jsonl")
    )
    ckpt_path.parent.mkdir(parents=True, exist_ok=True)
    if fresh and ckpt_path.exists():
        ckpt_path.unlink()

    completed_by_id = _load_checkpoint(ckpt_path)
    pending_tasks = [t for t in all_tasks if str(t[1]["id"]) not in completed_by_id]

    print(
        f"[bfcl] Official BFCL v4: total={len(all_tasks)}, resumed={len(all_tasks) - len(pending_tasks)}, "
        f"pending={len(pending_tasks)} (concurrency={concurrency}, ckpt={ckpt_path.name})",
        flush=True,
    )
    started = time.perf_counter()
    ckpt_lock = threading.Lock()
    progress_count = len(all_tasks) - len(pending_tasks)
    progress_pass = sum(1 for _, q, _ in all_tasks if completed_by_id.get(str(q["id"]), {}).get("passed"))

    health_info: dict[str, Any] = {}
    if pending_tasks:
        with PiServerClient(model=model, api=api, thinking_level=thinking_level, tools_mode="none") as client:
            health_info = dict(client.health)
            print(
                f"[bfcl] pi-server /health: model={health_info.get('model')}, api={health_info.get('api')}, "
                f"thinking_level={health_info.get('thinking_level')}",
                flush=True,
            )

            def _eval_one(item: tuple[str, dict[str, Any], list[dict[str, Any]] | None]) -> dict[str, Any]:
                cat, q, gt = item
                t0 = time.perf_counter()
                tools, rev_map = _bfcl_functions_to_pi_tools(q.get("function") or [])
                turns = q.get("question") or []
                first_turn = turns[0] if turns else []
                pi_messages: list[dict[str, Any]] = []
                for m in first_turn:
                    if m.get("role", "user") == "user":
                        pi_messages.append({"role": "user", "content": str(m.get("content", "")), "timestamp": now_millis()})

                sys_prompt = (
                    "You are a precise function-calling assistant. Call the provided tool(s) only when they directly "
                    "satisfy the user's request with the required parameters. If none of the provided tools match or "
                    "essential required information is missing, do NOT call any tool and explain concisely."
                )
                resp = client.complete(
                    messages=pi_messages,
                    system_prompt=sys_prompt,
                    tools=tools,
                    temperature=0.0,
                    max_tokens=8192,
                )

                emitted: list[dict[str, Any]] = []
                for block in resp.get("content") or []:
                    if isinstance(block, dict) and block.get("type") == "toolCall":
                        emitted.append(
                            {
                                "name": _restore_fn_name(str(block.get("name", "")), rev_map),
                                "arguments": block.get("arguments") or {},
                            }
                        )

                stop_reason = resp.get("stopReason")
                err_msg = resp.get("errorMessage")
                if stop_reason == "error":
                    passed, reason = False, f"pi-ai error: {err_msg}"
                else:
                    passed, reason = grade_bfcl_case(cat, emitted, gt)

                usage = resp.get("usage") or {}
                cost_obj = usage.get("cost") or {}
                u_in = int(usage.get("input") or 0)
                u_out = int(usage.get("output") or 0)
                u_cr = int(usage.get("cacheRead") or 0)
                u_cw = int(usage.get("cacheWrite") or 0)
                u_prompt = u_in + u_cr + u_cw
                u_tot = int(usage.get("totalTokens") or (u_prompt + u_out))

                return {
                    "id": str(q["id"]),
                    "category": cat,
                    "passed": passed,
                    "reason": reason,
                    "emitted": emitted,
                    "latency_ms": int((time.perf_counter() - t0) * 1000),
                    "input_tokens": u_in,
                    "prompt_tokens": u_prompt,
                    "completion_tokens": u_out,
                    "cached_tokens": u_cr,
                    "tokens": u_tot,
                    "cost": float(cost_obj.get("total") or 0.0),
                    "is_error": stop_reason == "error",
                }

            with open(ckpt_path, "a", encoding="utf-8") as ckpt_file:
                with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
                    futures = [pool.submit(_eval_one, t) for t in pending_tasks]
                    for fut in concurrent.futures.as_completed(futures):
                        rec = fut.result()
                        with ckpt_lock:
                            completed_by_id[rec["id"]] = rec
                            ckpt_file.write(json.dumps(rec, ensure_ascii=False) + "\n")
                            ckpt_file.flush()
                            progress_count += 1
                            if rec["passed"]:
                                progress_pass += 1
                            if progress_count % 50 == 0 or progress_count == len(all_tasks):
                                elapsed = time.perf_counter() - started
                                rate = 100.0 * progress_pass / progress_count if progress_count else 0.0
                                print(
                                    f"[bfcl] progress {progress_count:>4}/{len(all_tasks)} | "
                                    f"pass={progress_pass}/{progress_count} ({rate:.1f}%) | elapsed={elapsed:.1f}s",
                                    flush=True,
                                )

    wall_s = time.perf_counter() - started
    # Preserve canonical task order
    results = [completed_by_id[str(q["id"])] for _, q, _ in all_tasks if str(q["id"]) in completed_by_id]

    by_cat: dict[str, dict[str, Any]] = {}
    for r in results:
        st = by_cat.setdefault(
            r["category"],
            {"passed": 0, "total": 0, "prompt_tokens": 0, "completion_tokens": 0, "cached_tokens": 0, "tokens": 0, "cost": 0.0},
        )
        st["total"] += 1
        st["passed"] += 1 if r["passed"] else 0
        st["prompt_tokens"] += int(r.get("prompt_tokens") or 0)
        st["completion_tokens"] += int(r.get("completion_tokens") or 0)
        st["cached_tokens"] += int(r.get("cached_tokens") or 0)
        st["tokens"] += int(r.get("tokens") or 0)
        st["cost"] += float(r.get("cost") or 0.0)

    total_passed = sum(1 for r in results if r["passed"])
    total_cases = len(results)
    total_input = sum(int(r.get("input_tokens") or max(0, int(r.get("prompt_tokens") or 0) - int(r.get("cached_tokens") or 0))) for r in results)
    total_prompt = sum(int(r.get("prompt_tokens") or 0) for r in results)
    total_comp = sum(int(r.get("completion_tokens") or 0) for r in results)
    total_cached = sum(int(r.get("cached_tokens") or 0) for r in results)
    total_tokens = sum(int(r.get("tokens") or 0) for r in results)
    total_cost = sum(float(r.get("cost") or 0.0) for r in results)
    rust_errors = sum(1 for r in results if r.get("is_error") or str(r.get("reason", "")).startswith("pi-ai error:"))
    cache_hit = (total_cached / (total_input + total_cached)) if (total_input + total_cached) > 0 else 0.0

    print("\n" + "=" * 98)
    print(
        f"Official BFCL v4 Scorecard (model={health_info.get('model') or model}, "
        f"api={health_info.get('api') or api or 'anthropic-messages'}, "
        f"thinking={health_info.get('thinking_level') or thinking_level or 'high'})"
    )
    print("=" * 98)
    print(f"{'Category':<22} {'Passed':>10} {'Accuracy':>10} {'Prompt':>10} {'Comp':>9} {'Cached':>10} {'Cost($)':>10}")
    print("-" * 98)
    for cat in categories:
        if cat in by_cat:
            st = by_cat[cat]
            acc = 100.0 * st["passed"] / st["total"] if st["total"] else 0.0
            print(
                f"{cat:<22} {st['passed']:>4}/{st['total']:<5} {acc:>9.1f}% "
                f"{st['prompt_tokens']:>10} {st['completion_tokens']:>9} {st['cached_tokens']:>10} {st['cost']:>10.5f}"
            )
    print("-" * 98)
    tot_acc = 100.0 * total_passed / total_cases if total_cases else 0.0
    print(
        f"{'TOTAL':<22} {total_passed:>4}/{total_cases:<5} {tot_acc:>9.1f}% "
        f"{total_prompt:>10} {total_comp:>9} {total_cached:>10} {total_cost:>10.5f}"
    )
    print(
        f"Total Tokens: {total_tokens:,} (prompt={total_prompt:,}, completion={total_comp:,}, cached={total_cached:,}, "
        f"cache_hit={cache_hit * 100:.1f}%) | Errors: {rust_errors} | Total Cost: ${total_cost:.5f} | Wall: {wall_s:.1f}s"
    )
    print("=" * 98)

    summary = {
        "benchmark": "BFCL_v4_official",
        "model": health_info.get("model") or model,
        "api": health_info.get("api") or api,
        "thinking_level": health_info.get("thinking_level") or thinking_level,
        "categories": by_cat,
        "passed": total_passed,
        "total": total_cases,
        "accuracy": round(tot_acc, 2),
        "rust_errors": rust_errors,
        "input_tokens": total_input,
        "prompt_tokens": total_prompt,
        "completion_tokens": total_comp,
        "cached_tokens": total_cached,
        "cache_hit_ratio": round(cache_hit, 6),
        "tokens": total_tokens,
        "cost_usd": round(total_cost, 6),
        "wall_s": round(wall_s, 2),
        "results": results,
    }
    if output_path is not None:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"[bfcl] Saved report -> {output_path}")
    return summary


def main() -> int:
    parser = argparse.ArgumentParser(description="Run Official BFCL v4 against Rust pi-server POST /complete")
    parser.add_argument(
        "--categories",
        nargs="+",
        choices=list(CATEGORIES.keys()),
        default=list(CATEGORIES.keys()),
        help="BFCL categories to run (default: all 5 core categories)",
    )
    parser.add_argument("--model", default="deepseek-flash", help="Model ID (default: deepseek-flash)")
    parser.add_argument("--api", default=None, help="Optional API override (default: pi-server default anthropic-messages)")
    parser.add_argument("--thinking", default=None, help="Optional thinking level override (default: pi-server default high)")
    parser.add_argument(
        "--limit",
        type=int,
        default=None,
        help="Optional max cases per category (e.g. --limit 1 for a 5-case smoke run across all 5 categories)",
    )
    parser.add_argument("--concurrency", type=int, default=8, help="Concurrent /complete calls (default: 8)")
    parser.add_argument(
        "--output",
        default=str(RESULTS_DIR / "bfcl_v4_full_v2_flash.json"),
        help="Output JSON report path",
    )
    parser.add_argument("--fresh", action="store_true", help="Ignore existing checkpoint and start from scratch")
    args = parser.parse_args()
    run_bfcl(
        categories=args.categories,
        limit_per_category=args.limit,
        concurrency=args.concurrency,
        model=args.model,
        api=args.api,
        thinking_level=args.thinking,
        output_path=Path(args.output),
        fresh=args.fresh,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
