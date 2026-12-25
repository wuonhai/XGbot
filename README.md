# XGbot

<p align="center">
  <strong>A pure-Go, single-binary personal AI Agent workbench and durable HTTP/SSE runtime.</strong>
</p>

<p align="center">
  <img alt="Go" src="https://img.shields.io/badge/Go-1.27+-00ADD8?logo=go&logoColor=white" />
  <img alt="Frontend" src="https://img.shields.io/badge/Web%20UI-Zero--Build%20ESM%20%2B%20OpenBlocks-111827" />
  <img alt="Protocol" src="https://img.shields.io/badge/Protocols-REST%20%2B%20SSE%20%2B%20MCP-2563EB" />
  <img alt="Tests" src="https://img.shields.io/badge/Tests-174%20Go%20%2B%2058%20JS%20%2B%2025%20E2E-16A34A" />
</p>

**XGbot** is a self-hosted personal Agent workbench and long-horizon execution runtime built with **pure Go on the backend** and **zero-build native ES modules on the frontend**. It unifies multi-provider streaming inference, crash-recoverable turn/step execution, prefix-stable KV-cache context management, two-stage long-term memory, human-in-the-loop governance, scheduled automation, MCP extensibility, and interactive generative UI inside one lightweight local binary.

> The current `main` branch hosts the pure-Go architecture.

---

## Key Capabilities

### 1. Single-Binary Production Delivery & Zero-Rebuild Dev Mode
- **Embedded Production Assets**: By default, `//go:embed` bundles the entire Web UI into a single executable with pre-compressed Brotli (`.br`) sidecars, lazy stdlib Gzip negotiation, `Vary: Accept-Encoding`, and RFC 9110 strong `ETag` / `304 Not Modified` caching—no Node.js runtime or reverse proxy required.
- **Instant Live-Reload Frontend Mode**: Pass `--web-dir ./web` (or set `XGBOT_WEB_DIR=./web`) to serve frontend files directly from disk via `os.DirFS` with `Cache-Control: no-store`. Edits to HTML, CSS, or ES modules—including newly added modules—take effect on a standard browser refresh (`F5`) with zero Go rebuilds or server restarts.

### 2. Interactive Generative UI & Safe Visualization Runtime
- **Streaming Interactive Components**: Renders live interactive panels (sliders, multi-column data tables, tabs, charts, KPI cards, and forms) through an isolated OpenBlocks worker pool with pre-warmed standby workers, mid-stream interactivity, cross-block reactive state, and durable per-attempt state restoration (`(turn, step, attempt)`).
- **Per-Card Multi-Format Export**: Each interactive card exposes a top-right export menu for **CSV**, **SVG**, **2× PNG**, and **offline standalone HTML** (with theme token resolution and script stripping). Markdown tables automatically distinguish narrative comparison tables from structured numeric datasets, offering cleaned CSV downloads only for real data tables.
- **Optional Networkless HTML Sandbox**: Supports opt-in `html-widget` rendering inside a strict `sandbox="allow-scripts"` iframe with dedicated `connect-src 'none'` CSP isolation, validated draft-only prompt handoff, and a one-click downgrade switch.

### 3. Modern IM-Style Agent Workbench
- **Adaptive Wide-Canvas Reading Experience**: Centered responsive canvas across ultrawide, laptop, tablet, and mobile viewports with zero horizontal overflow, transparent inline thinking & step-progress indicators, smooth visual-center turn staging with bidirectional `↑/↓` anchor jumping, a right-edge turn-indexed Wave minimap rail, and a clean out-of-bubble footer combining token telemetry and quick actions on one aligned row.
- **Unified Multi-Task Workspace**: Single continuous timeline paired with topic extraction and cross-day recall, concurrent background task cards, mid-run steering (`/steer`, `/interrupt`, `/follow-up`), cron/one-shot schedules, and configurable workspace bot profiles.

### 4. Durable Turn/Step Execution & Prefix-Stable Context Engine
- **Crash-Recoverable Execution Ledger**: Every prompt opens a durable `Turn` and records each model call, frozen input, tool intent, and outcome in a sibling `.run.jsonl` journal alongside append-only tree-structured JSONL sessions and O(1) self-healing `.jsonl.idx.json` sidecar indexes. Supports cooperative `/pause`, explicit `/resume`, `RunBudget` caps, and `LoopGuard` cycle detection.
- **Multi-Layer Context & KV-Cache Governance**: Designed end-to-end for high prompt-prefix cache hit rates across long-running tool loops:
  1. **Frozen Static Prefix**: Byte-stable system prompt, lexicographically sorted tool schemas, daily date context paired with an on-demand `current_time` tool, and diff-gated working-directory reminders.
  2. **L1 Disk Spill**: Automatically spills oversized tool outputs to session-scoped OS temp storage without polluting the workspace.
  3. **L2 Pressure-Gated Batch Pruning**: Trims aged large tool outputs in batches only when context utilization crosses pressure thresholds.
  4. **L3 Warm-Cache Compaction Deferral & Shrink Gate**: Defers unnecessary rewrites while caches are warm, preserves prefix alignment during compaction, and rejects non-shrinking summaries.
  5. **In-Process Subagent Delegation**: Isolated child sessions (`subagent` tool) inherit parent reasoning depth and return compact summaries so heavy document/data work never bloats the main thread.

