// Complete typed client for the Go-aligned XGbot Blood zero-GC HTTP/1.1 API.

export interface HealthResponse {
  status: string;
  engine: string;
  version: string;
  zero_gc: boolean;
  tokio_async?: boolean;
  vec_arena?: boolean;
  bunny_enabled?: boolean;
  fts5_enabled: boolean;
  formal_verify: boolean;
  provider: string;
  model: string;
  web_dir: string;
}

export interface BotProfile {
  name: string;
  bio: string;
  greeting: string;
  system_prompt: string;
  thinking_effort: string;
  web_search: boolean;
}

export interface ProviderProfile {
  id: string;
  label: string;
  model: string;
  models: string[];
  base_url: string;
  status: string;
}

export interface ProvidersResponse {
  active_provider: string;
  active_model: string;
  thinking_effort: string;
  providers: ProviderProfile[];
}

export interface SessionInfo {
  id: string;
  name: string;
  permission_mode: string;
  provider: string;
  model: string;
  prefix_hash: string;
  created_ms: number;
  updated_ms: number;
}

export interface MessageRecord {
  id: number;
  session_id: string;
  role: 'user' | 'assistant' | string;
  content: string;
  created_ms: number;
}

export interface ToolCallTrace {
  name: string;
  target: string;
  status: 'pending' | 'running' | 'complete' | 'error';
  duration_ms: number;
  summary: string;
}

export interface TranscriptHit {
  session_id: string;
  role: string;
  snippet: string;
  created_ms: number;
}

export interface PromptResponse {
  session_id: string;
  reply: string;
  prefix_hash: string;
  latency_ms: number;
  tools: ToolCallTrace[];
  hits: TranscriptHit[];
}

export interface TranscriptSearchResponse {
  query: string;
  count: number;
  elapsed_us: number;
  hits: TranscriptHit[];
}

export interface GrepMatch {
  path: string;
  line: number;
  text: string;
}

export interface GrepResponse {
  query: string;
  count: number;
  elapsed_us: number;
  matches: GrepMatch[];
}

export interface MemoryInboxItem {
  id: number;
  topic_hint: string;
  statement: string;
  created_ms: number;
}

export interface MemoryTopic {
  slug: string;
  title: string;
  body: string;
  updated_ms: number;
}

export interface MemoryOverviewResponse {
  topics: MemoryTopic[];
  inbox: MemoryInboxItem[];
  tombstone_ttl_days: number;
}

export interface UiStateRecord {
  session_id: string;
  scope_key: string;
  revision: number;
  payload: string;
}

export interface AuditEntry {
  seq: number;
  timestamp_ms: number;
  session_id: string;
  event_type: string;
  detail: string;
  prev_hash: string;
  entry_hash: string;
}

export interface AuditVerifyReport {
  valid: boolean;
  count: number;
  broken_at: number | null;
  head_hash: string;
}

export interface ToolSpec {
  name: string;
  label: string;
  description: string;
  engine: string;
}

export interface SkillSpec {
  name: string;
  label: string;
  description: string;
  category: string;
}

export interface TaskRecord {
  id: string;
  title: string;
  session_id: string;
  status: string;
  summary: string;
  created_ms: number;
}

export interface TimelineResponse {
  chat_session_id: string;
  tasks: TaskRecord[];
}

export interface ScheduleRecord {
  id: string;
  name: string;
  cron: string;
  prompt: string;
  enabled: boolean;
  last_run_ms: number;
}

export interface TopicItem {
  id: string;
  title: string;
  count: number;
  sample: string;
}

export interface ShellCheckResponse {
  command: string;
  mode: string;
  decision: 'allow' | 'confirm' | 'block' | string;
  targets_protected: boolean;
}

async function fetchJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: {
      'Content-Type': 'application/json',
      ...(init?.headers ?? {}),
    },
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(`HTTP ${res.status}: ${text || res.statusText}`);
  }
  return (await res.json()) as T;
}

