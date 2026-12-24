// Complete typed client for the Go-aligned XGbot Blood zero-GC HTTP/1.1 API.

export interface HealthResponse {
  status: string;
  engine: string;
  version: string;
  zero_gc: boolean;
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
};