### 5. Two-Stage Long-Term Memory Engine
- **Single-Writer File Architecture (`<sessions_dir>/memory/`)**:
  - **Stage 1 (Turn-End Capture)**: Tool-less post-turn observation capture appends durable user preferences, facts, and corrections to `inbox/`, automatically skipping trivial turns.
  - **Stage 2 (Threshold-Gated Consolidation)**: Periodically reconciles accumulated observations into curated Markdown `topics/`, a bounded `MEMORY.md` index (≤ 120 lines / 8 KB), cold-topic archives (`archive/`), and a **14-day tombstone ledger** that prevents forgotten facts from being re-created.
- **Cache-Safe Recall & Minimalist UI**: Freezes `<workspace_memory>` into the first-turn system prefix for full KV-cache reuse, pairs it with on-demand `memory_read`, `memory_remember`, and `search_transcripts` tools, and exposes a clean natural-language memory panel in Settings (add, search, read, one-click forget).

### 6. Defense-in-Depth Security & Human-in-the-Loop Controls
- **Granular Permission Modes & Floating HITL Cards**: Switch per session between `default`, `strict`, and `yolo` policies, approve/reject/edit gated tool calls via floating confirmation cards (`/confirm`), and answer model clarifications through ephemeral `ask_user` prompt bubbles with recommended option badges, `1–8`/`Esc` shortcuts, and per-session draft persistence.
- **Hardened Runtime Boundaries**: Credential path fencing blocks agent reads/writes to `.xgbot/config.toml` and secret stores while redacting sensitive tokens from tool output; shell tools run two-stage pre-spawn screening against destructive commands; `web_fetch` enforces SSRF filtering and marks remote content untrusted; and all governance events are recorded in a tamper-evident SHA-256 hash-chained audit ledger (`/audit`, `/audit/verify`).

---

## Architecture Overview

```mermaid
flowchart LR
    UI["Web UI (Zero-Build ESM + OpenBlocks)"] <-- "HTTP / SSE" --> HTTP["HTTP Router & Embed/DirFS Server (internal/server)"]
    HTTP --> SESS["ManagedSession & Turn/Step Journal"]
    SESS --> AGENT["Stateful Agent Loop & HITL Gate (internal/agent)"]
    AGENT --> AI["Streaming AI SDK: Anthropic / OpenAI / DeepSeek (internal/ai)"]
    AGENT --> TOOLS["Built-in Tools / Subagent / MCP (internal/tools)"]
    SESS --> MEM["Two-Stage Memory Engine & Cron Scheduler"]
    SESS --> STORE["Tree JSONL Sessions, .run.jsonl & SHA-256 Audit Ledger (internal/session)"]
```

---

## Quick Start

### Prerequisites

- **Go** `1.27+` (see [`go.mod`](go.mod))
- **Node.js** `20+` *(optional — only needed to run frontend unit tests or regenerate `.br` sidecars)*
- **Python 3 + `uv` + Chrome/Edge** *(optional — only needed to run the Playwright browser E2E suite)*

### 1. Configure Providers & API Keys

Copy [`config.example.toml`](config.example.toml) to `.xgbot/config.toml` (workspace-scoped) or `~/.xgbot/config.toml` (user-global), or set an environment variable directly. Config auto-discovery checks `--config` / `XGBOT_CONFIG` → `<cwd>/.xgbot/config.toml` → `~/.xgbot/config.toml`.

```powershell
# Option A: Quick start with environment variable (defaults to DeepSeek Anthropic-compatible endpoint, 400K/128K)
$env:DEEPSEEK_API_KEY = "sk-..."

# Option B: Copy the multi-provider template (DeepSeek, OpenAI, Anthropic, or local OpenAI-compatible gateways)
New-Item -ItemType Directory -Force .xgbot | Out-Null
Copy-Item config.example.toml .xgbot/config.toml
```

To connect external MCP servers, copy [`mcp.example.toml`](mcp.example.toml) to `.xgbot/mcp.toml` and pass `--mcp-config .xgbot/mcp.toml`.