export const api = {
  health: () => fetchJson<HealthResponse>('/health'),
  getBot: () => fetchJson<BotProfile>('/bot'),
  putBot: (profile: BotProfile) =>
    fetchJson<BotProfile>('/bot', {method: 'PUT', body: JSON.stringify(profile)}),
  getProviders: () => fetchJson<ProvidersResponse>('/providers'),
  setActiveProvider: (provider: string, model: string, thinkingEffort?: string) =>
    fetchJson<ProvidersResponse>('/providers/active', {
      method: 'PUT',
      body: JSON.stringify({provider, model, thinking_effort: thinkingEffort}),
    }),
  tools: () => fetchJson<ToolSpec[]>('/tools'),
  skills: () => fetchJson<SkillSpec[]>('/skills'),
  extensions: () => fetchJson<SkillSpec[]>('/extensions'),
  listSessions: () => fetchJson<SessionInfo[]>('/sessions'),
  createSession: (name?: string, permissionMode = 'default') =>
    fetchJson<SessionInfo>('/sessions', {
      method: 'POST',
      body: JSON.stringify({name, permission_mode: permissionMode}),
    }),
  deleteSession: (sessionId: string) =>
    fetchJson<{ok: boolean; detail: string}>(`/sessions/${encodeURIComponent(sessionId)}`, {
      method: 'DELETE',
    }),
  listMessages: (sessionId: string) =>
    fetchJson<MessageRecord[]>(`/sessions/${encodeURIComponent(sessionId)}/messages`),
  setPermissionMode: (sessionId: string, permissionMode: string) =>
    fetchJson<{sessionId: string; permissionMode: string}>(
      `/sessions/${encodeURIComponent(sessionId)}/permission-mode`,
      {
        method: 'PUT',
        body: JSON.stringify({permissionMode}),
      },
    ),
  sendPrompt: (sessionId: string, message: string) =>
    fetchJson<PromptResponse>(`/sessions/${encodeURIComponent(sessionId)}/prompt`, {
      method: 'POST',
      body: JSON.stringify({message}),
    }),
  confirmTool: (sessionId: string, toolCallId: string, toolName: string, decision: string) =>
    fetchJson<{ok: boolean; detail: string}>(
      `/sessions/${encodeURIComponent(sessionId)}/confirm`,
      {
        method: 'POST',
        body: JSON.stringify({tool_call_id: toolCallId, tool_name: toolName, decision}),
      },
    ),
  getUiState: (sessionId: string) =>
    fetchJson<UiStateRecord[]>(`/sessions/${encodeURIComponent(sessionId)}/ui-state`),
  putUiState: (sessionId: string, scopeKey: string, expectedRevision: number, payload: string) =>
    fetchJson<UiStateRecord>(`/sessions/${encodeURIComponent(sessionId)}/ui-state`, {
      method: 'PUT',
      body: JSON.stringify({
        scope_key: scopeKey,
        expected_revision: expectedRevision,
        payload,
      }),
    }),
  searchTranscripts: (q: string, limit = 15) =>
    fetchJson<TranscriptSearchResponse>(
      `/transcripts/search?q=${encodeURIComponent(q)}&limit=${limit}`,
    ),
  grepWorkspace: (q: string) =>
    fetchJson<GrepResponse>(`/tools/grep?q=${encodeURIComponent(q)}`),
  checkShell: (command: string, mode?: string) =>
    fetchJson<ShellCheckResponse>('/security/check-shell', {
      method: 'POST',
      body: JSON.stringify({command, mode}),
    }),
  memoriesOverview: () => fetchJson<MemoryOverviewResponse>('/memories/overview'),
  addMemoryInbox: (topicHint: string, statement: string) =>
    fetchJson<{ok: boolean; detail: string}>('/memories/inbox', {
      method: 'POST',
      body: JSON.stringify({topic_hint: topicHint, statement}),
    }),
  deleteMemoryInbox: (id: number) =>
    fetchJson<{ok: boolean; detail: string}>(`/memories/inbox/${id}`, {
      method: 'DELETE',
    }),
  consolidateMemories: () =>
    fetchJson<{ok: boolean; detail: string}>('/memories/consolidate', {
      method: 'POST',
    }),
  forgetMemory: (slug: string) =>
    fetchJson<{ok: boolean; detail: string}>(
      `/memories/topics/${encodeURIComponent(slug)}`,
      {method: 'DELETE'},
    ),
  auditList: () => fetchJson<AuditEntry[]>('/audit'),
  auditVerify: () => fetchJson<AuditVerifyReport>('/audit/verify'),
  getTimeline: () => fetchJson<TimelineResponse>('/timeline'),
  createTask: (title: string, summary?: string) =>
    fetchJson<TaskRecord>('/tasks', {
      method: 'POST',
      body: JSON.stringify({title, summary}),
    }),
  listSchedules: () => fetchJson<ScheduleRecord[]>('/schedules'),
  createSchedule: (name: string, cron: string, prompt: string) =>
    fetchJson<ScheduleRecord>('/schedules', {
      method: 'POST',
      body: JSON.stringify({name, cron, prompt}),
    }),
  deleteSchedule: (id: string) =>
    fetchJson<{ok: boolean; detail: string}>(`/schedules/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  listTopics: () => fetchJson<TopicItem[]>('/topics'),
  extractTopics: () => fetchJson<TopicItem[]>('/topics/extract', {method: 'POST'}),

  // Full Bunny Persistence & Attention Harness API
  bunnyOverview: () => fetchJson<BunnyOverview>('/bunny/overview'),
  bunnySpaces: () => fetchJson<SpaceView[]>('/bunny/spaces'),
  bunnyCreateSpace: (title: string, slug?: string, conventions?: string) =>
    fetchJson<SpaceView>('/bunny/spaces', {
      method: 'POST',
      body: JSON.stringify({title, slug, conventions}),
    }),
  bunnyUpdateBrief: (
    slug: string,
    expectedRevision: string,
    section: string | undefined,
    content: string,
  ) =>
    fetchJson<SpaceView>(`/bunny/spaces/${encodeURIComponent(slug)}/brief`, {
      method: 'PUT',
      body: JSON.stringify({expected_revision: expectedRevision, section, content}),
    }),
  bunnyAssignments: () => fetchJson<AssignmentView[]>('/bunny/assignments'),
  bunnyCreateAssignment: (
    spaceSlug: string,
    title: string,
    prompt: string,
    strictVerdictGate = false,
  ) =>
    fetchJson<AssignmentView>('/bunny/assignments', {
      method: 'POST',
      body: JSON.stringify({
        space_slug: spaceSlug,
        title,
        prompt,
        strict_verdict_gate: strictVerdictGate,
      }),
    }),
  bunnyDeliver: (assignmentId: string, deliverableText: string) =>
    fetchJson<SubmitDeliverableResult>(
      `/bunny/assignments/${encodeURIComponent(assignmentId)}/deliver`,
      {
        method: 'POST',
        body: JSON.stringify({deliverable_text: deliverableText}),
      },
    ),
  bunnyClaimVerdict: (assignmentId: string, expectedRevision: string) =>
    fetchJson<AssignmentView>(
      `/bunny/assignments/${encodeURIComponent(assignmentId)}/claim-verdict`,
      {
        method: 'POST',
        body: JSON.stringify({expected_revision: expectedRevision}),
      },
    ),
  bunnyEnqueueInbox: (
    origin: string,
    spaceSlug: string,
    assignmentId: string,
    kind: string,
    summary: string,
  ) =>
    fetchJson<unknown>('/bunny/inbox', {
      method: 'POST',
      body: JSON.stringify({
        origin,
        space_slug: spaceSlug,
        assignment_id: assignmentId,
        kind,
        summary,
      }),
    }),
  bunnyFlushInbox: () => fetchJson<unknown>('/bunny/inbox/flush', {method: 'POST'}),
  bunnyOutbox: (limit = 30) => fetchJson<OutboxEvent[]>(`/bunny/outbox?limit=${limit}`),
  bunnyAckOutbox: (id: number) =>
    fetchJson<{ok: boolean; detail: string}>(`/bunny/outbox/${id}/ack`, {method: 'POST'}),
  bunnyLedger: (scope?: string) =>
    fetchJson<LedgerOverview>(
      scope ? `/bunny/ledger?scope=${encodeURIComponent(scope)}` : '/bunny/ledger',
    ),
  bunnyAddLedger: (kind: LedgerKind, content: string, scope = 'global') =>
    fetchJson<LedgerView>('/bunny/ledger', {
      method: 'POST',
      body: JSON.stringify({kind, content, scope}),
    }),
  bunnyTransitionLedger: (id: string, status: 'active' | 'superseded' | 'done') =>
    fetchJson<LedgerView>(`/bunny/ledger/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify({status}),
    }),
  bunnyCandidates: () => fetchJson<CandidateView[]>('/bunny/candidates'),
  bunnyActCandidate: (slug: string, action: 'confirm' | 'cooldown' | 'dismiss') =>
    fetchJson<CandidateView>(
      `/bunny/candidates/${encodeURIComponent(slug)}/action`,
      {
        method: 'POST',
        body: JSON.stringify({action}),
      },
    ),
  bunnyCompactionStatus: (usedTokens = 18400, contextWindow = 128000) =>
    fetchJson<CompactionStatus>(
      `/bunny/compaction/status?used_tokens=${usedTokens}&context_window=${contextWindow}`,
    ),
  bunnyBtw: (question: string, spaceSlug?: string) =>
    fetchJson<BtwResponse>('/bunny/btw', {
      method: 'POST',
      body: JSON.stringify({question, space_slug: spaceSlug}),
    }),
};

