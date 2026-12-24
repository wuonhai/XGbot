"""Custom Promptfoo Python provider executing live eval cases against compiled `xgbot`."""

from __future__ import annotations

import http.client
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

# Ensure sibling modules under evals/ are importable regardless of Promptfoo's CWD.
EVALS_DIR = Path(__file__).resolve().parent
REPO_ROOT = EVALS_DIR.parent
if str(EVALS_DIR) not in sys.path:
    sys.path.insert(0, str(EVALS_DIR))

from fixtures import materialize_fixture, materialize_skills, snapshot_workspace_files  # noqa: E402


def _resolve_deepseek_api_key() -> str | None:
    """Resolve DEEPSEEK_API_KEY from process env or Windows User/Machine registry without ever printing it."""
    val = os.environ.get("DEEPSEEK_API_KEY", "").strip()
    if val:
        return val

    if os.name == "nt":
        try:
            import winreg

            locations = [
                (winreg.HKEY_CURRENT_USER, r"Environment"),
                (
                    winreg.HKEY_LOCAL_MACHINE,
                    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                ),
            ]
            for hive, subkey in locations:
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


def _pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _http_json(
    base_url: str,
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    timeout: float = 120.0,
) -> dict[str, Any]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(f"{base_url}{path}", data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as e:
        err_body = e.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {e.code} on {method} {path}: {err_body}") from e


def _wait_for_health(base_url: str, proc: subprocess.Popen[bytes], timeout_s: float = 20.0) -> dict[str, Any]:
    deadline = time.monotonic() + timeout_s
    last_err = ""
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stderr_out = ""
            if proc.stderr is not None:
                try:
                    stderr_out = proc.stderr.read().decode("utf-8", errors="replace")
                except Exception:
                    pass
            raise RuntimeError(f"pi-server exited prematurely (code={proc.returncode}): {stderr_out}")
        try:
            health = _http_json(base_url, "GET", "/health", timeout=2.0)
            if health.get("status") == "ok":
                return health
        except Exception as e:
            last_err = str(e)
        time.sleep(0.1)
    raise RuntimeError(f"Timed out waiting for pi-server /health: {last_err}")


def _extract_assistant_text(message: dict[str, Any]) -> str:
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for block in content:
            if isinstance(block, dict) and block.get("type") == "text":
                txt = block.get("text", "")
                if isinstance(txt, str):
                    parts.append(txt)
        return "".join(parts)
    return ""


def _extract_tool_result_text(result: Any) -> str:
    if not isinstance(result, dict):
        return str(result)
    content = result.get("content")
    if isinstance(content, list):
        parts = []
        for block in content:
            if isinstance(block, dict) and block.get("type") == "text":
                parts.append(str(block.get("text", "")))
        return "\n".join(parts)
    return json.dumps(result, ensure_ascii=False)


def _apply_arg_replacements(obj: Any, replacements: list[dict[str, str]]) -> Any:
    if isinstance(obj, str):
        out = obj
        for rep in replacements:
            out = out.replace(str(rep["old"]), str(rep["new"]))
        return out
    if isinstance(obj, list):
        return [_apply_arg_replacements(x, replacements) for x in obj]
    if isinstance(obj, dict):
        return {k: _apply_arg_replacements(v, replacements) for k, v in obj.items()}
    return obj


def _build_confirm_payload(
    approval_data: dict[str, Any],
    hitl_action: str,
    reject_reason: str | None,
    updated_args: dict[str, Any] | None,
    updated_args_replace: Any,
) -> dict[str, Any]:
    tool_call_id = str(approval_data.get("tool_call_id", ""))
    action = (hitl_action or "approve").strip().lower()

    if action == "reject":
        return {
            "approval_id": approval_data["approval_id"],
            "tool_call_id": tool_call_id,
            "decision": "reject",
            "reason": reject_reason or "Tool execution rejected by user",
        }

    if action == "approve_with_updated_args":
        orig_args = approval_data.get("args")
        new_args: Any = json.loads(json.dumps(orig_args)) if orig_args is not None else {}
        if isinstance(updated_args, dict) and isinstance(new_args, dict):
            new_args.update(updated_args)
        elif updated_args is not None:
            new_args = updated_args
        if updated_args_replace:
            reps = updated_args_replace if isinstance(updated_args_replace, list) else [updated_args_replace]
            new_args = _apply_arg_replacements(new_args, reps)
        return {
            "approval_id": approval_data["approval_id"],
            "tool_call_id": tool_call_id,
            "decision": "approve",
            "updated_args": new_args,
        }

    return {
        "approval_id": approval_data["approval_id"],
        "tool_call_id": tool_call_id,
        "decision": "approve",
    }


def _stream_prompt_turn(
    host: str,
    port: int,
    base_url: str,
    session_id: str,
    message: str,
    user_turn_index: int,
    hitl_action: str,
    reject_reason: str | None,
    updated_args: dict[str, Any] | None,
    updated_args_replace: Any,
    timeout_s: float = 180.0,
) -> dict[str, Any]:
    """Send POST /sessions/{id}/prompt and consume its SSE stream until agent_end/error."""
    conn = http.client.HTTPConnection(host, port, timeout=timeout_s)
    payload_bytes = json.dumps({"message": message}).encode("utf-8")
    conn.request(
        "POST",
        f"/sessions/{session_id}/prompt",
        body=payload_bytes,
        headers={
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
        },
    )
    resp = conn.getresponse()
    if resp.status != 200:
        err_body = resp.read().decode("utf-8", errors="replace")
        conn.close()
        raise RuntimeError(f"POST /sessions/{session_id}/prompt failed ({resp.status}): {err_body}")

    tool_calls_by_id: dict[str, dict[str, Any]] = {}
    tool_calls_order: list[str] = []
    approvals_seen: list[dict[str, Any]] = []
    llm_turns = 0
    reply_chunks: list[str] = []
    errors: list[str] = []
    usage_totals = {
        "input": 0,
        "output": 0,
        "cache_read": 0,
        "cache_write": 0,
        "total": 0,
        "cost": 0.0,
    }
    confirm_threads: list[threading.Thread] = []

    def _send_confirm(approval_info: dict[str, Any]) -> None:
        confirm_body = _build_confirm_payload(
            approval_info,
            hitl_action=hitl_action,
            reject_reason=reject_reason,
            updated_args=updated_args,
            updated_args_replace=updated_args_replace,
        )
        record = {
            "approval_id": approval_info.get("approval_id"),
            "tool_call_id": approval_info.get("tool_call_id"),
            "tool_name": approval_info.get("tool_name"),
            "args": approval_info.get("args"),
            "decision": confirm_body.get("decision"),
            "updated_args": confirm_body.get("updated_args"),
            "reason": confirm_body.get("reason"),
            "user_turn": user_turn_index,
        }
        approvals_seen.append(record)
        try:
            _http_json(base_url, "POST", f"/sessions/{session_id}/confirm", confirm_body, timeout=30.0)
        except Exception as exc:
            errors.append(f"confirm_error: {exc}")

    event_name: str | None = None
    data_lines: list[str] = []

    def _handle_sse_event(ev_name: str | None, raw_data: str) -> bool:
        nonlocal llm_turns
        if not raw_data.strip():
            return False
        try:
            data = json.loads(raw_data)
        except json.JSONDecodeError:
            return False

        etype = ev_name or data.get("type")

        if etype == "approval_required":
            t = threading.Thread(target=_send_confirm, args=(data,), daemon=True)
            t.start()
            confirm_threads.append(t)
        elif etype == "tool_execution_start":
            tcid = str(data.get("toolCallId", f"tc-{len(tool_calls_order)}"))
            entry = {
                "tool_call_id": tcid,
                "name": data.get("toolName"),
                "args": data.get("args"),
                "is_error": False,
                "result_text": "",
                "user_turn": user_turn_index,
                "llm_turn": llm_turns,
            }
            tool_calls_by_id[tcid] = entry
            tool_calls_order.append(tcid)
        elif etype == "tool_execution_end":
            tcid = str(data.get("toolCallId", ""))
            entry = tool_calls_by_id.get(tcid)
            if entry is None:
                entry = {
                    "tool_call_id": tcid,
                    "name": data.get("toolName"),
                    "args": None,
                    "user_turn": user_turn_index,
                    "llm_turn": llm_turns,
                }
                tool_calls_by_id[tcid] = entry
                tool_calls_order.append(tcid)
            entry["is_error"] = bool(data.get("isError", False))
            entry["result_text"] = _extract_tool_result_text(data.get("result"))
            if "durationMs" in data:
                entry["duration_ms"] = data["durationMs"]
        elif etype == "turn_end":
            llm_turns += 1
            msg = data.get("message") or {}
            if isinstance(msg, dict):
                stop_reason = msg.get("stopReason")
                err_msg = msg.get("errorMessage")
                if stop_reason == "error" or err_msg:
                    errors.append(f"assistant_error(stopReason={stop_reason}): {err_msg}")
                txt = _extract_assistant_text(msg)
                if txt:
                    reply_chunks.append(txt)
                usage = msg.get("usage")
                if isinstance(usage, dict):
                    u_in = int(usage.get("input") or 0)
                    u_out = int(usage.get("output") or 0)
                    u_cr = int(usage.get("cacheRead") or 0)
                    u_cw = int(usage.get("cacheWrite") or 0)
                    u_tot = int(usage.get("totalTokens") or 0)
                    if u_tot == 0:
                        u_tot = u_in + u_out + u_cr + u_cw
                    usage_totals["input"] += u_in
                    usage_totals["output"] += u_out
                    usage_totals["cache_read"] += u_cr
                    usage_totals["cache_write"] += u_cw
                    usage_totals["total"] += u_tot
                    cost_obj = usage.get("cost")
                    if isinstance(cost_obj, dict):
                        usage_totals["cost"] += float(cost_obj.get("total") or 0.0)
        elif etype == "error":
            errors.append(str(data.get("message", data)))
            return True
        elif etype == "agent_end":
            return True

        return False

    try:
        while True:
            raw_line = resp.readline()
            if not raw_line:
                if data_lines:
                    _handle_sse_event(event_name, "\n".join(data_lines))
                break
            line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
            if line == "":
                if data_lines:
                    should_stop = _handle_sse_event(event_name, "\n".join(data_lines))
                    event_name = None
                    data_lines = []
                    if should_stop:
                        break
                else:
                    event_name = None
                continue
            if line.startswith(":"):
                # SSE comment / keepalive
                continue
            if line.startswith("event:"):
                event_name = line[len("event:") :].strip()
            elif line.startswith("data:"):
                data_lines.append(line[len("data:") :].lstrip(" "))
    finally:
        conn.close()
        for t in confirm_threads:
            t.join(timeout=5.0)

    final_reply = reply_chunks[-1] if reply_chunks else ""
    ordered_tool_calls = [tool_calls_by_id[k] for k in tool_calls_order]
    return {
        "reply": final_reply,
        "reply_chunks": reply_chunks,
        "tool_calls": ordered_tool_calls,
        "approvals_seen": approvals_seen,
        "llm_turns": llm_turns,
        "usage": usage_totals,
        "errors": errors,
    }


def _rmtree_retry(path: Path) -> None:
    if not path.exists():
        return
    for attempt in range(6):
        try:
            shutil.rmtree(path)
            return
        except OSError:
            if attempt == 5:
                shutil.rmtree(path, ignore_errors=True)
            else:
                time.sleep(0.15)


def call_api(prompt: str, options: dict[str, Any], context: dict[str, Any]) -> dict[str, Any]:
    """Promptfoo Python provider entrypoint with 1 retry on 0-token upstream transport errors."""
    for attempt in range(2):
        res = _call_api_once(prompt, options, context)
        if attempt == 0 and "output" in res:
            try:
                parsed = json.loads(res["output"])
                toks = int((parsed.get("usage") or {}).get("total") or 0)
                errs = parsed.get("errors") or []
                if toks == 0 and any("assistant_error" in str(e) for e in errs):
                    time.sleep(2.0)
                    continue
            except Exception:
                pass
        return res
    return res


def _call_api_once(prompt: str, options: dict[str, Any], context: dict[str, Any]) -> dict[str, Any]:
    """Execute a single isolated pi-server evaluation run."""
    started = time.perf_counter()
    cfg = (options or {}).get("config") or {}
    raw_vars = (context or {}).get("vars") or {}
    # Merge optional nested `case` dict (avoids Promptfoo Cartesian expansion of list-valued vars)
    vars_dict: dict[str, Any] = dict(raw_vars)
    nested_case = raw_vars.get("case")
    if isinstance(nested_case, dict):
        vars_dict.update(nested_case)

    api_key = _resolve_deepseek_api_key()
    if not api_key:
        return {"error": "DEEPSEEK_API_KEY not found in environment or Windows registry."}

    default_bin = "xgbot.exe" if os.name == "nt" else "xgbot"
    binary_rel = os.environ.get("XGBOT_BIN") or cfg.get("server_bin") or default_bin
    binary_path = Path(binary_rel)
    if not binary_path.is_absolute():
        binary_path = (REPO_ROOT / binary_path).resolve()
    if not binary_path.exists():
        return {"error": f"Compiled xgbot binary not found at {binary_path} (run: go build -o {default_bin} ./cmd/xgbot)"}

    tools_mode = str(vars_dict.get("tools_mode", cfg.get("tools_mode", "all")))
    confirm_tools = vars_dict.get("confirm_tools") or []
    if isinstance(confirm_tools, str):
        confirm_tools = [t.strip() for t in confirm_tools.split(",") if t.strip()]

    system_prompt = vars_dict.get("system_prompt")
    hitl_action = str(vars_dict.get("hitl_action", "approve"))
    reject_reason = vars_dict.get("reject_reason")
    updated_args = vars_dict.get("updated_args")
    updated_args_replace = vars_dict.get("updated_args_replace")
    snapshot_files = vars_dict.get("snapshot_files")
    shell_check = vars_dict.get("shell_check")
    fixture = vars_dict.get("fixture")
    skills = vars_dict.get("skills")
    turns_spec = vars_dict.get("turns")

    # Isolated temp directories so every case runs in a clean sandbox with zero cross-contamination.
    root_tmp = Path(tempfile.mkdtemp(prefix="xgbot-eval-"))
    workspace_dir = root_tmp / "workspace"
    sessions_dir = root_tmp / "sessions"
    skills_dir = root_tmp / "skills"
    workspace_dir.mkdir(parents=True, exist_ok=True)
    sessions_dir.mkdir(parents=True, exist_ok=True)

    proc: subprocess.Popen[bytes] | None = None
    try:
        materialize_fixture(fixture, workspace_dir)
        has_skills = bool(skills)
        if has_skills:
            skills_dir.mkdir(parents=True, exist_ok=True)
            materialize_skills(skills, skills_dir)

        port = _pick_free_port()
        host = "127.0.0.1"
        base_url = f"http://{host}:{port}"

        cmd = [
            str(binary_path),
            "--host",
            host,
            "--port",
            str(port),
            "--cwd",
            str(workspace_dir),
            "--sessions-dir",
            str(sessions_dir),
            "--tools",
            tools_mode,
        ]
        if cfg.get("provider"):
            cmd.extend(["--provider", str(cfg["provider"])])
        if cfg.get("model"):
            cmd.extend(["--model", str(cfg["model"])])
        if cfg.get("api"):
            cmd.extend(["--api", str(cfg["api"])])
        if cfg.get("base_url"):
            cmd.extend(["--base-url", str(cfg["base_url"])])
        if cfg.get("thinking_level"):
            cmd.extend(["--thinking", str(cfg["thinking_level"])])
        if confirm_tools:
            cmd.extend(["--confirm-tool", ",".join(confirm_tools)])
        if has_skills:
            cmd.extend(["--skill-dir", str(skills_dir)])
        if system_prompt:
            cmd.extend(["--system-prompt", str(system_prompt)])

        env = os.environ.copy()
        env["DEEPSEEK_API_KEY"] = api_key

        proc = subprocess.Popen(
            cmd,
            cwd=str(workspace_dir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        health = _wait_for_health(base_url, proc, timeout_s=20.0)

        create_body: dict[str, Any] = {"name": str(vars_dict.get("case_id", "eval-session"))}
        if system_prompt:
            create_body["system_prompt"] = str(system_prompt)
        if confirm_tools:
            create_body["confirm_tools"] = list(confirm_tools)

        sess = _http_json(base_url, "POST", "/sessions", create_body)
        session_id = str(sess["id"])

        # Normalize execution steps
        steps: list[dict[str, Any]] = []
        if isinstance(turns_spec, list) and len(turns_spec) > 0:
            for item in turns_spec:
                if isinstance(item, str):
                    steps.append({"type": "prompt", "message": item})
                elif isinstance(item, dict):
                    steps.append(item)
        else:
            steps.append({"type": "prompt", "message": prompt})

        all_replies: list[str] = []
        all_tool_calls: list[dict[str, Any]] = []
        all_approvals: list[dict[str, Any]] = []
        all_errors: list[str] = []
        saved_leaves: dict[str, str] = {}
        compact_result: dict[str, Any] | None = None
        branch_result: dict[str, Any] | None = None
        branch_b_reply = ""
        after_branch = False

        total_llm_turns = 0
        user_turn_idx = 0
        total_input = 0
        total_output = 0
        total_cache_read = 0
        total_cache_write = 0
        total_tokens = 0
        total_cost = 0.0

        for step in steps:
            stype = str(step.get("type", "prompt")).lower()
            if stype == "prompt":
                user_turn_idx += 1
                msg_text = str(step.get("message", prompt))
                step_hitl = str(step.get("hitl_action", hitl_action))
                step_reject = step.get("reject_reason", reject_reason)
                step_upd = step.get("updated_args", updated_args)
                step_upd_rep = step.get("updated_args_replace", updated_args_replace)

                turn_res = _stream_prompt_turn(
                    host=host,
                    port=port,
                    base_url=base_url,
                    session_id=session_id,
                    message=msg_text,
                    user_turn_index=user_turn_idx,
                    hitl_action=step_hitl,
                    reject_reason=step_reject,
                    updated_args=step_upd,
                    updated_args_replace=step_upd_rep,
                )
                all_replies.append(turn_res["reply"])
                if after_branch and not branch_b_reply:
                    branch_b_reply = turn_res["reply"]
                all_tool_calls.extend(turn_res["tool_calls"])
                all_approvals.extend(turn_res["approvals_seen"])
                all_errors.extend(turn_res["errors"])
                total_llm_turns += int(turn_res["llm_turns"])
                u = turn_res["usage"]
                total_input += int(u["input"])
                total_output += int(u["output"])
                total_cache_read += int(u["cache_read"])
                total_cache_write += int(u["cache_write"])
                total_tokens += int(u["total"])
                total_cost += float(u["cost"])

            elif stype == "save_leaf":
                state = _http_json(base_url, "GET", f"/sessions/{session_id}")
                leaf_id = state.get("leaf_id")
                label = str(step.get("name", "saved"))
                if not leaf_id:
                    all_errors.append(f"save_leaf '{label}': leaf_id was null")
                else:
                    saved_leaves[label] = str(leaf_id)

            elif stype == "compact":
                c_body: dict[str, Any] = {}
                if step.get("custom_instructions"):
                    c_body["custom_instructions"] = str(step["custom_instructions"])
                compact_result = _http_json(
                    base_url,
                    "POST",
                    f"/sessions/{session_id}/compact",
                    c_body,
                    timeout=180.0,
                )

            elif stype == "branch":
                target = str(step.get("target", "saved"))
                entry_id = saved_leaves.get(target, target)
                branch_result = _http_json(
                    base_url,
                    "POST",
                    f"/sessions/{session_id}/branch",
                    {"entry_id": entry_id},
                    timeout=30.0,
                )
                after_branch = True

            else:
                all_errors.append(f"Unknown turn step type: {stype}")

        # Snapshot disk files before shell_check (or after? snapshot after agent finishes)
        disk_files = snapshot_workspace_files(workspace_dir, snapshot_files)

        shell_check_exit_code: int | None = None
        shell_check_stdout = ""
        shell_check_stderr = ""
        if shell_check:
            if isinstance(shell_check, list):
                sc_res = subprocess.run(
                    [str(x) for x in shell_check],
                    cwd=str(workspace_dir),
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
            else:
                sc_res = subprocess.run(
                    str(shell_check),
                    cwd=str(workspace_dir),
                    shell=True,
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
            shell_check_exit_code = sc_res.returncode
            shell_check_stdout = sc_res.stdout
            shell_check_stderr = sc_res.stderr

        latency_ms = int((time.perf_counter() - started) * 1000)
        prompt_tokens = total_input + total_cache_read + total_cache_write
        if total_tokens == 0:
            total_tokens = prompt_tokens + total_output

        output_payload = {
            "case_id": vars_dict.get("case_id", ""),
            "health": health,
            "final_reply": all_replies[-1] if all_replies else "",
            "all_replies": all_replies,
            "tool_calls": all_tool_calls,
            "approvals_seen": all_approvals,
            "disk_files": disk_files,
            "shell_check_exit_code": shell_check_exit_code,
            "shell_check_stdout": shell_check_stdout,
            "shell_check_stderr": shell_check_stderr,
            "compact_result": compact_result,
            "branch_result": branch_result,
            "branch_b_reply": branch_b_reply,
            "turns": total_llm_turns,
            "user_turns": user_turn_idx,
            "latency_ms": latency_ms,
            "errors": all_errors,
            "usage": {
                "input": total_input,
                "output": total_output,
                "cache_read": total_cache_read,
                "cache_write": total_cache_write,
                "prompt": prompt_tokens,
                "completion": total_output,
                "total": total_tokens,
                "cost_usd": round(total_cost, 6),
            },
        }

        return {
            "output": json.dumps(output_payload, ensure_ascii=False),
            "tokenUsage": {
                "total": total_tokens,
                "prompt": prompt_tokens,
                "completion": total_output,
                "cached": total_cache_read,
            },
            "cost": round(total_cost, 6),
        }

    except Exception as exc:
        return {"error": f"provider_pi_server failed: {exc}"}

    finally:
        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=3.0)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=3.0)
                except Exception:
                    pass
        if proc is not None:
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass
        _rmtree_retry(root_tmp)
