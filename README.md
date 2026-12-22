# XGbot — Pure Pi-in-Rust Workspace (`pi-ai` + `pi-agent` + `pi-tools` + `pi-session` + `pi-server`)

XGbot is a pure-Rust TDD port of [Pi-Mono](https://github.com/badlogic/pi-mono) (`packages/ai`, `packages/agent`, and headless coding-agent runtime), faithful to Pi's event-stream protocol, streaming JSON/SSE primitives, JSON Schema validation & coercion, cross-provider message transformation, OpenAI-compatible (including DeepSeek `/responses` & `/chat/completions`) & Anthropic-compatible streaming providers, stateful agent loop runtime, pure-Rust coding tools, Pi v3 JSONL tree sessions with compaction & `SKILL.md` discovery, and a headless Axum HTTP/SSE server with HITL tool approval gates.

## Web chat

Open [the conversation UI](http://127.0.0.1:3000/) after starting `pi-server`. The [local replay](http://127.0.0.1:3000/#demo) shows thinking, tool transitions and streamed text without invoking a model. Static assets ship in the executable. See [Web chat and execution trace](docs/web-chat.md) for launch options, approvals and recovery.

## Durable turns and step recovery

See [轮次、步骤与故障恢复](docs/turn-step-recovery.md) for the recovery contract and PowerShell examples. One HTTP prompt opens a turn. Each prepared model request and its tool batch is one step. The server records durable requests, answers, tool intents and per-call outcomes in a sibling `.runs` file. Back it up with the session JSONL. A failed or interrupted turn requires an explicit resume. Inspect uncertain effects before deciding whether to retry them.

[Run budgets and safe pause](docs/run-budget.md) cover per-turn limits, pre-step extension hooks, in-flight tool settlement and recovery. Limits are optional. The web chat can set the next turn's budget and raise an exhausted limit on resume.

[LoopGuard and batch interruption](docs/loop-guard.md) use committed tool results to detect repeated work across restarts. In the chat, choose “跳过剩余工具” to let started tools finish and skip the rest of the batch before delivering a new instruction.

[Turn limits](docs/run-budget.md) include optional cooperative tool timeouts and a per-delegation child model request ceiling. Child usage is tracked independently. A user can also [correct or withdraw a pending memory](docs/memory-engineering.md) during a turn.

## Extension runtime

Register trusted Rust extensions at startup with `AppState::with_extensions(config, [extension])`. An extension can add tools, skill directories and approval rules, then create per-session hooks for context, tool guards, result processing and events. The server pins the extension manifest when a session starts. See the [Extension Runtime guide](docs/extension-runtime.md) and the [review example](crates/pi-server/examples/review.rs).

## Context engineering

New steps freeze the model-facing transcript after compaction, message conversion and budgeted `SessionHooks::context` contributions. Resume verifies and reuses that input. Inspect `GET /sessions/{id}/context` for budgets and source decisions. Use `--memory-file NOTES.md` to opt into read-only workspace notes. See the [context and replay guide](docs/context-engineering.md).

## Memory engineering

Pass `--memory` to enable workspace learning, or start the Rust host with `AppState::with_memory(config, extensions)`. The server recognizes short, direct user statements, retrieves relevant facts through the existing extension runtime, and commits changes with a per-turn receipt. Automatic preferences expire after 90 days. Explicit facts can be corrected or forgotten. Keep `memory.json` with the session files and use this unauthenticated service only in a trusted single-user environment. See the [memory guide](docs/memory-engineering.md).

## Workspace Layout

| Path | Workspace Status | Purpose |
| --- | --- | --- |
| `crates/pi-ai` | Member | Core LLM SDK: types, `EventStream`/`AssistantMessageEventStream`, incremental `SseDecoder`, O(N) `StreamingJsonParser` & `ToolCallArgumentsStream`, coercing JSON Schema `validate_tool_arguments`, context overflow & token estimation, assistant & HTTP provider retry policies, Unicode surrogate sanitization, `transform_messages` & tool-call ID normalization, transcript tool-change replay, tiered model cost catalog (OpenAI, DeepSeek, Anthropic), deterministic offline `FauxProvider`, and `reqwest` HTTP SSE providers (`openai-completions` incl. DeepSeek, `openai-responses` incl. DeepSeek `/responses`, and `anthropic-messages`). |
| `crates/pi-agent` | Member | Stateful Pi Agent runtime (`pi-agent-core`): `Agent` lifecycle (`prompt`, `continue_run`, `steer`, `follow_up`, `abort`, `wait_for_idle`, `reset`, async `subscribe`), low-level `agent_loop` / `agent_loop_continue` / `run_tool_call` (parallel & sequential execution, `beforeToolCall`/`afterToolCall`, `finishTurn`, `prepareRequest`, `prepareNextTurn`, `All`/`OneAtATime` queues), `stream_fn` default registry, and `stream_proxy` SSE client. |
| `crates/pi-tools` | Member | Pure-Rust native Pi coding-agent tools (`read`, `write`, `edit`, `grep`, `find`, `ls`, `shell`/`powershell`/`bash` with pre-spawn destructive command guard, cache-safe `current_time`, on-demand `tool_hub` dispatcher) plus optional DeepSeek direct web tools (`web_search`, `web_fetch`) implementing `pi_agent::AgentTool`, powered in-process by `ignore`, `grep-searcher`, `grep-regex`, `grep-matcher`, `globset`, `similar`, `unicode-normalization`, `chrono`, and `reqwest` (zero external `rg`/`fd` binaries required). |
| `crates/pi-session` | Member | Headless session persistence, context compaction, and skill discovery: Pi v3 append-only tree JSONL `SessionManager` with O(1) `.jsonl.idx.json` sidecar indexing (branching, labels, session summaries, crash-tolerant recovery), token-budgeted `compaction` (`find_cut_point`, `serialize_conversation`, `prepare_compaction`, `compact`), `SKILL.md` frontmatter discovery & `<available_skills>` prompt injection (`skills`), cache-safe static date context helper, and unified `AgentSession` orchestrator. |
| `crates/pi-server` | Member | Headless Axum HTTP/SSE server (`pi-server` lib + binary) exposing session CRUD, live SSE prompt streaming, mid-run `/steer`, `/interrupt`, `/follow-up`, `/pause` and `/abort`, tree inspection & `/branch`, manual `/compact`, `/tools`, `/skills` and `/extensions` discovery, permissive CORS, generic HITL `confirm_tools` approval gates (`approval_required` SSE + `/confirm` with `approve`/`reject`/`updated_args`), and a tamper-evident SHA-256 hash-linked audit ledger (`/audit`, `/audit/verify`). |
| `crates/mock-finance-cli` | Preserved & Excluded | Standalone finance CLI artifact preserved untouched on disk and excluded from root `Cargo.toml` (`exclude = ["crates/mock-finance-cli"]`). |

## TDD Parity Summary

All offline tests run deterministically with zero API keys required via `FauxProvider` and local `axum` HTTP/SSE servers:

| Crate | Offline Passed | Failed | Opt-in Live (`#[ignore]`) | Breakdown |
| --- | ---: | ---: | ---: | --- |
| `crates/pi-ai` | **148** | 0 | **7** | Core offline suites + OpenAI/DeepSeek Completions + OpenAI/DeepSeek Responses + Anthropic Messages (incl. unified `deepseek-flash` 400K/128K preset + DSH `thinking`/`output_config.effort` `off\|low\|high\|max`, `deepseek-reasoner` & `deepseek-chat` compatibility, Anthropic 3-breakpoint KV caching, 300s SSE idle watchdog, unified pre-header & mid-stream `reqwest` transport-drop retries, and 7 opt-in live tests incl. `live_deepseek_flash_anthropic_effort_levels`). |
| `crates/pi-agent` | **100** | 0 | **0** | 100% offline port covering all 97 expanded Pi `packages/agent` cases + 3 Rust schema/proxy cases: `agent_loop_test` (41), `agent_test` (41), `agent_tool_schema_test` (2), `proxy_test` (6), `e2e_test` (10). |
| `crates/pi-tools` | **80** | 0 | **1** | Pure-Rust native coding tools across 10 suites (`truncate_test` 11, `path_utils_test` 8 incl. MSYS `/tmp` & `/c/...` normalization, `file_mutation_queue_test` 6, `read_write_edit_test` 16, `grep_find_ls_test` 8, `shell_test` 15 incl. Windows Git Bash default + Unix `bash`->`zsh` + pre-spawn destructive command guard, `spill_test` 5 L1 disk spill, `time_test` 3 cache-safe `current_time`, `discover_test` 2 on-demand `tool_hub`, and `web_test` 6 offline mock-TCP + 1 opt-in live DeepSeek `/v1/tools/{search,fetch}` smoke test). |
| `crates/pi-session` | **54** | 0 | **0** | Pi v3 JSONL sessions + O(1) `.jsonl.idx.json` sidecar index & `format_static_date_context` (`session_manager_test` 15), 5-layer compaction & tool-pairing-balanced cut points (`compaction_test` 11), `SKILL.md` discovery (`skills_test` 5), `AgentSession` mid-loop auto-compaction + reactive overflow recovery + `RepeatToolReminder` + DSH diff-gated `cwd` `<system-reminder>` (`agent_session_test` 10), and generic in-process `subagent` delegation + static `<subagent_delegation>` guidance + `parent_thinking_level` inheritance (`subagent_test` 13). |
| `crates/pi-server` | **62** | 0 | **0** | End-to-end HTTP/SSE server integration tests (`server_test` 62, including embedded chat assets, seven recovery tests, nine extension tests, seven context tests and eight memory tests): `/health`+`/tools`+`/skills`+CORS, JSONL restart persistence, `/tree` & `/branch`, `/compact`, mid-run `/steer`+`/follow-up`+`/abort`, HITL `confirm_tools`, `/sessions` DELETE, `BeforeToolCallHook`, stateless `POST /complete`, unified `deepseek-flash` 400K/128K + `ThinkingLevel::High` default + `--thinking`/`PI_THINKING_LEVEL`/per-session `thinkingLevel` overrides, DSH diff-gated `cwd` `<system-reminder>` (static `system_prompt` free of `cwd`), lexicographic tool sorting, L1 temp spill hook, `compactionStats`/`model`, `subagent` delegation + skill isolation + `thinkingLevel` inheritance + `subagentRuns`/`subagentTotals` telemetry, idempotent `<subagent_delegation>` parent policy + 15s SSE keep-alive, optional readiness-gated `web_search`/`web_fetch`, `current_time` + idempotent static date context, on-demand `tool_hub`, and SHA-256 hash-linked `AuditLedger` (`/audit`, `/audit/verify`). |
| **Total** | **444** | **0** | **8** | **444 offline passed, 0 failed, 8 opt-in live tests** |

## Build, Lint & Test (Windows PowerShell 5.1)

### 1. Clippy & Offline TDD Suite (Zero Warnings, Zero Failures)

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### 2. List Opt-in Live Cloud API Tests

```powershell
cargo test --workspace -- --ignored --list
```

### 3. Run Opt-in Live Provider Tests (`OPENAI_API_KEY` / `DEEPSEEK_API_KEY` / `ANTHROPIC_API_KEY`)

Set any combination of the API keys below and run the ignored live suite in `pi-ai`:

```powershell
$env:OPENAI_API_KEY    = "sk-..."
$env:DEEPSEEK_API_KEY  = "sk-..."
$env:ANTHROPIC_API_KEY = "sk-ant-..."

cargo test -p pi-ai -- --ignored --nocapture
```

## Headless HTTP/SSE Server (`crates/pi-server`)

`pi-server` exposes the full Pi runtime over REST + Server-Sent Events (SSE) with permissive CORS, defaulting to **DeepSeek Anthropic Messages 400K / 128K** with unified thinking model **`deepseek-flash`** (`https://api.deepseek.com/anthropic`, `api: "anthropic-messages"`, `context_window: 400_000`, `max_tokens: 128_000`, `thinking_level: "high"`, `CacheRetention::Short`). DeepSeek thinking depth uses DSH wire format (`thinking: {"type": "enabled"}` + `output_config: {"effort": "low"|"high"|"max"}`, omitting `temperature`; or `thinking: {"type": "disabled"}` when `off`), configurable via `--thinking <off|minimal|low|medium|high|xhigh|max>`, `PI_THINKING_LEVEL`, or per-session `POST /sessions` `thinkingLevel`. Explicit `--model deepseek-chat` / `--model deepseek-reasoner` / `--api openai-responses` / `--api openai-completions` / `--base-url` / `--context-window` / `--max-tokens` overrides remain fully supported (non-reasoning models automatically resolve to `thinking_level: "off"` when no explicit override is given).

### Long-Horizon Context Compression & KV Cache Architecture

Inspired by `deepseek-harness`, XGbot implements a 5-layer context & prefix-caching pipeline across `pi-ai`, `pi-tools`, `pi-session`, and `pi-server`:

1. **Prefix KV Cache Stability**: Byte-static, directory-independent leading `system_prompt` (with idempotent daily `Current date: YYYY-MM-DD` and **zero** volatile HH:MM:SS timestamps or `cwd` paths), lexicographically sorted tool declarations, DSH diff-gated tail `<system-reminder>` injection for both `Current working directory: "<cwd>".` (emitted on Turn 1 and only re-emitted if `cwd` changes, enabling cross-directory prefix KV cache reuse!) and `<available_skills>`, plus **Anthropic 3-breakpoint caching** (`CacheRetention::Short`) yielding **95–99%+ KV cache hit rates** on multi-turn sessions.
2. **L1 Disk Spill (`pi_tools::SpillPolicy`)**: Wired as `after_tool_call` in `pi-server` to spill oversized tool outputs to an isolated OS temp directory (`%TEMP%/pi-server-spill/<session_id>`, cleaned on `DELETE /sessions/{id}`) without polluting workspace `cwd`.
3. **L2 Pressure-Gated Batch Tool-Result Pruner (`pi_session`)**: Runs inside `AgentOptions::prepare_request` only when context crosses `min(W * 0.80, W - O - 65_536)` — never eager per-turn — truncating oversized historical tool results in batches (`8,192` char threshold, keeping `4,096` head + `1,024` tail) and skipping L3 LLM compaction if re-measured tokens drop below budget.
4. **L3 Warm-Prefix Cache-Reusing Compaction + Shrink Gate (`pi_session`)**: Replays the exact static system prompt + sorted tools + shadowed history (`CacheRetention::Short` + preserved `session_id`) with tool-pairing-balanced cut points (`in_progress_tool_calls == 0`, safe inside single-prompt 100+ turn tool loops), rejecting length-truncated or non-shrinking summaries, plus reactive overflow recovery on `pi_ai::is_context_overflow`.
5. **Long-Horizon Resilience**: `RepeatToolReminder` (`[3, 5, 8]` canonical-JSON loop nudges), 300s SSE idle watchdog + unified pre-header/mid-stream `reqwest` transport-drop retries (fresh client per retry, 0 fatal drops across 482 consecutive FLE turns) in `pi-ai`, and Windows Git Bash default shell (`bash`) with MSYS `/tmp` & `/c/...` path normalization in `pi-tools`.

### Generic In-Process `subagent` Delegation & Domain Skills (`pi-session` + `skills/`)

`pi-server` mounts a declarative, lexicographically sorted `subagent` tool (**9** default tools in `ToolsMode::All` including `current_time` + `subagent`, **6** in `ToolsMode::ReadOnly`; **11** in `ToolsMode::All` with `--enable-web-tools`, plus optional `+ tool_hub` when `discoverable_tools` is populated) backed by `pi_session::SubagentRegistry` and `SubagentTool`:

- **Unified Model + Thinking-Level Inheritance (`document` Preset)**: On unified DeepSeek thinking models (`deepseek-flash`), `document` child runs stay on the **same unified `deepseek-flash` model** and inherit the parent's `ThinkingLevel` by default (`High` -> `High`, `Low` -> `Low`, `Max` -> `Max`; explicit `mode: "deep"` ensures `>= High`, explicit `mode: "fast"` steps down to `Low` when all 3 mechanical criteria hold). Legacy `deepseek-chat` parents continue routing `mode: "deep"` to `deepseek-reasoner` seamlessly.
- **Strict Isolation & Depth Cap (`max_depth = 1`)**: Child runs execute in an isolated in-memory `AgentSession` with directory-independent static `system_prompt` (`Current working directory: "<cwd>".` delivered via DSH diff-gated `<system-reminder>` and `subagent` stripped at depth cap), returning only a compact final summary + telemetry footer so intermediate tool outputs never bloat the parent's context.
- **Byte-Static Parent Delegation Policy & 15s SSE Keep-Alive**: `pi-server` idempotently appends `pi_session::append_subagent_delegation_guidance` (`<subagent_delegation>...</subagent_delegation>`) to active parent sessions (zero KV cache churn) and streams 15-second SSE `: keep-alive` heartbeats on `POST /sessions/{id}/prompt` so 10–20 minute deep subagent calls stay alive cleanly.
- **Built-in Domain Skills & Skill Isolation (`skills/`)**:
  - `skills/document-office/` (subagent-reserved): stripped from parent `<available_skills>` via `filter_parent_skills` and injected exclusively into `document` child sessions; enforces `openpyxl` live formulas + mandatory Rust+Arrow **`formualizer==0.18.0`** recalculation + `python-docx`/`reportlab` cross-verification.
  - `skills/finance-bookkeeping/` (parent-visible): generalized, anonymized SMB/hospitality bookkeeping & reconciliation skill (12 files incl. `references/{profile,daily,flows,customers,corrections,closing,tests,examples}.md`, zero-dep integer-cents verifier `scripts/check.py`, and standard report template `assets/review.md` + `example.json`).
- **Transparent Telemetry**: `GET /sessions/{id}` reports `thinkingLevel`, `subagentRuns` (per-run preset, mode, model, `thinkingLevel`, turns, tool calls, tokens, cache hits, cost, compaction stats), and `subagentTotals` alongside `compactionStats` and `model`.

### Optional DeepSeek Direct Web Tools (`web_search` & `web_fetch`)

`pi-tools` and `pi-server` provide opt-in web search and page fetching directly against DeepSeek's native Search & Fetch endpoints (`POST https://api.deepseek.com/v1/tools/search` & `/fetch`, configurable via `--web-tools-base-url` / `PI_WEB_TOOLS_BASE_URL`):

- **Opt-In & DSH Readiness Gate**: Disabled by default (`enable_web_tools = false`) so offline tests and deterministic benchmarks stay isolated. Enable globally via `--enable-web-tools` or `PI_ENABLE_WEB_TOOLS=1|true`, or override per session via `POST /sessions` (`"enableWebTools": true|false`). Tools are only mounted when `tools_mode != ToolsMode::None` and `WebToolsConfig::is_ready()` (inheriting `DEEPSEEK_API_KEY`); when unconfigured, both tools are cleanly omitted (`GET /health` reports `web_tools_enabled: false`) rather than exposing broken tools. When active alongside `ToolsMode::All`, `GET /tools` exposes **11** tools in strict lexicographic order (`bash`, `current_time`, `edit`, `find`, `grep`, `ls`, `read`, `subagent`, `web_fetch`, `web_search`, `write`, plus `tool_hub` if `discoverable_tools` is configured).
- **Rate Limiting, SSRF Guard & Prompt-Injection Defense**: `web_search` supports multi-query deduplication, a shared **5 QPS** sliding-window rate limiter, round-robin merging, URL deduplication, and UTF-8-safe summary truncation (`800` chars/source). `web_fetch` enforces an **SSRF guard** (HTTP/HTTPS only; blocks `localhost`, `.local`, loopback/private/link-local IPv4 & IPv6 literals by default), `redirect::Policy::none()`, 30s timeout + `AbortSignal`, and `200,000`-char UTF-8-safe truncation. Both tools prepend `EXTERNAL_WEB_CONTENT_NOTICE` to treat retrieved web content as untrusted data.

### Security, Observability & On-Demand Tool Scaling (`pi-tools` + `pi-session` + `pi-server`)

Inspired by `pi_agent_rust`, XGbot adds five lightweight production hardening & scaling primitives:

- **Cache-Safe `current_time` & Static Daily Date Prefix**: `pi-server` idempotently appends `pi_session::format_static_date_context(&pi_tools::current_date_utc())` (`Current date: YYYY-MM-DD. Call the \`current_time\` tool whenever you need exact time-of-day or timezone.`) to the static parent `system_prompt` so prompt prefixes stay byte-static all day while exact UTC/local ISO-8601 timestamps, offsets, Unix epoch, weekday, and ISO week are fetched on demand via `current_time`.
- **Two-Stage Pre-Spawn Destructive Shell Guard (`pi_tools::shell`)**: `inspect_shell_command` / `default_destructive_command_guard()` automatically screens commands — including multiline scripts, heredocs, and nested `bash -c` / `powershell -Command` payloads — before spawning any child process, blocking `destructive-root-delete`, `disk-format-wipe`, `fork-bomb`, and `pipe-to-shell` (`curl|sh`, `wget|bash`, `iwr|iex`) while allowing normal workspace deletes (`rm -rf ./build`).
- **Tiered On-Demand `tool_hub` Dispatcher (`pi_tools::discover`)**: `ServerConfig::discoverable_tools` (`DiscoverableToolRegistry`) registers large domain tool catalogs behind a single lexicographically sorted `tool_hub` tool (`action: "list" | "describe" | "run"`), hiding catalog schemas from `GET /tools` and core provider prefixes to keep KV cache hit rates high.
- **Zero-Dependency O(1) Session Index Sidecar (`pi_session`)**: `<session>.jsonl.idx.json` (`SESSION_SIDECAR_VERSION = 1`) is atomically synced on create/append/branch and removed on delete, powering `SessionManager::list_sessions()` & `list_sessions_indexed()` without parsing multi-MB JSONL transcripts and transparently self-healing on missing, corrupt, or stale sidecars.
- **Tamper-Evident SHA-256 Hash-Linked Audit Ledger (`pi_server::audit`)**: `AuditLedger` persists canonical SHA-256 hash-chained governance records (`session_created`, `session_deleted`, `tool_approval_requested`, `tool_approved`, `tool_rejected`, `shell_guard_blocked`) to `<sessions_dir>/audit_ledger.jsonl` (resuming sequence & head hash across restarts), queryable via `GET /audit` and cryptographically verified via `GET /audit/verify` (pinpointing `firstCorruptedSeq` on any byte tamper, deletion, or reorder).

### Start `pi-server` (Windows PowerShell 5.1)

```powershell
$env:DEEPSEEK_API_KEY = [Environment]::GetEnvironmentVariable('DEEPSEEK_API_KEY','Machine')
cargo run -p pi-server --bin pi-server -- `
  --host 127.0.0.1 `
  --port 3000 `
  --cwd . `
  --sessions-dir .\.pi\sessions `
  --tools read_only `
  --confirm-tool bash,write,edit
```

### HTTP / SSE API Endpoints

| Method & Path | Description |
| --- | --- |
| `GET /health` | Server health, default provider/model/API/`base_url`/`context_window`/`max_tokens`, `thinking_level`, `web_tools_enabled`, active tool count, and loaded skill count |
| `GET /memories?q=...&limit=50` | Search learned workspace facts and their revisions when `--memory` is enabled |
| `PUT /memories/{key}` | Correct a fact with `{"revision":1,"value":"updated"}` |
| `DELETE /memories/{key}` | Forget a fact with `{"revision":1}`. Historical snapshots remain unchanged |
| `GET /extensions` | Registered custom extensions in order, with version, direct tools and discoverable tools |
| `GET /tools` | Active tools sorted lexicographically (`name`, `label`, `description`, `parameters`, `requires_confirmation`) |
| `GET /skills` | Discovered `SKILL.md` skills and load diagnostics |
| `POST /complete` | Stateless single-turn LLM completion (`system_prompt?`, `messages`, `tools?`, model/API overrides) backed directly by `pi_ai::complete_simple` (powers official BFCL & τ-bench adapters) |
| `GET /sessions` | List all persisted Pi v3 JSONL sessions (O(1) via self-healing `.jsonl.idx.json` sidecars) |
| `POST /sessions` | Create a persisted JSONL session (`name?`, `system_prompt?`, `model?`, `provider?`, `api?`, `base_url?`, `confirm_tools?`, `enableWebTools?`, `thinkingLevel?`) |
| `GET /sessions/{id}` | Inspect session state (`id`, `name`, `leaf_id`, `is_streaming`, `messages`, `pending_approvals`, `compactionStats`, `model`, `thinkingLevel`, `subagentRuns`, `subagentTotals`); auto-reopens JSONL from disk after server restart |
| `DELETE /sessions/{id}` | Abort active run / pending approvals, remove session temp spill dir, and delete JSONL session file |
| `GET /sessions/{id}/context` | Active token estimates, compaction counters and last recorded step budget, note sources and checksum |
| `GET /sessions/{id}/tree` | Return the full append-only conversation tree (`session_id`, `leaf_id`, `tree`) |
| `POST /sessions/{id}/branch` | Branch active leaf to `{ "entry_id": "..." }` |
| `POST /sessions/{id}/compact` | Run manual LLM compaction (`{ "custom_instructions"?: "..." }`) |
| `POST /sessions/{id}/prompt` | Run an agent turn (`{ "message": "...", "budget": { "maxSteps": 8 } }`, optional `budget` and `Idempotency-Key` header) and stream live SSE events (`agent_start`, `message_update`, `tool_execution_*`, `approval_required`, `turn_end` with `usage.cacheRead`/`cacheWrite`, `agent_end`) |
| `GET /sessions/{id}/turns` | Read turn and step history, current attempt, call states and pending reconciliation IDs |
| `GET /sessions/{id}/turns/{turn}/steps/{step}` | Inspect the frozen model input, answer, failed attempts and tool results without executing anything |
| `POST /sessions/{id}/pause` | Request a safe pause with `{"turn":1}`. Already dispatched work settles before `run_end` |
| `POST /sessions/{id}/resume` | Resume with `turn`, `step`, `attempt` and optional `resolutions` or `extendBudget` (new absolute limits). For `incomplete` only, include `action` set to `continue` or `regenerate`. Streams SSE |
| `POST /sessions/{id}/steer` | Persist a message for the next new step. Accepts `message`, an optional active `turn` and an optional `Idempotency-Key` header |
| `POST /sessions/{id}/interrupt` | Persist `message` for the running `turn` (both required). Drain admitted calls, skip remaining calls and prioritize this instruction. Supports `Idempotency-Key` |
| `POST /sessions/{id}/follow-up` | Same contract as `/steer`, delivered after the current task settles |
| `GET /sessions/{id}/inbox` | Inspect pending messages and their first frozen delivery positions. The session snapshot includes only pending `inbox` items and separate `outputs` for live and interrupted generations |
| `POST /sessions/{id}/abort` | Record cancellation before signalling the active run. Include the current `turn` to reject stale requests. Unconsumed inbox messages survive cancellation. |
| `POST /sessions/{id}/confirm` | Resolve a pending HITL approval (`{ "approval_id": "...", "tool_call_id": "...", "decision": "approve" \| "reject", "updated_args"?: {...}, "reason"?: "..." }`) |
| `GET /audit` | Query tamper-evident governance audit entries (`?session_id=...&limit=...` -> `{ entries, count }`) |
| `GET /audit/verify` | Verify SHA-256 hash chain integrity of `<sessions_dir>/audit_ledger.jsonl` (`{ valid, entriesChecked, headHash, firstCorruptedSeq, error }`) |

The server emits `run_start` or `run_resume`, `step_start`, `step_end`, and `run_end` in addition to legacy Pi events. Check `run_end.status` for the overall result. Repeated submission keys and stale recovery cursors return HTTP 409. A tool can pass its durable call key to a downstream service by overriding `AgentTool::execute_effect`.

Each approval requires the current `approval_id` and `tool_call_id` from `approval_required` or `pending_approvals`. A paused tool gets a fresh approval ID on resume. Missing approval IDs return 400. Stale or mismatched pairs return 409 without consuming the current request.

Managed sessions emit `retry_wait` and `attempt_start` for bounded automatic retries of transient model failures before output. Each dispatch reuses the frozen step input and consumes model budget. After visible output, use explicit recovery. See [retry and approval semantics](docs/turn-step-recovery.md).

### Quick Smoke Walkthrough (PowerShell)

```powershell
Invoke-RestMethod http://127.0.0.1:3000/health
$sess = Invoke-RestMethod -Method Post -Uri http://127.0.0.1:3000/sessions -ContentType 'application/json' -Body '{"name":"demo"}'
Invoke-WebRequest -Method Post -Uri "http://127.0.0.1:3000/sessions/$($sess.id)/prompt" `
  -ContentType 'application/json' `
  -Body '{"message":"Use ls on crates and summarize the workspace."}' -UseBasicParsing
Invoke-RestMethod "http://127.0.0.1:3000/sessions/$($sess.id)/tree"
```

## Pure-Rust Coding Tools (`crates/pi-tools`)

`crates/pi-tools` provides pure-Rust native implementations of Pi's coding-agent tools with zero external `rg` or `fd` binary dependencies:

- **Truncation (`truncate`)**: `truncate_head`, `truncate_tail`, `truncate_line`, `format_size`, `slice_head`, `slice_tail` (`2000` lines / `50KB` / `500`-char grep line limits, UTF-8 & surrogate-safe).
- **Path Resolution (`path_utils`)**: `expand_path`, `resolve_to_cwd`, `read_candidates`, `resolve_read_path` (handles `~`, `file://`, Windows shell paths, and macOS/Unicode space filename fallbacks).
- **Concurrency (`file_mutation_queue`)**: `FileMutationQueue` async FIFO per-canonical-path locking so concurrent `write`/`edit` calls on the same file serialize cleanly while distinct files run in parallel.
- **File Tools (`read`, `write`, `edit`)**: 1-based `offset`/`limit` pagination with continuation hints & magic-byte image detection; recursive parent-dir creation; exact + NFKC/smart-quote/dash/trailing-whitespace fuzzy matching, CRLF/LF/BOM preservation, legacy top-level `oldText`/`newText` shimming, and `similar`-powered diffs & unified patches.
- **Search & Listing (`grep`, `find`, `ls`)**: in-process `ignore` + `grep-searcher` + `grep-regex` + `globset` search respecting `.gitignore`, with context lines, glob filtering, pre-abort checks, `/` directory indicators, and 50KB head truncation.
- **Shell Execution (`shell`)**: platform-native `bash` (Git Bash on Windows / native `bash`->`zsh` on Unix) & `powershell` tool with two-stage pre-spawn destructive command guard (`default_destructive_command_guard()`, custom `ShellCommandGuard` hook), streaming `on_update` callbacks, timeouts, `AbortSignal` process-tree termination, and tail truncation spilling full output to a temp file.
- **Cache-Safe Time & On-Demand Tool Hub (`time`, `discover`)**: zero-arg `current_time` tool + `current_date_utc()` for KV-cache-safe daily prompts, and `DiscoverableToolRegistry` + `tool_hub` (`list` / `describe` / `run`) for tiered on-demand tool scaling.
- **Optional Web Tools (`web`)**: DeepSeek direct `web_search` (`POST /v1/tools/search`, 5 QPS sliding-window limiter, multi-query round-robin merge + URL dedup) & `web_fetch` (`POST /v1/tools/fetch`, SSRF guard, redirect rejection, UTF-8 truncation), both prepending `EXTERNAL_WEB_CONTENT_NOTICE` and readiness-gated via `WebToolsConfig::is_ready()`.
- **Toolset Constructors**: `create_coding_tools(cwd)`, `create_read_only_tools(cwd)` (incl. `current_time`), `create_all_tools(cwd)` (incl. `current_time`), `create_current_time_tool()`, `create_tool_hub_tool(registry)`, `create_web_tools(config)`.

### Run the Live DeepSeek `/responses` Coding Agent Loop Demo

Mounts `create_read_only_tools` (`read`, `grep`, `find`, `ls`) onto `pi_agent::Agent` against `https://api.deepseek.com/responses` (`deepseek-chat`) to explore this repository live:

```powershell
$env:DEEPSEEK_API_KEY = [Environment]::GetEnvironmentVariable('DEEPSEEK_API_KEY','Machine')
cargo run -p pi-tools --example deepseek_coding_loop
```

## Golden Agent Eval Suite (`evals/`)

XGbot ships a **28-Case Golden Agent Eval Suite** powered by [Promptfoo](https://www.promptfoo.dev/) (`bunx promptfoo`, verified with `0.128.0` on Windows PowerShell 5.1) against the real compiled `target/debug/pi-server.exe` binary and DeepSeek's official `/responses` API (`deepseek-chat`). Every case spawns an isolated `pi-server.exe` on an ephemeral localhost port with a fresh temp `--cwd` and `--sessions-dir` (zero cross-case contamination) and grades outcomes with **100% deterministic Python assertions** (`evals/graders.py` — no LLM judge).

### Suite Coverage (28 Cases)

| Suite | File | Cases | Focus |
| --- | --- | ---: | --- |
| **BFCL** | `evals/suites/bfcl.yaml` | 12 | Single-tool precision (`ls`, `read` offset/limit, `grep` literal/glob/ignoreCase, `find` `.gitignore`), single-turn parallel tool calling (`read`×2, `ls`+`grep`), multi-turn chains, irrelevance (0 tool calls), missing-file/symbol refusal, scoped search |
| **Terminal-Bench** | `evals/suites/terminal_bench.yaml` | 8 | Bug fixing + shell (`bash`/`powershell`) test verification, CSV→JSON aggregation, 2,500-line pagination (>2,000-line truncation), ambiguous `edit` recovery, CRLF preservation, multi-file log forensics, dedup+sort write, 3-file symbol refactor |
| **Tau-Bench** | `evals/suites/tau_bench.yaml` | 8 | `SKILL.md` policy compliance, HITL `confirm_tools` gates (`approve`, `reject` obedience, `approve` with `updated_args`, shell `bash`/`powershell` rejection), multi-turn JSON ledger invariant, real LLM `/compact` fact retention, `/branch` isolation (zero cross-branch leakage) |

### Run Evals (Windows PowerShell 5.1)

`evals/run_eval.py` ensures `target/debug/pi-server.exe` is built, resolves `DEEPSEEK_API_KEY` from process or Windows User/Machine environment, runs `bunx promptfoo eval`, saves JSON results to `evals/.results/latest.json`, and prints a per-case & per-suite Scorecard (pass rate, turns, tool calls, latency, real token usage, and estimated USD cost):

```powershell
# Run all 28 cases
python evals/run_eval.py

# Run a single suite (bfcl | terminal_bench | tau_bench)
python evals/run_eval.py --suite bfcl
python evals/run_eval.py --suite terminal_bench
python evals/run_eval.py --suite tau_bench

# Run a single case by ID
python evals/run_eval.py --case tau-07-compaction-retention

# Inspect results interactively in the Promptfoo Web UI
bunx promptfoo view
```

### Official Open-Source Benchmark Integrations (`evals/official/`)

In addition to the 28-case Promptfoo regression suite, `evals/official/` integrates three real open-source benchmarks executed directly through our Rust `pi-server` binary (`POST /complete` -> `pi-ai` and `POST /sessions` SSE):

| Benchmark | Directory | Official Dataset Size | Execution Path |
| --- | --- | ---: | --- |
| **Official Gorilla BFCL v4** | `evals/official/bfcl/` | **1,240 tasks** (`simple_python` 400, `multiple` 200, `parallel` 200, `parallel_multiple` 200, `irrelevance` 240) | `pi-server.exe` `POST /complete` (`pi-ai`) + official `possible_answer/` AST grader |
| **Official Sierra τ-bench** | `evals/official/tau_bench/` | **165 test tasks** (`retail` 115, `airline` 50) | `pi-server.exe` `POST /complete` (`pi-ai`, both Agent & User Simulator) + official `tau-bench` `env.calculate_reward()` |
| **Official Finance Last Exam (FLE v1.0)** | `evals/official/fle/` | **10 Harbor 1.4 tasks** (`lite4` lightweight 4-task bundle ~1.4 MB, or `all10` ~1.07 GB via sparse-checkout) | `pi-server.exe` (`POST /sessions` SSE + all 7 Rust native tools incl. Git Bash `bash` + offline `fle-venv` Office/PDF libs) + anti-self-report disk artifact extraction + official atomic rubric & hard red-line gate judging (`POST /complete`) |
| **Official Terminal-Bench** | `evals/official/terminal_bench/` | Docker task suite (`terminal-bench-core`) | `PiServerTerminalBenchAgent` (`BaseAgent`) running Linux `pi-server` (`POST /sessions` + SSE `bash` tool) inside each container |

```powershell
# 1. Official BFCL v4 (auto-caches into evals/.cache/bfcl/)
python evals/official/bfcl/download_bfcl.py
python evals/official/bfcl/run_bfcl.py --limit 1          # 5-case smoke across all 5 categories
python evals/official/bfcl/run_bfcl.py --concurrency 8    # Full 1,240-task run (with JSONL checkpoint/resume)

# 2. Official Sierra τ-bench (auto-caches into evals/.cache/tau-bench/ + lightweight pydantic venv)
python evals/official/tau_bench/download_tau_bench.py
python evals/official/tau_bench/run_tau_bench.py --env retail --limit 3
python evals/official/tau_bench/run_tau_bench.py --env airline --limit 2

# 3. Official Finance Last Exam (FLE v1.0, sparse-fetches into evals/.cache/fle/ + Office/PDF/formualizer fle-venv)
python evals/official/fle/download_fle.py --tasks lite4
python evals/official/fle/run_fle.py --tasks cn-redemption-shock-long,samsonite-china-survey-long --concurrency 1 --timeout 2400 --output evals/.results/fle_official_v4_delegated.json
python evals/official/fle/run_fle.py --tasks lite4 --concurrency 1

# 4. Official Terminal-Bench (requires Docker Desktop + Linux pi-server binary; see evals/official/terminal_bench/README.md)
```

#### Official FLE v1.0 Long-Task Scorecard: v1 vs. v2 vs. v3 vs. v4 + Official FLE Leaderboard

Measured live with `deepseek-chat` parent + `document` subagent (`deepseek-reasoner` in v4) against `target/debug/pi-server.exe` (`--concurrency 1`, anti-self-report disk artifact inspection + strict official atomic rubric & hard red-line gate judge):

| Task | Run | API / Window | Turns (SubAg) | Disk Deliverables & `formualizer` Cached Formulas | Raw Ungated | Hard Gates | Hard-Gated | KV Cache Hit | Compactions (L2 / L3 / Client) | Fatal Errors | Combined Cost | Latency |
| --- | --- | --- | ---: | --- | ---: | :---: | ---: | ---: | :---: | ---: | ---: | ---: |
| `samsonite-china-survey-long` | **v1** (`fle_official.json`) | `openai-responses` 64K/8K | 115 (0) | `.xlsx` only (44KB, 738 formulas; `.docx` missing) | 0.0% (0/76) | `0/6` (`M1–M6`) | **0.0%** | 98.4% | 0 / 0 / 2 | 4 | $0.440 | 363.3s |
| `samsonite-china-survey-long` | **v2** (`fle_official_v2_anthropic.json`) | `anthropic-messages` 400K/128K | 123 (0) | `.xlsx` only (61KB, 1,450 formulas; `.docx` missing) | 0.0% (0/76) | `0/6` (`M1–M6`) | **0.0%** | 99.3% | 0 / 0 / 0 | 6 | $0.763 | 513.9s |
| `samsonite-china-survey-long` | **v3** (`fle_official_v3_subagent.json`) | `anthropic-messages` 400K/128K + retry + `formualizer` | 274 (0) | `.docx` (72KB, 22 tbls) + `.xlsx` (74KB, 1,078/1,078 cached) | 69.8% (53/76) | `6/6` (`M1–M6`) | **69.8%** | 99.4% | `1` / `0` / `0` (`l3Skipped=1`) | **0** | $3.065 | 1,183.8s |
| `samsonite-china-survey-long` | **v4** (`fle_official_v4_delegated.json`) | `chat` (17t) -> **`document` `deep` (`deepseek-reasoner`, 119t)** | **136 (1)** | **`.docx` (125KB, 34 tbls) + `.xlsx` (103KB, 11 sheets, 2,482 formulas, 2,436 cached, 0 err)** | **89.2%** (67/76) | **`6/6` (`M1–M6`)** | **89.2%** | **98.4%** | **`2` / `1` / `0`** (`l3Skipped=2`, child) | **0** | $3.909 | 1,226.6s |
| `cn-redemption-shock-long` | **v1** (`fle_official.json`) | `openai-responses` 64K/8K | 154 (0) | `plan.docx` (45KB, 9 tables) | 57.1% (12/20) | `1/3` (PASS `R14`) | **0.0%** | 97.9% | 0 / 0 / 2 | 4 | $0.545 | 374.1s |
| `cn-redemption-shock-long` | **v2** (`fle_official_v2_anthropic.json`) | `anthropic-messages` 400K/128K | 102 (0) | `redemption_execution_plan.pdf` (53KB) + `.xlsx` + 3 `.py` | 52.4% (11/20) | `1/3` (PASS `R14`) | **0.0%** | 99.0% | 0 / 0 / 0 | 5 | $0.732 | 508.8s |
| `cn-redemption-shock-long` | **v3** (`fle_official_v3_subagent.json`) | `anthropic-messages` 400K/128K + retry + `formualizer` | 208 (0) | `plan.pdf` (2p, 23KB) + `.xlsx` (32KB, 206/206 cached, 0 err) + scripts | 58.7% (11/20) | `1/3` (PASS `R14`) | **0.0%** | 99.5% | `0` / `0` / `0` | **0** | $1.777 | 783.5s |
| `cn-redemption-shock-long` | **v4** (`fle_official_v4_delegated.json`) | `chat` (132t) -> **`document` `deep` (`deepseek-reasoner`, 71t)** | **203 (1)** | **`plan.pdf` (3p, 73KB) + `.xlsx` (41KB, 6 sheets, 797/797 cached, 0 err)** + script | **73.0%** (14/20) | `1/3` (PASS `R14`; FAIL `R05b`, `R09b`) | **0.0%** | **98.3%** | **`1` / `0` / `0`** (`l3Skipped=1`, child) | **0** | $2.750 | 1,018.4s |
| **2-Task Mean** | **v4 (`fle_official_v4_delegated.json`)** | `deepseek-chat` -> `document` (`deepseek-reasoner`) | **339 (2)** | 100% deliverables + **3,233/3,279 cached formulas, 0 err** | **81.1%** | **7/9** | **44.6%** | **98.4%** | `3` L2 / `1` L3 | **0 / 339** | **$6.660** (+$0.040 judge) | 2,275.8s |

*Official FLE v1.0 Leaderboard Context (`MiniMax-AI/Finance-Last-Exam` `README.md` & `docs/assets/js/data.js`, hard-gated per-judge; note per-task heatmap scores are unpublished `models: {}`):*
- **Overall Detailed (28 tasks)**: Claude Opus 5.5 **62.1%** · MiniMax M4 **39.3%** · DeepSeek V4.1 Flash 1017 **24.3%**
- **Consulting & CDD Detailed (6 tasks incl. Samsonite)**: Claude Opus 5.5 **73.05%** · MiniMax M4 **48.05%** · DeepSeek V4.1 Flash 1017 **18.78%** *(XGbot v4 `samsonite-china-survey-long`: **89.2%**, exceeding FLE's `85.0%` excellence bar!)*
- **AM & Risk Detailed (6 tasks incl. CN Redemption Shock)**: Claude Opus 5.5 **57.87%** · MiniMax M4 **34.63%** · DeepSeek V4.1 Flash 1017 **25.99%** *(XGbot v4 `cn-redemption-shock-long`: **73.0% raw / 0.0% gated**)*
