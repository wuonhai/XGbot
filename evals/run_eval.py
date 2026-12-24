"""Runner & Scorecard generator for the XGbot 28-Case Golden Agent Eval Suite.

Usage:
  python evals/run_eval.py
  python evals/run_eval.py --suite bfcl
  python evals/run_eval.py --suite terminal_bench
  python evals/run_eval.py --suite tau_bench
  python evals/run_eval.py --case bfcl-01-single-ls
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

EVALS_DIR = Path(__file__).resolve().parent
REPO_ROOT = EVALS_DIR.parent
RESULTS_DIR = EVALS_DIR / ".results"
DEFAULT_OUTPUT = RESULTS_DIR / "latest.json"
DEFAULT_BIN_NAME = "xgbot.exe" if os.name == "nt" else "xgbot"
SERVER_BIN = Path(os.environ.get("XGBOT_BIN") or (REPO_ROOT / DEFAULT_BIN_NAME))


def resolve_deepseek_api_key() -> str | None:
    """Load DEEPSEEK_API_KEY from process env or Windows User/Machine env (never prints it)."""
    val = os.environ.get("DEEPSEEK_API_KEY", "").strip()
    if val:
        return val

    if os.name == "nt":
        try:
            import winreg

            for hive, subkey in (
                (winreg.HKEY_CURRENT_USER, r"Environment"),
                (
                    winreg.HKEY_LOCAL_MACHINE,
                    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                ),
            ):
                try:
                    with winreg.OpenKey(hive, subkey) as key:
                        reg_val, _ = winreg.QueryValueEx(key, "DEEPSEEK_API_KEY")
                        if isinstance(reg_val, str) and reg_val.strip():
                            return reg_val.strip()
                except OSError:
                    continue
        except Exception:
            pass
    return None


def ensure_server_built(skip_build: bool = False) -> None:
    if skip_build and SERVER_BIN.exists():
        return
    if not SERVER_BIN.exists():
        print(f"[eval] Building {SERVER_BIN} via go build ./cmd/xgbot ...")
        res = subprocess.run(
            ["go", "build", "-o", str(SERVER_BIN), "./cmd/xgbot"],
            cwd=str(REPO_ROOT),
        )
        if res.returncode != 0:
            raise SystemExit(f"go build ./cmd/xgbot failed with exit code {res.returncode}")


def parse_case_payload(result_item: dict[str, Any]) -> dict[str, Any]:
    resp = result_item.get("response") or {}
    out = resp.get("output")
    if isinstance(out, str):
        try:
            parsed = json.loads(out)
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
    elif isinstance(out, dict):
        return out
    return {}


def extract_results_list(report: dict[str, Any]) -> list[dict[str, Any]]:
    # Promptfoo v0.1xx JSON schema: report["results"]["results"] or report["results"]
    results = report.get("results")
    if isinstance(results, dict) and isinstance(results.get("results"), list):
        return results["results"]
    if isinstance(results, list):
        return results
    return []


def print_scorecard(report_path: Path) -> tuple[int, int]:
    if not report_path.exists():
        print(f"[eval] No results file found at {report_path}")
        return (0, 0)

    report = json.loads(report_path.read_text(encoding="utf-8"))
    items = extract_results_list(report)
    if not items:
        print(f"[eval] Results file {report_path} contained 0 test results.")
        return (0, 0)

    suite_order = ["bfcl", "terminal_bench", "tau_bench"]
    suite_stats: dict[str, dict[str, Any]] = {}
    failed_details: list[dict[str, Any]] = []

    total_passed = 0
    total_cases = 0
    total_turns = 0
    total_tools = 0
    total_latency_ms = 0
    total_prompt_toks = 0
    total_comp_toks = 0
    total_toks = 0
    total_cost = 0.0

    print("\n" + "=" * 108)
    print("XGbot Golden Agent Eval — Case Results")
    print("=" * 108)
    print(f"{'Case ID':<34} {'Suite':<15} {'Pass':<6} {'Turns':>5} {'Tools':>5} {'Lat(s)':>7} {'Tokens':>8} {'Cost($)':>9}")
    print("-" * 108)

    for item in items:
        tc = item.get("testCase") or {}
        meta = tc.get("metadata") or {}
        vars_d = tc.get("vars") or {}
        payload = parse_case_payload(item)

        case_id = str(meta.get("case_id") or vars_d.get("case_id") or tc.get("description") or "unknown")
        suite = str(meta.get("suite") or "other")
        passed = bool(item.get("success", False))

        turns = int(payload.get("turns") or 0)
        tool_calls = payload.get("tool_calls") or []
        tools_n = len(tool_calls)
        lat_ms = int(payload.get("latency_ms") or item.get("latencyMs") or 0)

        resp = item.get("response") or {}
        tu = resp.get("tokenUsage") or {}
        u_payload = payload.get("usage") or {}
        p_toks = int(tu.get("prompt") or u_payload.get("prompt") or 0)
        c_toks = int(tu.get("completion") or u_payload.get("completion") or 0)
        t_toks = int(tu.get("total") or u_payload.get("total") or (p_toks + c_toks))
        cost = float(resp.get("cost") or item.get("cost") or u_payload.get("cost_usd") or 0.0)

        st = suite_stats.setdefault(
            suite,
            {"passed": 0, "total": 0, "turns": 0, "tools": 0, "latency_ms": 0, "tokens": 0, "cost": 0.0},
        )
        st["total"] += 1
        st["passed"] += 1 if passed else 0
        st["turns"] += turns
        st["tools"] += tools_n
        st["latency_ms"] += lat_ms
        st["tokens"] += t_toks
        st["cost"] += cost

        total_cases += 1
        total_passed += 1 if passed else 0
        total_turns += turns
        total_tools += tools_n
        total_latency_ms += lat_ms
        total_prompt_toks += p_toks
        total_comp_toks += c_toks
        total_toks += t_toks
        total_cost += cost

        status_str = "PASS" if passed else "FAIL"
        print(
            f"{case_id:<34} {suite:<15} {status_str:<6} {turns:>5} {tools_n:>5} {lat_ms / 1000.0:>7.1f} {t_toks:>8} {cost:>9.5f}"
        )

        if not passed:
            reason = ""
            gr = item.get("gradingResult") or {}
            if gr.get("reason"):
                reason = str(gr["reason"])
            elif item.get("error"):
                reason = str(item["error"])
            elif resp.get("error"):
                reason = str(resp["error"])
            failed_details.append({"case_id": case_id, "suite": suite, "reason": reason})

    print("\n" + "=" * 108)
    print("XGbot Golden Agent Eval — Suite Scorecard Summary")
    print("=" * 108)
    print(f"{'Suite':<18} {'Passed':>10} {'Rate':>8} {'Turns':>7} {'Tools':>7} {'Latency(s)':>11} {'Tokens':>10} {'Cost($)':>10}")
    print("-" * 108)

    ordered_suites = [s for s in suite_order if s in suite_stats] + [
        s for s in sorted(suite_stats) if s not in suite_order
    ]
    for s in ordered_suites:
        st = suite_stats[s]
        rate = (100.0 * st["passed"] / st["total"]) if st["total"] else 0.0
        print(
            f"{s:<18} {st['passed']:>4}/{st['total']:<5} {rate:>7.1f}% "
            f"{st['turns']:>7} {st['tools']:>7} {st['latency_ms'] / 1000.0:>11.1f} "
            f"{st['tokens']:>10} {st['cost']:>10.5f}"
        )

    print("-" * 108)
    total_rate = (100.0 * total_passed / total_cases) if total_cases else 0.0
    print(
        f"{'TOTAL':<18} {total_passed:>4}/{total_cases:<5} {total_rate:>7.1f}% "
        f"{total_turns:>7} {total_tools:>7} {total_latency_ms / 1000.0:>11.1f} "
        f"{total_toks:>10} {total_cost:>10.5f}"
    )
    print(
        f"Tokens breakdown: prompt={total_prompt_toks}, completion={total_comp_toks}, total={total_toks} | "
        f"est_cost=${total_cost:.5f}"
    )
    print("=" * 108)

    if failed_details:
        print("\nFailed Cases Detail:")
        for fd in failed_details:
            print(f"  - [{fd['suite']}] {fd['case_id']}: {fd['reason']}")
        print()

    return (total_passed, total_cases)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run XGbot 28-Case Golden Agent Eval Suite via Promptfoo")
    parser.add_argument(
        "--suite",
        choices=["all", "bfcl", "terminal_bench", "tau_bench"],
        default="all",
        help="Suite to run (default: all)",
    )
    parser.add_argument(
        "--case",
        default=None,
        help="Optional regex/substring filter for a single case description (e.g. bfcl-01-single-ls)",
    )
    parser.add_argument(
        "--output",
        default=str(DEFAULT_OUTPUT),
        help="JSON output path (default: evals/.results/latest.json)",
    )
    parser.add_argument(
        "--max-concurrency",
        type=int,
        default=2,
        help="Promptfoo max concurrency (default: 2)",
    )
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="Skip go build check if xgbot binary already exists",
    )
    parser.add_argument(
        "--summary-only",
        action="store_true",
        help="Only print scorecard from existing JSON results file without running Promptfoo",
    )
    args = parser.parse_args()

    output_path = Path(args.output)
    if not output_path.is_absolute():
        output_path = (REPO_ROOT / output_path).resolve()

    if args.summary_only:
        passed, total = print_scorecard(output_path)
        return 0 if total > 0 and passed == total else 1

    api_key = resolve_deepseek_api_key()
    if not api_key:
        print(
            "[eval] ERROR: DEEPSEEK_API_KEY is not set in process or Windows User/Machine environment.",
            file=sys.stderr,
        )
        return 2

    ensure_server_built(skip_build=args.skip_build)
    output_path.parent.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["DEEPSEEK_API_KEY"] = api_key
    env["PROMPTFOO_DISABLE_TELEMETRY"] = "1"
    env["PYTHONUTF8"] = "1"

    cmd = [
        "bunx",
        "promptfoo",
        "eval",
        "-c",
        str(EVALS_DIR / "promptfooconfig.yaml"),
        "-o",
        str(output_path),
        "--no-cache",
        "-j",
        str(args.max_concurrency),
    ]
    if args.suite != "all":
        cmd.extend(["--filter-metadata", f"suite={args.suite}"])
    if args.case:
        cmd.extend(["--filter-pattern", args.case])

    print(f"[eval] Running suite={args.suite}" + (f" case={args.case}" if args.case else "") + f" -> {output_path}")
    proc = subprocess.run(cmd, cwd=str(REPO_ROOT), env=env)

    print_scorecard(output_path)
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(main())
