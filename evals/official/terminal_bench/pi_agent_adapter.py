"""Official Terminal-Bench Custom Agent Adapter for XGbot's Rust `pi-server`.

Integrates `pi-server` directly with the official `terminal-bench` harness (`tb run`):
1. Copies a prebuilt Linux `pi-server` binary (e.g. `target/x86_64-unknown-linux-musl/release/pi-server`)
   into the Terminal-Bench task Docker container at `/usr/local/bin/pi-server`.
2. Launches `pi-server --host 127.0.0.1 --port 18765 --cwd /app --tools all` inside the container
   (where `pi-tools` automatically mounts native Linux `bash`, `read`, `write`, `edit`, `grep`, `find`, `ls`).
3. Creates a session (`POST /sessions`) and streams the task instruction (`POST /sessions/{id}/prompt`)
   via an in-container Python stdlib SSE driver, capturing real `turn_end` token counts.
4. Returns Terminal-Bench's `AgentResult(total_input_tokens=..., total_output_tokens=...)` so the
   official container test suite (`run-tests.sh`) grades the task deterministically.

See `evals/official/terminal_bench/README.md` for exact Docker + `tb run` instructions.
"""

from __future__ import annotations

import json
import os
import shlex
from pathlib import Path
from typing import Any

try:
    from terminal_bench.agents.base_agent import AgentResult, BaseAgent  # type: ignore
    from terminal_bench.terminal.tmux_session import TmuxSession  # type: ignore
except ImportError:
    # Allow importing/syntax-checking this adapter even before `pip install terminal-bench`
    class AgentResult:  # type: ignore[no-redef]
        def __init__(self, total_input_tokens: int = 0, total_output_tokens: int = 0) -> None:
            self.total_input_tokens = total_input_tokens
            self.total_output_tokens = total_output_tokens

    class BaseAgent:  # type: ignore[no-redef]
        @staticmethod
        def name() -> str:
            return "base"

    TmuxSession = Any  # type: ignore[misc,assignment]


IN_CONTAINER_DRIVER = r'''
import http.client
import json
import os
import subprocess
import sys
import time
import urllib.request

INSTRUCTION_PATH = "/tmp/pi_tb_instruction.txt"
METRICS_PATH = "/tmp/pi_tb_metrics.json"
HOST = "127.0.0.1"
PORT = 18765
BASE = f"http://{HOST}:{PORT}"

instruction = open(INSTRUCTION_PATH, encoding="utf-8").read()
cwd = os.getcwd()

proc = subprocess.Popen(
    [
        "/usr/local/bin/pi-server",
        "--host", HOST,
        "--port", str(PORT),
        "--cwd", cwd,
        "--sessions-dir", "/tmp/pi_tb_sessions",
        "--tools", "all",
    ],
    cwd=cwd,
    stdout=open("/tmp/pi_server.log", "wb"),
    stderr=subprocess.STDOUT,
)

def http_json(method, path, body=None, timeout=60):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(BASE + path, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode("utf-8"))

try:
    for _ in range(150):
        try:
            if http_json("GET", "/health", timeout=2).get("status") == "ok":
                break
        except Exception:
            time.sleep(0.1)
    else:
        raise RuntimeError("pi-server failed to become healthy inside container")

    sess = http_json("POST", "/sessions", {"name": "terminal-bench-task"})
    sid = sess["id"]

    conn = http.client.HTTPConnection(HOST, PORT, timeout=600)
    conn.request(
        "POST",
        f"/sessions/{sid}/prompt",
        body=json.dumps({"message": instruction}).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "text/event-stream"},
    )
    resp = conn.getresponse()
    if resp.status != 200:
        raise RuntimeError(f"prompt HTTP {resp.status}: {resp.read().decode('utf-8', 'replace')}")

    total_in = 0
    total_out = 0
    turns = 0
    ev_name = None
    data_lines = []

    def process_ev(name, raw):
        global total_in, total_out, turns
        if not raw.strip():
            return False
        obj = json.loads(raw)
        et = name or obj.get("type")
        if et == "turn_end":
            turns += 1
            u = (obj.get("message") or {}).get("usage") or {}
            total_in += int(u.get("input") or 0) + int(u.get("cacheRead") or 0) + int(u.get("cacheWrite") or 0)
            total_out += int(u.get("output") or 0)
        elif et in ("agent_end", "error"):
            return True
        return False

    while True:
        line_b = resp.readline()
        if not line_b:
            break
        line = line_b.decode("utf-8", "replace").rstrip("\r\n")
        if line == "":
            if data_lines:
                stop = process_ev(ev_name, "\n".join(data_lines))
                ev_name = None
                data_lines = []
                if stop:
                    break
            continue
        if line.startswith("event:"):
            ev_name = line[6:].strip()
        elif line.startswith("data:"):
            data_lines.append(line[5:].lstrip(" "))
    conn.close()

    with open(METRICS_PATH, "w", encoding="utf-8") as f:
        json.dump({"total_input_tokens": total_in, "total_output_tokens": total_out, "turns": turns}, f)
finally:
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except Exception:
        proc.kill()
'''


