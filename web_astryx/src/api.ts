// Typed client for the XGbot Blood zero-GC HTTP/1.1 API.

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

export interface MemoryTopic {
  slug: string;
  title: string;
  summary: string;
  updated_ms: number;
}

export interface MemoryOverviewResponse {
  topics: MemoryTopic[];
  tombstone_ttl_days: number;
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
  tools: () => fetchJson<ToolSpec[]>('/tools'),
  listSessions: () => fetchJson<SessionInfo[]>('/sessions'),
  createSession: (name?: string, permissionMode = 'default') =>
    fetchJson<SessionInfo>('/sessions', {
      method: 'POST',
      body: JSON.stringify({name, permission_mode: permissionMode}),
    }),
  setPermissionMode: (sessionId: string, permissionMode: string) =>
    fetchJson<{sessionId: string; permissionMode: string}>(
      `/sessions/${encodeURIComponent(sessionId)}/permission-mode`,
      {
        method: 'PUT',
        body: JSON.stringify({permissionMode}),
      },
    ),
  sendPrompt: (sessionId: string, message: string) =>
    fetchJson<PromptResponse>(
      `/sessions/${encodeURIComponent(sessionId)}/prompt`,
      {
        method: 'POST',
        body: JSON.stringify({message}),
      },
    ),
  searchTranscripts: (q: string, limit = 12) =>
    fetchJson<TranscriptSearchResponse>(
      `/transcripts/search?q=${encodeURIComponent(q)}&limit=${limit}`,
    ),
  grepWorkspace: (q: string) =>
    fetchJson<GrepResponse>(`/tools/grep?q=${encodeURIComponent(q)}`),
  memoriesOverview: () => fetchJson<MemoryOverviewResponse>('/memories/overview'),
  addMemoryInbox: (topicHint: string, statement: string) =>
    fetchJson<{ok: boolean; detail: string}>('/memories/inbox', {
      method: 'POST',
      body: JSON.stringify({topic_hint: topicHint, statement}),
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
};
