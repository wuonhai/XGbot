# XGbot

<p align="center">
  <strong>A self-hosted personal AI agent for work and everyday life.</strong>
</p>

<p align="center">
  <img alt="XGbot v2.1.0" src="https://img.shields.io/badge/XGbot-v2.1.0-2563EB" />
  <img alt="Go 1.26+" src="https://img.shields.io/badge/Go-1.26+-00ADD8?logo=go&logoColor=white" />
  <img alt="Frontend" src="https://img.shields.io/badge/Web%20UI-Zero--Build%20ESM%20%2B%20OpenBlocks-111827" />
  <img alt="Protocol" src="https://img.shields.io/badge/Protocols-REST%20%2B%20SSE%20%2B%20MCP-2563EB" />
  <a href="#verification--testing"><img alt="Test suites" src="https://img.shields.io/badge/Tests-Go%20%2B%20Node.js%20%2B%20Playwright-16A34A" /></a>
</p>

**XGbot** runs a web chat, an HTTP/SSE API and a scheduler in one Go binary. Use a shared timeline to pick up earlier conversations, run tasks in parallel and review tool calls. SQLite keeps the conversation and execution history on your machine. The embedded web UI uses native ES modules and requires no frontend build.

[Quick start](#quick-start) · [Recovery guide](docs/turn-step-recovery.md) · [API](#http--sse-api-surface) · [Tests](#verification--testing)

## What's new in v2.1.0

- **One inbox for mid-run messages.** The agent now pulls directly from the session Journal. At each new model step it takes at most one eligible message, in priority order `/interrupt`, `/steer`, then `/follow-up`. Messages of the same kind keep their arrival order. Follow-ups wait for the current tool loop to finish.
- **Recoverable delivery.** SQLite commits the original user message, the session branch position, the inbox ID and the frozen model input in one transaction. A crash before commit leaves the message pending. After commit, retries reuse the saved input without consuming another message.
- **Interactive cards remember their settings.** OpenBlocks saves numeric and boolean controls per session, turn, step and attempt. Reloading restores saved values. Regenerating a step starts a fresh attempt. A stale edit to the same field returns HTTP 409 so another tab's change is preserved.

> **Upgrading from v2.0**
>
> Some interrupted sessions may have delivered a follow-up without recording its `inboxId`. It can be delivered again on resume. Check `GET /sessions/{id}/inbox`, earlier answers and tool receipts before resuming work with external effects. See the [recovery guide](docs/turn-step-recovery.md#运行中追加指令).

---

## Key Capabilities

### Conversations and scheduled work

The timeline brings together chat history, topic recall, background task cards and scheduled runs. Open a task to see its progress, review tool requests or add instructions. One-time and recurring schedules run while the server is online, even with the browser closed.

### Interactive answers

OpenBlocks renders tables, charts, tabs and sliders while answers stream. Export charts as CSV, SVG, 2× PNG or standalone HTML. Optional HTML widgets run in sandboxed iframes with network access blocked. A widget can suggest a draft for you to review.

### Execution and recovery

Each prompt starts a turn. The Journal records each step's input, model answer, tool intents and results. You can pause and resume a turn, limit its [run budget](docs/run-budget.md) or intervene when [LoopGuard](docs/loop-guard.md) detects repeated work. Review uncertain external operations before retrying them.

### Context and memory

XGbot keeps the prompt prefix stable across tool calls, moves oversized outputs to temporary files and compacts older context as space runs low. Isolated subagents can return summaries to the main conversation.

Long-term memory lives in Markdown. After a turn, XGbot can capture preferences and corrections, then consolidate observations into topics and a bounded `MEMORY.md` index. Search, add or forget notes in Settings. A 14-day record of deletions helps keep forgotten facts from reappearing.

### Approvals and access

Choose `default` or `strict` for each session. Review gated tool calls in the chat, reply to `ask_user` prompts and manage built-in and MCP connectors in the assistant panel. XGbot protects credential paths, screens shell commands and marks remote content as untrusted. Use `/audit` and `/audit/verify` to inspect and verify the hash-chained audit ledger.

---

## Architecture Overview

```mermaid
flowchart LR
    UI["Web UI"] <-->|HTTP / SSE| HTTP["Go server"]
    HTTP -->|prompt or resume| SESS["Managed session"]
    HTTP -->|interrupt, steer, follow-up| J["Turn/step Journal and inbox"]
    SESS --> AGENT["Agent loop"]
    AGENT -->|pull at step boundary| J
    AGENT --> AI["Model providers"]
    AGENT --> TOOLS["Tools, approvals and MCP"]
    J -->|checkpoints and delivery| DB[("SQLite WAL")]
    SESS -->|session tree| DB
    HTTP -->|OpenBlocks settings| DB
    SESS --> MEM["Markdown memory"]
```

By default, `.xgbot/xgbot.db` holds the session tree, Journal, search index and card settings. The database sits next to the sessions directory unless you set `--db`. Memory notes and the audit ledger live under `.xgbot/sessions/`. Keep this data private and stop the server before copying the workspace for a backup.

---

## Quick Start

### Prerequisites

- **Go** `1.26+` (see [`go.mod`](go.mod))
- **Node.js** `20+` *(optional — only needed to run frontend unit tests or regenerate `.br` sidecars)*
- **Python 3 + Playwright + Chromium, Chrome or Edge** *(optional for browser tests, examples use `uv`)*

### 1. Configure Providers & API Keys

Copy [`config.example.toml`](config.example.toml) to `.xgbot/config.toml` (workspace-scoped) or `~/.xgbot/config.toml` (user-global), or set an environment variable directly. Config auto-discovery checks `--config` / `XGBOT_CONFIG` → `<cwd>/.xgbot/config.toml` → `~/.xgbot/config.toml`.

```powershell
# Option A: Quick start with environment variable (defaults to DeepSeek Anthropic-compatible endpoint, 400K/128K)
$env:DEEPSEEK_API_KEY = "sk-..."

# Option B: Copy the multi-provider template (DeepSeek, OpenAI, Anthropic, or local OpenAI-compatible gateways)
New-Item -ItemType Directory -Force .xgbot | Out-Null
Copy-Item config.example.toml .xgbot/config.toml
```

To connect external MCP servers, copy [`mcp.example.toml`](mcp.example.toml) to `.xgbot/mcp.toml`, edit the trusted server definitions, pass `--mcp-config .xgbot/mcp.toml` and enable each connector in the assistant panel.

> Providers can also be switched, edited, or hot-reloaded at runtime from Settings → 模型配置 or via `/providers` endpoints across Anthropic Messages, OpenAI Responses, and OpenAI Completions streaming APIs. Plaintext keys are never exposed to the Web UI.

### 2. Build & Run

#### Embedded UI

The binary includes the UI and precompressed OpenBlocks assets. The server negotiates Brotli or gzip and supports conditional requests with `ETag`.

On macOS or Linux, set `DEEPSEEK_API_KEY` in your shell or use a configured provider profile.

```sh
go build -o xgbot ./cmd/xgbot
./xgbot --port 3000
```

On Windows, use PowerShell.

```powershell
go build -o xgbot.exe ./cmd/xgbot
.\xgbot.exe --port 3000
```

Open the [workbench](http://127.0.0.1:3000/). Add `--enable-web-tools` to use DeepSeek web search and fetch with a configured key. To exercise approvals and interactive cards offline, run the [browser suite](#verification--testing) with its local model fixture.

#### Frontend development

Use `--web-dir` to serve files from disk with `Cache-Control: no-store`. Refresh the browser after editing HTML, CSS or JavaScript.

```powershell
# Build once (or whenever backend Go code changes)
go build -o xgbot.exe ./cmd/xgbot

# Serve web/ live from disk — edit web/* and press F5 in the browser
.\xgbot.exe --web-dir .\web --port 3000 --enable-web-tools
```

---

## CLI Reference

| Flag | Environment Variable | Default | Description |
| --- | --- | --- | --- |
| `--host` | `PI_SERVER_HOST` | `127.0.0.1` | Bind host address |
| `--port` | `PI_SERVER_PORT` | `3000` | Bind TCP port |
| `--cwd` | `PI_CWD` | Current directory | Workspace root directory |
| `--web-dir` | `XGBOT_WEB_DIR` | *(embedded)* | Serve Web UI live from a local directory (`no-store` dev mode) |
| `--config` | `XGBOT_CONFIG` | Auto-discovered `.xgbot/config.toml` | Path to provider configuration TOML |
| `--sessions-dir` | `PI_SESSIONS_DIR` | `<cwd>/.xgbot/sessions` | Directory for workspace data, memory and the audit ledger |
| `--db` | — | `<parent of sessions-dir>/xgbot.db` | SQLite database for sessions, Journal records, card settings and search |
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
│   ├── agent/                 # Model loop, step input pull, parallel/serial tool execution & lifecycle hooks
│   ├── tools/                 # Pure-Go tools (read, write, edit, grep, find, ls, shell, ask_user, search_transcripts, web, current_time, tool_hub)
│   ├── session/               # Conversation tree, context compaction, skill loader & subagent runtime
│   ├── store/                 # SQLite WAL, atomic inbox delivery, OpenBlocks state & FTS5 search
│   └── server/                # HTTP/SSE router, turn/step checkpoints, HITL gates, two-stage memory, timeline/topics/schedules/bot, MCP, secret guard & audit ledger
├── web/                       # Zero-build ES module Web UI & //go:embed manifest
│   ├── ui/                    # OpenBlocks adapter, pre-warmed worker pool, multi-format exporter, sandboxed widget host & state store
│   └── vendor/openblocks/     # Bundled OpenBlocks runtime and pre-compressed Brotli (.br) assets
├── skills/                    # Built-in domain skills (document-office, finance-bookkeeping)
├── tests/browser/             # Playwright functional and performance checks plus timeline, schedule and bot suites
├── evals/                     # Promptfoo regression suite & official benchmark adapters (BFCL, τ-bench, FLE, MemoryAgentBench)
└── docs/                      # Architecture and protocol design specifications
```

---

## Built-in Tools & Extensibility

Available tools depend on the selected tool mode, provider credentials, memory settings and enabled connectors. Use `GET /tools` to inspect the server's tool catalog.

| Category | Tools |
| --- | --- |
| Files and shell | `read`, `write`, `edit`, `ls`, `find`, `grep`, `bash` |
| Web and time | `web_search`, `web_fetch`, `current_time` |
| Delegation and clarification | `subagent`, `advisor`, `ask_user` |
| Memory and recall | `memory_read`, `memory_remember`, `search_transcripts` |

Extend the catalog with `tool_hub`, trusted MCP servers and `SKILL.md` files under `skills/`.

---

## HTTP / SSE API Surface

| Domain | Endpoints | Purpose |
| --- | --- | --- |
| **System & Discovery** | `GET /health`, `GET /tools`, `GET /skills`, `GET /extensions` | Runtime health (including `web_mode`), tool schemas, loaded skills & extensions |
| **Provider Profiles** | `GET /providers`, `PUT /providers/active`, `PUT /providers/roles`, `PUT/DELETE /providers/{id}`, `POST /providers/reload` | Active provider, optional fast and advisor models, configuration reload |
| **Sessions & Streaming** | `GET/POST /sessions`, `GET/DELETE /sessions/{id}`, `POST /sessions/{id}/prompt`, `POST /complete` | Session lifecycle, SSE agent streaming & stateless completion |
| **Control & Recovery** | `POST /sessions/{id}/{pause,resume,steer,interrupt,follow-up,abort,confirm,compact,branch}`, `GET /sessions/{id}/{tree,turns,context,inbox}` | Safe pause/resume, HITL approvals, mid-run steering, compaction & tree branching |
| **UI State & Files** | `GET/PUT/DELETE /sessions/{id}/ui-state`, `PUT /sessions/{id}/permission-mode`, `GET /files/download` | Durable interactive component state, per-session permissions & safe file downloads |
| **Long-Term Memory** | `GET /memories/overview`, `POST /memories/inbox`, `DELETE /memories/inbox/{id}`, `DELETE /memories/topics/{slug}`, `POST /memories/consolidate` | Memory overview, quick capture, tombstone-backed forgetting & consolidation |
| **Workspace** | `GET/PUT /timeline`, `POST /tasks`, `GET /tasks/{id}`, `GET /tasks/{id}/brief`, `GET /topics`, `GET/PUT /bot` | Timeline, task briefs, topics and assistant profile |
| **Schedules** | `GET/POST /schedules`, `PUT/PATCH/DELETE /schedules/{id}` | Create, edit, pause, resume or remove a schedule |
| **Connectors, rules and audit** | `GET /connectors`, `PUT /connectors/{id}`, `GET/POST /rules`, `DELETE /rules/{id}`, `GET /audit`, `GET /audit/verify` | Manage capabilities, approval rules and audit history |

### Steering a running session

Send the active `turn` to avoid delivering a late request to a different turn. Replace the session ID and turn below with the values from your running session.

```powershell
$session = "http://127.0.0.1:3000/sessions/<session-id>"
$key = [guid]::NewGuid().ToString()
$body = @{ turn = 1; message = "Check the dates before writing the report." } | ConvertTo-Json
Invoke-RestMethod "$session/steer" -Method Post -Headers @{ "Idempotency-Key" = $key } -ContentType "application/json" -Body $body
Invoke-RestMethod "$session/inbox"
```

If the response is lost, repeat the POST with the same key and body to retrieve the original receipt. Use a new key for a new instruction, even if the text is identical. In the inbox, `consumed: null` means pending. After delivery, `consumed` identifies the turn and step that first used the message. A model provider may receive the same frozen request again during recovery.

---

## Verification & Testing

The v2.1.0 test run passed 201 top-level Go tests (271 including subtests), 55 JavaScript tests, 25 browser checks and the three additional browser suites below. The browser tests use a local model fixture and require no provider API keys. Install dependencies first. Go's race detector requires a supported platform and a C compiler.

```powershell
# 1. Go static analysis & race-checked unit/integration tests
go vet ./...
go test -count=1 ./...
go test -race -count=1 ./...

# 2. Native ES module frontend unit tests
node --test web/*.test.mjs web/ui/*.test.mjs

# 3. Full browser E2E & performance benchmark suite (25 checks: OpenBlocks, CSP, layout, memory, HITL, export)
go build -o xgbot.exe ./cmd/xgbot
$env:CHROME_PATH = "C:\Program Files\Google\Chrome\Application\chrome.exe"
uv run --with playwright python tests/browser/intelligent_ui_e2e_perf.py --bin .\xgbot.exe

# 4. Browser checks for the timeline, schedules and assistant settings
uv run --with playwright python tests/browser/intelligent_ui_e2e_perf.py --bin .\xgbot.exe --timeline-only
uv run --with playwright python tests/browser/intelligent_ui_e2e_perf.py --bin .\xgbot.exe --schedule-only
uv run --with playwright python tests/browser/intelligent_ui_e2e_perf.py --bin .\xgbot.exe --bot-only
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
