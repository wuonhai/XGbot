# Official Terminal-Bench Adapter (`PiServerTerminalBenchAgent`)

Runs the official [Terminal-Bench](https://github.com/laude-institute/terminal-bench) Docker benchmark suite against XGbot's compiled Rust `pi-server` binary (`bash` + `read`/`write`/`edit`/`grep`/`find`/`ls` executed natively inside each task container).

## Prerequisites

1. **Docker Desktop** running on Windows (or Docker Engine on Linux/macOS).
2. **Terminal-Bench CLI** installed in a Python environment:
   ```powershell
   uv tool install terminal-bench
   # or: uv pip install terminal-bench
   ```
3. **Linux `pi-server` binary** compiled for containers (since Terminal-Bench tasks run in Linux Docker containers):
   ```powershell
   docker run --rm -v "${PWD}:/work" -w /work rust:1.86-bookworm `
     cargo build --release -p pi-server --bin pi-server --target-dir target-linux
   $env:PI_SERVER_LINUX_BIN = (Resolve-Path .\target-linux\release\pi-server).Path
   ```

## Run Official Terminal-Bench (`tb run`)

```powershell
$env:DEEPSEEK_API_KEY = [Environment]::GetEnvironmentVariable('DEEPSEEK_API_KEY','Machine')
$env:PYTHONPATH = (Resolve-Path .).Path

# Smoke test on 3 official Terminal-Bench tasks
tb run `
  --dataset-name terminal-bench-core `
  --dataset-version 0.1.1 `
  --agent-import-path evals.official.terminal_bench.pi_agent_adapter:PiServerTerminalBenchAgent `
  --n-tasks 3 `
  --n-concurrent 2

# Full official Terminal-Bench Core run (80 tasks)
tb run `
  --dataset-name terminal-bench-core `
  --dataset-version 0.1.1 `
  --agent-import-path evals.official.terminal_bench.pi_agent_adapter:PiServerTerminalBenchAgent `
  --n-concurrent 4
```
