"""Shared XGbot HTTP client for official benchmark adapters (BFCL, tau-bench, FLE, MemoryAgentBench)."""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

EVALS_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = EVALS_DIR.parent
DEFAULT_BIN_NAME = "xgbot.exe" if os.name == "nt" else "xgbot"
DEFAULT_SERVER_BIN = Path(os.environ.get("XGBOT_BIN") or (REPO_ROOT / DEFAULT_BIN_NAME))


def resolve_deepseek_api_key() -> str | None:
    """Resolve DEEPSEEK_API_KEY from process env or Windows User/Machine registry without printing it."""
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


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def now_millis() -> int:
    return int(time.time() * 1000)


class PiServerClient:
    """Context manager spawning an isolated `xgbot` binary and calling `POST /complete`."""

    def __init__(
        self,
        server_bin: Path = DEFAULT_SERVER_BIN,
        provider: str = "deepseek",
        model: str = "deepseek-flash",
        api: str | None = None,
        base_url: str | None = None,
        thinking_level: str | None = None,
        tools_mode: str = "none",
    ) -> None:
        self.server_bin = server_bin
        self.provider = provider
        self.model = model
        self.api = api or "anthropic-messages"
        self._explicit_api = api
        self.base_url_upstream = base_url
        self.thinking_level = thinking_level
        self.tools_mode = tools_mode
        self._tmp_root: Path | None = None
        self._proc: subprocess.Popen[bytes] | None = None
        self.base_url: str = ""
        self.health: dict[str, Any] = {}

    def __enter__(self) -> "PiServerClient":
        api_key = resolve_deepseek_api_key()
        if not api_key:
            raise RuntimeError("DEEPSEEK_API_KEY not found in process or Windows User/Machine env")
        if not self.server_bin.exists():
            raise RuntimeError(f"Compiled xgbot binary not found at {self.server_bin} (run: go build -o {DEFAULT_BIN_NAME} ./cmd/xgbot)")

        self._tmp_root = Path(tempfile.mkdtemp(prefix="xgbot-official-"))
        cwd_dir = self._tmp_root / "cwd"
        sess_dir = self._tmp_root / "sessions"
        cwd_dir.mkdir(parents=True, exist_ok=True)
        sess_dir.mkdir(parents=True, exist_ok=True)

        port = pick_free_port()
        self.base_url = f"http://127.0.0.1:{port}"

        cmd = [
            str(self.server_bin),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--cwd",
            str(cwd_dir),
            "--sessions-dir",
            str(sess_dir),
            "--tools",
            self.tools_mode,
            "--provider",
            self.provider,
            "--model",
            self.model,
        ]
        if self._explicit_api:
            cmd.extend(["--api", self._explicit_api])
        if self.base_url_upstream:
            cmd.extend(["--base-url", self.base_url_upstream])
        if self.thinking_level:
            cmd.extend(["--thinking", self.thinking_level])
        env = os.environ.copy()
        env["DEEPSEEK_API_KEY"] = api_key

        self._proc = subprocess.Popen(
            cmd,
            cwd=str(cwd_dir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.health = self._wait_for_health(timeout_s=20.0)
        if self.health.get("api"):
            self.api = str(self.health["api"])
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._proc is not None and self._proc.poll() is None:
            try:
                self._proc.terminate()
                self._proc.wait(timeout=3.0)
            except Exception:
                try:
                    self._proc.kill()
                    self._proc.wait(timeout=3.0)
                except Exception:
                    pass
        if self._proc is not None:
            for stream in (self._proc.stdout, self._proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass
        if self._tmp_root is not None and self._tmp_root.exists():
            for attempt in range(5):
                try:
                    shutil.rmtree(self._tmp_root)
                    break
                except OSError:
                    if attempt == 4:
                        shutil.rmtree(self._tmp_root, ignore_errors=True)
                    else:
                        time.sleep(0.15)

    def _http_json(self, method: str, path: str, body: dict[str, Any] | None = None, timeout: float = 120.0) -> dict[str, Any]:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
        headers = {"Accept": "application/json"}
        if data is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(f"{self.base_url}{path}", data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as e:
            err_body = e.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"HTTP {e.code} on {method} {path}: {err_body}") from e

    def _wait_for_health(self, timeout_s: float = 20.0) -> dict[str, Any]:
        deadline = time.monotonic() + timeout_s
        last_err = ""
        while time.monotonic() < deadline:
            if self._proc is not None and self._proc.poll() is not None:
                stderr_txt = ""
                if self._proc.stderr is not None:
                    stderr_txt = self._proc.stderr.read().decode("utf-8", errors="replace")
                raise RuntimeError(f"pi-server exited prematurely (code={self._proc.returncode}): {stderr_txt}")
            try:
                h = self._http_json("GET", "/health", timeout=2.0)
                if h.get("status") == "ok":
                    return h
            except Exception as exc:
                last_err = str(exc)
            time.sleep(0.1)
        raise RuntimeError(f"Timed out waiting for pi-server /health: {last_err}")

    def complete(
        self,
        messages: list[dict[str, Any]],
        system_prompt: str | None = None,
        tools: list[dict[str, Any]] | None = None,
        temperature: float | None = 0.0,
        max_tokens: int | None = 4096,
        retries: int = 2,
    ) -> dict[str, Any]:
        """Call Rust `pi-server` `POST /complete` (powered by `pi_ai::complete_simple`)."""
        body: dict[str, Any] = {
            "messages": messages,
        }
        if system_prompt is not None:
            body["system_prompt"] = system_prompt
        if tools is not None:
            body["tools"] = tools
        if temperature is not None:
            body["temperature"] = temperature
        if max_tokens is not None:
            body["max_tokens"] = max_tokens

        last_resp: dict[str, Any] = {}
        for attempt in range(retries + 1):
            try:
                resp = self._http_json("POST", "/complete", body, timeout=180.0)
            except Exception as exc:
                if attempt < retries:
                    time.sleep(2.0 * (attempt + 1))
                    continue
                return {
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": f"transport_error: {exc}",
                    "usage": {},
                }
            last_resp = resp
            usage = resp.get("usage") or {}
            tot = int(usage.get("totalTokens") or 0)
            if resp.get("stopReason") == "error" and tot == 0 and attempt < retries:
                time.sleep(2.0 * (attempt + 1))
                continue
            return resp
        return last_resp