> Providers can also be switched, edited, or hot-reloaded at runtime from the Web UI model selector or via `/providers` endpoints across Anthropic Messages, OpenAI Responses, and OpenAI Completions streaming APIs. Plaintext keys are never exposed to the Web UI.

### 2. Build & Run

#### Single-Binary Production Mode (Embedded UI)

```powershell
go build -o xgbot.exe ./cmd/xgbot
.\xgbot.exe --port 3000 --enable-web-tools
```

#### Live Frontend Development Mode (Disk Serving, Zero Go Rebuilds)

```powershell
# Build once (or whenever backend Go code changes)
go build -o xgbot.exe ./cmd/xgbot

# Serve web/ live from disk — edit web/* and press F5 in the browser
.\xgbot.exe --web-dir .\web --port 3000 --enable-web-tools
```

Open in your browser:
- Workbench: `http://127.0.0.1:3000/`
- Offline Interactive Replay (zero model tokens): `http://127.0.0.1:3000/#demo`

---

## CLI Reference

| Flag | Environment Variable | Default | Description |
| --- | --- | --- | --- |
| `--host` | `PI_SERVER_HOST` | `127.0.0.1` | Bind host address |
| `--port` | `PI_SERVER_PORT` | `3000` | Bind TCP port |
| `--cwd` | `PI_CWD` | Current directory | Workspace root directory |
| `--web-dir` | `XGBOT_WEB_DIR` | *(embedded)* | Serve Web UI live from a local directory (`no-store` dev mode) |
| `--config` | `XGBOT_CONFIG` | Auto-discovered `.xgbot/config.toml` | Path to provider configuration TOML |
| `--sessions-dir` | `PI_SESSIONS_DIR` | `<cwd>/.xgbot/sessions` | Directory for JSONL sessions, memory, tasks, and audit ledger |
| `--provider` / `--model` / `--api` / `--base-url` | `PI_PROVIDER`, etc. | `deepseek` / `deepseek-flash` / `anthropic-messages` | Default model and protocol overrides |
| `--thinking` | `PI_THINKING_LEVEL` | `high` | Reasoning effort: `off\|minimal\|low\|medium\|high\|xhigh\|max` |
| `--tools` | — | `all` | Built-in toolset mode: `read_only\|coding\|all\|none` |
| `--enable-web-tools` | `PI_ENABLE_WEB_TOOLS` | `false` | Enable native `web_search` and `web_fetch` tools |
| `--confirm-tool` | — | *(none)* | Tool names requiring explicit HITL approval (repeatable or comma-separated) |
| `--memory` / `--no-memory` | — | Enabled | Toggle the two-stage long-term memory system |
| `--memory-file` | — | *(none)* | Opt-in static read-only workspace notes relative to `--cwd` (≤ 64 KiB) |
| `--skill-dir` | — | Auto-discovers `skills/` | Additional `SKILL.md` search directory (repeatable) |
| `--mcp-config` | — | *(none)* | Trusted TOML file defining external MCP servers |
| `--cors-origin` | `PI_CORS_ORIGINS` | Same-origin only | Allowed cross-origin browser `Origin` entries |

---

## Repository Structure

```text
XGbot/
├── cmd/xgbot/                 # Binary entrypoint, HTTP/SSE server lifecycle, graceful shutdown
├── config.example.toml        # Multi-provider TOML configuration template (copy to .xgbot/config.toml)
├── mcp.example.toml           # Trusted MCP server TOML template (stdio & HTTP transports)
├── internal/
│   ├── ai/                    # Multi-protocol streaming SDK (Anthropic / OpenAI Responses & Completions), SSE & retries
│   ├── agent/                 # Stateful agent loop, parallel/serial tool execution, steering queues & lifecycle hooks
│   ├── tools/                 # Pure-Go tools (read, write, edit, grep, find, ls, shell, ask_user, search_transcripts, web, current_time, tool_hub)
│   ├── session/               # Tree JSONL persistence, O(1) index sidecars, multi-layer compaction, skill loader & subagent runtime
│   └── server/                # HTTP/SSE router, turn/step checkpoints, HITL gates, two-stage memory, timeline/topics/schedules/bot, MCP, secret guard & audit ledger
├── web/                       # Zero-build ES module Web UI & //go:embed manifest
│   ├── ui/                    # OpenBlocks adapter, pre-warmed worker pool, multi-format exporter, sandboxed widget host & state store
│   └── vendor/openblocks/     # Bundled OpenBlocks runtime and pre-compressed Brotli (.br) assets
├── skills/                    # Built-in domain skills (document-office, finance-bookkeeping)
├── tests/browser/             # 25-check Playwright E2E functional & performance regression suite
├── evals/                     # Promptfoo regression suite & official benchmark adapters (BFCL, τ-bench, FLE, MemoryAgentBench)
└── docs/                      # Architecture and protocol design specifications
```