export interface BunnyOverview {
  engine: string;
  arena_spaces_len: number;
  arena_assignments_len: number;
  arena_ledger_len: number;
  arena_candidates_len: number;
  active_slots_used: number;
  max_active_slots: number;
  queued_assignments: number;
  pending_coalesce_inbox: number;
  coalesce_window_ms: number;
  wakeups_total: number;
  wakeups_in_60s: number;
  l0_silent_count: number;
  l1_count: number;
  l2_count: number;
  coordinator_busy: boolean;
  user_typing: boolean;
  steering_preemptions: number;
  zero_token_idle: boolean;
}

export interface SpaceBrief {
  latest_progress: string;
  next_suggestion: string;
  conventions: string;
  decided: string;
  progress: string;
  open_questions: string;
  next_steps: string;
}

export interface SpaceView {
  id: string;
  slot_id: string;
  slug: string;
  title: string;
  status: string;
  revision: string;
  brief: SpaceBrief;
  brief_markdown: string;
  char_len: number;
  archive_count: number;
  assignment_count: number;
  ledger_count: number;
  updated_ms: number;
}

export interface VerifierVerdict {
  decision: 'PASS' | 'FAIL' | 'NEEDS_HUMAN';
  reason: string;
  missing: string[];
  revision: string;
}

