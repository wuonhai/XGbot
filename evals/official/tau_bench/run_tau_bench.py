"""Official `sierra-research/tau-bench` Runner (Retail 115 + Airline 50 = 165 tasks)
routed 100% through our Rust `pi-server` (`POST /complete` -> `pi-ai`).

Both the Agent under test AND tau-bench's official LLM User Simulator execute via our
Rust `pi-server` (`deepseek-chat` over `/responses`), and grading uses tau-bench's
unmodified official `env.calculate_reward()` (database SHA-256 hash + output assertions).

Usage:
  python evals/official/tau_bench/run_tau_bench.py --env retail --limit 3
  python evals/official/tau_bench/run_tau_bench.py --env airline --limit 2
  python evals/official/tau_bench/run_tau_bench.py --env retail --task-ids 0 1 2
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import threading
import time
import types
from pathlib import Path
from typing import Any

OFFICIAL_DIR = Path(__file__).resolve().parents[1]
EVALS_DIR = OFFICIAL_DIR.parent
THIS_DIR = Path(__file__).resolve().parent
if str(OFFICIAL_DIR) not in sys.path:
    sys.path.insert(0, str(OFFICIAL_DIR))
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from download_tau_bench import CACHE_DIR, ensure_venv, fetch_tau_bench, venv_python_path  # noqa: E402

RESULTS_DIR = EVALS_DIR / ".results"


def _maybe_reexec_in_venv() -> None:
    """Re-exec under `evals/.cache/tau-bench-venv` if `pydantic` is not installed in the current Python."""
    try:
        import pydantic  # noqa: F401
        return
    except ImportError:
        pass

    py = ensure_venv()
    if Path(sys.executable).resolve() == py.resolve():
        raise RuntimeError("pydantic missing even inside tau-bench-venv")
    res = subprocess.run([str(py), str(Path(__file__).resolve()), *sys.argv[1:]])
    raise SystemExit(res.returncode)


def _extract_assistant_text(resp: dict[str, Any]) -> str:
    parts: list[str] = []
    for block in resp.get("content") or []:
        if isinstance(block, dict) and block.get("type") == "text":
            parts.append(str(block.get("text", "")))
    return "".join(parts)


def _extract_tool_calls(resp: dict[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for block in resp.get("content") or []:
        if isinstance(block, dict) and block.get("type") == "toolCall":
            out.append(block)
    return out


def _install_litellm_pi_bridge(client: Any, token_bucket: dict[str, Any], bucket_lock: threading.Lock) -> None:
    """Install a lightweight `litellm` shim so tau-bench's official `LLMUserSimulationEnv`
    calls our Rust `pi-server` `POST /complete` with zero external SDK dependencies."""
    from common import now_millis

    class _Msg:
        def __init__(self, content: str) -> None:
            self.role = "assistant"
            self.content = content

        def model_dump(self) -> dict[str, str]:
            return {"role": self.role, "content": self.content}

    class _Choice:
        def __init__(self, content: str) -> None:
            self.message = _Msg(content)

    class _Resp:
        def __init__(self, content: str, cost: float) -> None:
            self.choices = [_Choice(content)]
            self._hidden_params = {"response_cost": cost}

    def _completion(model: str = "", custom_llm_provider: str = "", messages: list[dict[str, Any]] | None = None, **kwargs: Any) -> _Resp:
        sys_parts: list[str] = []
        pi_msgs: list[dict[str, Any]] = []
        for m in messages or []:
            role = m.get("role")
            content = str(m.get("content") or "")
            if role == "system":
                sys_parts.append(content)
            elif role == "user":
                pi_msgs.append({"role": "user", "content": content, "timestamp": now_millis()})
            elif role == "assistant":
                pi_msgs.append(
                    {
                        "role": "assistant",
                        "content": [{"type": "text", "text": content}],
                        "api": client.api,
                        "provider": client.provider,
                        "model": client.model,
                        "usage": {
                            "input": 0,
                            "output": 0,
                            "cacheRead": 0,
                            "cacheWrite": 0,
                            "totalTokens": 0,
                            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0},
                        },
                        "stopReason": "stop",
                        "timestamp": now_millis(),
                    }
                )
        resp = client.complete(
            messages=pi_msgs,
            system_prompt="\n\n".join(sys_parts) if sys_parts else None,
            tools=None,
            temperature=0.0,
            max_tokens=4096,
        )
        text = _extract_assistant_text(resp).strip()
        usage = resp.get("usage") or {}
        cost = float((usage.get("cost") or {}).get("total") or 0.0)
        with bucket_lock:
            token_bucket["user_input_tokens"] += int(usage.get("input") or 0)
            token_bucket["user_cached_tokens"] += int(usage.get("cacheRead") or 0)
            token_bucket["user_output_tokens"] += int(usage.get("output") or 0)
            token_bucket["user_tokens"] += int(usage.get("totalTokens") or 0)
            token_bucket["user_cost"] += cost
        return _Resp(text, cost)

    mod = types.ModuleType("litellm")
    mod.completion = _completion  # type: ignore[attr-defined]
    sys.modules["litellm"] = mod


def _openai_tools_to_pi_tools(tools_info: list[dict[str, Any]]) -> list[dict[str, Any]]:
    pi_tools: list[dict[str, Any]] = []
    for t in tools_info:
        fn = t.get("function") or t
        params = fn.get("parameters") or {"type": "object", "properties": {}}
        pi_tools.append(
            {
                "name": str(fn["name"]),
                "description": str(fn.get("description", "")),
                "parameters": params,
            }
        )
    return pi_tools


def _solve_one_task(
    env: Any,
    client: Any,
    task_index: int,
    max_steps: int,
    token_bucket: dict[str, Any],
) -> dict[str, Any]:
    from common import now_millis
    from tau_bench.types import Action, RESPOND_ACTION_NAME  # type: ignore

    t0 = time.perf_counter()
    reset_res = env.reset(task_index=task_index)
    obs = reset_res.observation

    pi_tools = _openai_tools_to_pi_tools(env.tools_info)
    system_prompt = env.wiki
    messages: list[dict[str, Any]] = [
        {"role": "user", "content": obs, "timestamp": now_millis()}
    ]

    agent_input_tokens = 0
    agent_cached_tokens = 0
    agent_output_tokens = 0
    agent_tokens = 0
    agent_cost = 0.0
    tool_calls_count = 0
    steps_taken = 0
    reward = 0.0
    done = False
    error_msg: str | None = None

    for step in range(max_steps):
        steps_taken = step + 1
        resp = client.complete(
            messages=messages,
            system_prompt=system_prompt,
            tools=pi_tools,
            temperature=0.0,
            max_tokens=8192,
        )
        usage = resp.get("usage") or {}
        agent_input_tokens += int(usage.get("input") or 0)
        agent_cached_tokens += int(usage.get("cacheRead") or 0)
        agent_output_tokens += int(usage.get("output") or 0)
        agent_tokens += int(usage.get("totalTokens") or 0)
        agent_cost += float((usage.get("cost") or {}).get("total") or 0.0)

        if resp.get("stopReason") == "error":
            error_msg = str(resp.get("errorMessage") or "pi-ai error")
            break

        # Append the exact pi_ai::AssistantMessage back into the transcript
        assistant_msg = dict(resp)
        assistant_msg["role"] = "assistant"
        messages.append(assistant_msg)

        tool_calls = _extract_tool_calls(resp)
        if tool_calls:
            # Execute each tool call against official tau-bench env and feed toolResult back
            for tc in tool_calls:
                tc_id = str(tc.get("id", f"tc-{step}"))
                tc_name = str(tc.get("name", ""))
                tc_args = tc.get("arguments") or {}
                if not isinstance(tc_args, dict):
                    tc_args = {}
                tool_calls_count += 1
                env_res = env.step(Action(name=tc_name, kwargs=tc_args))
                reward = float(env_res.reward)
                done = bool(env_res.done)
                messages.append(
                    {
                        "role": "toolResult",
                        "toolCallId": tc_id,
                        "toolName": tc_name,
                        "content": [{"type": "text", "text": str(env_res.observation)}],
                        "isError": False,
                        "timestamp": now_millis(),
                    }
                )
                if done:
                    break
            if done:
                break
        else:
            reply_text = _extract_assistant_text(resp).strip()
            env_res = env.step(Action(name=RESPOND_ACTION_NAME, kwargs={"content": reply_text}))
            reward = float(env_res.reward)
            done = bool(env_res.done)
            if done:
                break
            messages.append({"role": "user", "content": str(env_res.observation), "timestamp": now_millis()})

    if not done:
        # Compute official final reward even if max_steps reached
        try:
            reward = float(env.calculate_reward().reward)
        except Exception:
            pass

    return {
        "task_id": task_index,
        "reward": reward,
        "passed": reward >= 1.0 - 1e-6,
        "done": done,
        "steps": steps_taken,
        "tool_calls": tool_calls_count,
        "agent_input_tokens": agent_input_tokens,
        "agent_cached_tokens": agent_cached_tokens,
        "agent_output_tokens": agent_output_tokens,
        "agent_tokens": agent_tokens,
        "agent_cost": round(agent_cost, 6),
        "latency_ms": int((time.perf_counter() - t0) * 1000),
        "error": error_msg,
    }


def run_tau_bench(
    env_name: str,
    task_ids: list[int] | None = None,
    limit: int | None = None,
    max_steps: int = 24,
    concurrency: int = 1,
    model: str = "deepseek-flash",
    api: str | None = None,
    thinking_level: str | None = None,
    output_path: Path | None = None,
) -> dict[str, Any]:
    if not CACHE_DIR.exists():
        fetch_tau_bench()

    if str(CACHE_DIR) not in sys.path:
        sys.path.insert(0, str(CACHE_DIR))

    from common import PiServerClient

    token_bucket = {
        "user_input_tokens": 0,
        "user_cached_tokens": 0,
        "user_output_tokens": 0,
        "user_tokens": 0,
        "user_cost": 0.0,
    }
    bucket_lock = threading.Lock()
    started = time.perf_counter()

    with PiServerClient(model=model, api=api, thinking_level=thinking_level, tools_mode="none") as client:
        _install_litellm_pi_bridge(client, token_bucket, bucket_lock)
        from tau_bench.envs import get_env  # type: ignore

        probe_env = get_env(
            env_name,
            user_strategy="llm",
            user_model=client.model,
            user_provider=client.provider,
            task_split="test",
            task_index=0,
        )
        total_available = len(probe_env.tasks)
        if task_ids:
            selected_ids = list(task_ids)
        else:
            end = min(limit, total_available) if limit is not None else total_available
            selected_ids = list(range(end))

        health = client.health
        print(
            f"[tau-bench] Evaluating {len(selected_ids)}/{total_available} official `{env_name}` test tasks "
            f"via Rust pi-server POST /complete (model={health.get('model')}, api={health.get('api')}, "
            f"thinking={health.get('thinking_level')}, concurrency={concurrency}, max_steps={max_steps})...",
            flush=True,
        )

        results_by_id: dict[int, dict[str, Any]] = {}
        print_lock = threading.Lock()
        done_count = 0
        pass_count = 0

        def _worker(idx: int) -> dict[str, Any]:
            local_env = get_env(
                env_name,
                user_strategy="llm",
                user_model=client.model,
                user_provider=client.provider,
                task_split="test",
                task_index=idx,
            )
            return _solve_one_task(local_env, client, idx, max_steps=max_steps, token_bucket=token_bucket)

        if concurrency <= 1:
            for idx in selected_ids:
                r = _solve_one_task(probe_env, client, idx, max_steps=max_steps, token_bucket=token_bucket)
                results_by_id[idx] = r
                done_count += 1
                if r["passed"]:
                    pass_count += 1
                status = "PASS" if r["passed"] else "FAIL"
                print(
                    f"  [{done_count:>3}/{len(selected_ids)}] task={idx:<3} {status}  reward={r['reward']:.1f}  "
                    f"steps={r['steps']:>2}  tools={r['tool_calls']:>2}  lat={r['latency_ms']/1000.0:>5.1f}s  "
                    f"tokens={r['agent_tokens']:>6}" + (f"  err={r['error']}" if r["error"] else ""),
                    flush=True,
                )
        else:
            with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
                futs = {pool.submit(_worker, idx): idx for idx in selected_ids}
                for fut in concurrent.futures.as_completed(futs):
                    idx = futs[fut]
                    r = fut.result()
                    with print_lock:
                        results_by_id[idx] = r
                        done_count += 1
                        if r["passed"]:
                            pass_count += 1
                        status = "PASS" if r["passed"] else "FAIL"
                        rate = 100.0 * pass_count / done_count if done_count else 0.0
                        print(
                            f"  [{done_count:>3}/{len(selected_ids)}] task={idx:<3} {status} ({pass_count}/{done_count}={rate:.1f}%) "
                            f"steps={r['steps']:>2} tools={r['tool_calls']:>2} lat={r['latency_ms']/1000.0:>5.1f}s "
                            f"tok={r['agent_tokens']:>6}" + (f" err={r['error']}" if r["error"] else ""),
                            flush=True,
                        )

        results = [results_by_id[idx] for idx in selected_ids]

    wall_s = time.perf_counter() - started
    passed = sum(1 for r in results if r["passed"])
    total = len(results)
    pass_rate = (100.0 * passed / total) if total else 0.0
    agent_input_tokens = sum(r["agent_input_tokens"] for r in results)
    agent_cached_tokens = sum(r["agent_cached_tokens"] for r in results)
    agent_output_tokens = sum(r["agent_output_tokens"] for r in results)
    agent_tokens = sum(r["agent_tokens"] for r in results)
    agent_cost = sum(r["agent_cost"] for r in results)
    rust_errors = sum(1 for r in results if r.get("error"))
    tot_in = agent_input_tokens + token_bucket["user_input_tokens"]
    tot_cr = agent_cached_tokens + token_bucket["user_cached_tokens"]
    cache_hit = (tot_cr / (tot_in + tot_cr)) if (tot_in + tot_cr) > 0 else 0.0

    print("\n" + "=" * 96)
    print(
        f"Official tau-bench (`{env_name}`) Scorecard — model={health.get('model')}, "
        f"api={health.get('api')}, thinking={health.get('thinking_level')}"
    )
    print("=" * 96)
    print(
        f"Passed: {passed}/{total} ({pass_rate:.1f}%) | Errors: {rust_errors} | "
        f"KV Cache Hit: {cache_hit * 100:.1f}% | Wall: {wall_s:.1f}s | "
        f"Agent: {agent_tokens:,} tok (${agent_cost:.5f}) | "
        f"User-sim: {token_bucket['user_tokens']:,} tok (${token_bucket['user_cost']:.5f}) | "
        f"Total Cost: ${agent_cost + token_bucket['user_cost']:.5f}"
    )
    print("=" * 96)

    summary = {
        "benchmark": f"tau_bench_official_{env_name}",
        "env": env_name,
        "model": health.get("model") or model,
        "api": health.get("api") or api,
        "thinking_level": health.get("thinking_level"),
        "total_available_tasks": total_available,
        "passed": passed,
        "total": total,
        "pass_rate": round(pass_rate, 2),
        "rust_errors": rust_errors,
        "agent_input_tokens": agent_input_tokens,
        "agent_cached_tokens": agent_cached_tokens,
        "agent_output_tokens": agent_output_tokens,
        "agent_tokens": agent_tokens,
        "agent_cost_usd": round(agent_cost, 6),
        "user_sim_input_tokens": token_bucket["user_input_tokens"],
        "user_sim_cached_tokens": token_bucket["user_cached_tokens"],
        "user_sim_output_tokens": token_bucket["user_output_tokens"],
        "user_sim_tokens": token_bucket["user_tokens"],
        "user_sim_cost_usd": round(token_bucket["user_cost"], 6),
        "total_cost_usd": round(agent_cost + token_bucket["user_cost"], 6),
        "cache_hit_ratio": round(cache_hit, 6),
        "wall_s": round(wall_s, 2),
        "results": results,
    }
    if output_path is not None:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"[tau-bench] Saved report -> {output_path}")
    return summary


def main() -> int:
    _maybe_reexec_in_venv()
    parser = argparse.ArgumentParser(description="Run Official sierra-research/tau-bench via Rust pi-server POST /complete")
    parser.add_argument("--env", choices=["retail", "airline"], default="retail", help="Official tau-bench domain (default: retail)")
    parser.add_argument("--model", default="deepseek-flash", help="Model ID (default: deepseek-flash)")
    parser.add_argument("--api", default=None, help="Optional API override (default: pi-server default anthropic-messages)")
    parser.add_argument("--thinking", default=None, help="Optional thinking level override (default: pi-server default high)")
    parser.add_argument("--concurrency", type=int, default=1, help="Concurrent tasks (default: 1)")
    parser.add_argument("--limit", type=int, default=None, help="Max tasks from start of test split (e.g. --limit 3)")
    parser.add_argument("--task-ids", nargs="+", type=int, default=None, help="Explicit test task indices")
    parser.add_argument("--max-steps", type=int, default=24, help="Max agent turns per task (default: 24)")
    parser.add_argument(
        "--output",
        default=None,
        help="Output JSON report path (default: evals/.results/tau_bench_<env>.json)",
    )
    args = parser.parse_args()
    out = Path(args.output) if args.output else (RESULTS_DIR / f"tau_bench_{args.env}.json")
    run_tau_bench(
        env_name=args.env,
        task_ids=args.task_ids,
        limit=args.limit,
        max_steps=args.max_steps,
        concurrency=args.concurrency,
        model=args.model,
        api=args.api,
        thinking_level=args.thinking,
        output_path=out,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