---

## Built-in Tools & Extensibility

With `--tools all --enable-web-tools` and memory enabled, the primary agent mounts **15** canonically sorted tools:

- **Files & Execution**: `read`, `write`, `edit`, `ls`, `find`, `grep`, `bash` *(Git Bash / PowerShell compatible on Windows, native shell on Unix, guarded by pre-spawn destructive command screening)*
- **Web & Time**: `web_search` *(5 QPS rate-limited)*, `web_fetch` *(SSRF-protected with untrusted-content boundary)*, `current_time` *(cache-friendly on-demand clock)*
- **Orchestration & Memory**: `subagent` *(isolated delegation with built-in `document` preset)*, `ask_user` *(interactive user clarification card)*, `memory_read`, `memory_remember`, `search_transcripts`
- **Extensibility**: On-demand catalog scaling via `tool_hub`, external MCP servers via `--mcp-config`, and declarative `SKILL.md` domain skills auto-loaded from `skills/`.

---

## HTTP / SSE API Surface

| Domain | Endpoints | Purpose |
| --- | --- | --- |
| **System & Discovery** | `GET /health`, `GET /tools`, `GET /skills`, `GET /extensions` | Runtime health (including `web_mode`), tool schemas, loaded skills & extensions |
| **Provider Profiles** | `GET /providers`, `PUT /providers/active`, `PUT/DELETE /providers/{id}`, `POST /providers/reload` | Multi-provider switching & config hot-reload (redacted summaries only) |
| **Sessions & Streaming** | `GET/POST /sessions`, `GET/DELETE /sessions/{id}`, `POST /sessions/{id}/prompt`, `POST /complete` | Session lifecycle, SSE agent streaming & stateless completion |
| **Control & Recovery** | `POST /sessions/{id}/{pause,resume,steer,interrupt,follow-up,abort,confirm,compact,branch}`, `GET /sessions/{id}/{tree,turns,context,inbox}` | Safe pause/resume, HITL approvals, mid-run steering, compaction & tree branching |
| **UI State & Files** | `GET/PUT/DELETE /sessions/{id}/ui-state`, `PUT /sessions/{id}/permission-mode`, `GET /files/download` | Durable interactive component state, per-session permissions & safe file downloads |
| **Long-Term Memory** | `GET /memories/overview`, `POST /memories/inbox`, `DELETE /memories/inbox/{id}`, `DELETE /memories/topics/{slug}`, `POST /memories/consolidate` | Memory overview, quick capture, tombstone-backed forgetting & consolidation |
| **Workspace & Audit** | `GET/PUT /timeline`, `GET/POST /tasks`, `GET /topics`, `GET/POST/PATCH/DELETE /schedules`, `GET/PUT /bot`, `GET /audit`, `GET /audit/verify` | Timeline, concurrent tasks, topics, cron schedules, bot profile & SHA-256 chain verification |

---

## Verification & Testing

All core suites run deterministically offline with zero external API keys required:

```powershell
# 1. Go static analysis & race-checked unit/integration tests (5 packages, 174 top-level tests)
go vet ./...
go test -race -count=1 ./...

# 2. Native ES module frontend unit tests (58 tests)
node --test web/*.test.mjs web/ui/*.test.mjs

# 3. Full browser E2E & performance benchmark suite (25 checks: OpenBlocks, CSP, layout, memory, HITL, export)
go build -o xgbot.exe ./cmd/xgbot
$env:CHROME_PATH = "C:\Program Files\Google\Chrome\Application\chrome.exe"
uv run --with playwright python tests/browser/intelligent_ui_e2e_perf.py --bin .\xgbot.exe
```

---

## Documentation

- [Web Chat & Execution Trace](docs/web-chat.md)
- [Interactive UI & Rendering Strategy](docs/intelligent-ui.md)
- [Timeline, Tasks & Snapshot Recovery](docs/timeline-and-recovery.md)
- [Turn/Step Recovery Protocol](docs/turn-step-recovery.md)
- [Long-Term Memory Architecture](docs/memory-engineering.md)
- [Context Engineering & Caching](docs/context-engineering.md)
- [Run Budgets & Cooperative Pause](docs/run-budget.md)
- [LoopGuard & Batch Interruption](docs/loop-guard.md)
- [Extension Runtime](docs/extension-runtime.md)

---

## License

Released under the [MIT License](LICENSE).