export interface AssignmentView {
  id: string;
  slot_id: string;
  purpose: string;
  space_slug: string;
  title: string;
  status: string;
  strict_verdict_gate: boolean;
  rework_count: number;
  injected_constraints: string;
  last_verdict: VerifierVerdict | null;
  first_para_digest: string;
  token_savings_pct: number;
  created_ms: number;
  updated_ms: number;
}

export interface SubmitDeliverableResult {
  assignment: AssignmentView;
  gate_level: 'l0_silent' | 'l1_acknowledged' | 'l2_interrupt';
  action: string;
  report_preview: string;
  full_report_tokens: number;
  injected_tokens: number;
  token_savings_pct: number;
}

export interface OutboxEvent {
  id: number;
  level: 'l0_silent' | 'l1_acknowledged' | 'l2_interrupt';
  kind: string;
  space_slug: string;
  assignment_id: string;
  title: string;
  body: string;
  delivery_mode: string;
  coalesced_count: number;
  created_ms: number;
  acknowledged: boolean;
}

export type LedgerKind = 'correction' | 'constraint' | 'open_question' | 'context_gap';

export interface LedgerView {
  id: string;
  slot_id: string;
  operation_id: string;
  scope: string;
  kind: LedgerKind;
  status: 'active' | 'superseded' | 'done';
  content: string;
  superseded_by: string | null;
  created_ms: number;
  updated_ms: number;
}

export interface LedgerOverview {
  rules_budget_pct: number;
  questions_budget_pct: number;
  active_rules_count: number;
  active_questions_count: number;
  worker_constraint_excerpt: string;
  entries: LedgerView[];
}

export interface CandidateView {
  slug: string;
  title: string;
  trigger_pattern: string;
  steps: string[];
  occurrences: number;
  status: string;
  cooldown_until_ms: number;
  draft_path: string;
  updated_ms: number;
}

export interface CompactionStatus {
  level: string;
  used_tokens: number;
  utilization_pct: number;
  thresholds: {
    context_window: number;
    effective_window: number;
    soft_line: number;
    hard_line: number;
    rebuild_budget: number;
    tool_watermark_bytes: number;
  };
}

export interface BtwResponse {
  question: string;
  answer: string;
  mode: string;
  ephemeral: boolean;
  main_history_polluted: boolean;
  latency_ms: number;
  precheck_hits: number;
}