class PiServerTerminalBenchAgent(BaseAgent):
    """Official Terminal-Bench BaseAgent backed by XGbot's Rust `pi-server`."""

    def __init__(
        self,
        pi_server_linux_bin: str | None = None,
        model: str = "deepseek-chat",
        provider: str = "deepseek",
        api: str = "openai-responses",
        base_url: str = "https://api.deepseek.com",
        **kwargs: Any,
    ) -> None:
        super().__init__(**kwargs)
        self.pi_server_linux_bin = Path(
            pi_server_linux_bin
            or os.environ.get(
                "PI_SERVER_LINUX_BIN",
                "target/x86_64-unknown-linux-musl/release/pi-server",
            )
        )
        self.model = model
        self.provider = provider
        self.api = api
        self.base_url = base_url

    @staticmethod
    def name() -> str:
        return "xgbot-pi-server"

    def perform_task(
        self,
        instruction: str,
        session: TmuxSession,
        logging_dir: Path | None = None,
    ) -> AgentResult:
        if not self.pi_server_linux_bin.exists():
            raise FileNotFoundError(
                f"Linux pi-server binary not found at {self.pi_server_linux_bin}. "
                "Build it with: cargo build --release --target x86_64-unknown-linux-musl -p pi-server --bin pi-server "
                "(or inside Docker rust:1.86 image) and set PI_SERVER_LINUX_BIN."
            )

        api_key = os.environ.get("DEEPSEEK_API_KEY", "").strip()
        if not api_key:
            raise RuntimeError("DEEPSEEK_API_KEY environment variable is required.")

        # 1. Stage Linux binary, task instruction, and stdlib SSE driver inside the task container
        session.copy_to_container(
            paths=[self.pi_server_linux_bin],
            container_dir="/usr/local/bin",
            container_filename="pi-server",
        )
        session.send_keys(["chmod +x /usr/local/bin/pi-server", "Enter"], block=True)

        tmp_dir = logging_dir or Path.cwd()
        inst_file = tmp_dir / "pi_tb_instruction.txt"
        drv_file = tmp_dir / "pi_tb_driver.py"
        inst_file.write_text(instruction, encoding="utf-8")
        drv_file.write_text(IN_CONTAINER_DRIVER, encoding="utf-8")

        session.copy_to_container(paths=[inst_file], container_dir="/tmp", container_filename="pi_tb_instruction.txt")
        session.copy_to_container(paths=[drv_file], container_dir="/tmp", container_filename="pi_tb_driver.py")

        # 2. Execute driver inside container with provider env vars
        env_prefix = (
            f"DEEPSEEK_API_KEY={shlex.quote(api_key)} "
            f"PI_PROVIDER={shlex.quote(self.provider)} "
            f"PI_MODEL={shlex.quote(self.model)} "
            f"PI_API={shlex.quote(self.api)} "
            f"PI_BASE_URL={shlex.quote(self.base_url)}"
        )
        session.send_keys(
            [f"{env_prefix} python3 /tmp/pi_tb_driver.py", "Enter"],
            block=True,
            max_timeout_sec=600,
        )

        # 3. Read real token usage recorded by the driver
        raw_metrics = session.container.exec_run("cat /tmp/pi_tb_metrics.json").output.decode("utf-8", "replace")
        try:
            metrics = json.loads(raw_metrics)
        except json.JSONDecodeError:
            metrics = {}

        return AgentResult(
            total_input_tokens=int(metrics.get("total_input_tokens") or 0),
            total_output_tokens=int(metrics.get("total_output_tokens") or 0),
        )
