import { parseMessage } from '../vendor/openblocks/core.mjs'
import { DEFAULT_WORKER_URL, getSharedOpenBlocksPool } from './openblocks_pool.mjs'

export { DEFAULT_WORKER_URL }

const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype'])
const MAX_STATE_KEYS = 64
const MAX_KEY_LENGTH = 80
const OPENBLOCKS_FENCE_RE = /^ {0,3}(?:`{3,}|~{3,})openblocks[ \t]*$/m

// BoardUI-matched light palette for OpenBlocks scriptless frames.
export const OPENBLOCKS_PALETTE = Object.freeze({
  bg: '#ffffff',
  panel: '#f7f8fa',
  ink: '#0f172a',
  line: '#e5e7ef',
  muted: '#666f7d',
  accent: '#2563eb',
  pill: '#eff6ff',
  good: '#15803d',
  warn: '#b45309',
  bad: '#b91c1c',
  brand: '#2563eb',
  'on-brand': '#ffffff',
})

/**
 * Fast, safe check for whether an assistant message contains a top-level
 * OpenBlocks fenced region (or a completed opening fence while streaming).
 * Ordinary ```jsx / ```tsx code examples return false.
 */
export function hasOpenBlocks(text, streaming = false) {
  const src = String(text ?? '')
  if (src.indexOf('openblocks') < 0) return false
  if (!OPENBLOCKS_FENCE_RE.test(src)) return false
  const parts = parseMessage(src, streaming)
  return parts.some(p => p.kind === 'block')
}

/**
 * Sanitize untrusted state snapshots coming from the QuickJS worker or persisted
 * uiState sidecar: accept only finite numbers and booleans with safe short keys.
 */
export function sanitizeChoices(raw) {
  const out = Object.create(null)
  if (!raw || typeof raw !== 'object') return out
  let count = 0
  for (const [key, val] of Object.entries(raw)) {
    if (count >= MAX_STATE_KEYS) break
    if (!key || key.length > MAX_KEY_LENGTH || FORBIDDEN_KEYS.has(key)) continue
    if (typeof val === 'boolean' || (typeof val === 'number' && Number.isFinite(val))) {
      out[key] = val
      count++
    }
  }
  return out
}

/**
 * Format sanitized user-adjusted OpenBlocks choices into a readable composer draft.
 */
export function formatChoicesDraft(choices) {
  const clean = sanitizeChoices(choices)
  const entries = Object.entries(clean)
  if (!entries.length) return ''
  const pairs = entries.map(([k, v]) => {
    const formatted = typeof v === 'boolean' ? (v ? '是' : '否') : String(v)
    return `${k}=${formatted}`
  })
  return `请基于我调整后的参数继续：${pairs.join('，')}`
}

/**
 * Host adapter wrapping `openblocks-ui/web` `mount()` for a single XGbot assistant message.
 * - Uses pre-warmed Worker pool + render-deduping transport for instant interactive mount.
 * - Keeps XGbot's safe Markdown renderer for surrounding prose (GFM tables + CSV export + /files/download).
 * - Persists user-modified `useValue` numeric/boolean choices via XGbot's CAS UIStateStore (`<scope>:openblocks`).
 * - Exposes a host-owned, non-auto-sending draft button when interactive parameters are active.
 * - Disposes cleanly on unmount or when message scope changes (retry / regenerate).
 */
export function createOpenBlocksAdapter(container, {
  openblocks,
  store = null,
  renderMarkdown,
  onDraft = null,
  workerURL = DEFAULT_WORKER_URL,
  pool = null,
  locale = 'zh-CN',
  theme = 'light',
  palette = OPENBLOCKS_PALETTE,
  onError = null,
  onWarning = null,
} = {}) {
  const doc = container.ownerDocument
  const mountRoot = doc.createElement('div')
  mountRoot.className = 'xg-ob-root'
  mountRoot.dataset.openblocks = 'true'

  const actionsBar = doc.createElement('div')
  actionsBar.className = 'xg-ob-actions'
  actionsBar.hidden = true

  const summaryEl = doc.createElement('span')
  summaryEl.className = 'xg-ob-summary'

  const draftBtn = doc.createElement('button')
  draftBtn.type = 'button'
  draftBtn.className = 'xg-ob-draft-btn'
  draftBtn.textContent = '带入当前参数到草稿'

  actionsBar.append(summaryEl, draftBtn)
  container.replaceChildren(mountRoot, actionsBar)

  let app = null
  let activeScope = ''
  let knownValues = Object.create(null)
  let latestChoices = Object.create(null)
  let hasUserChanges = false

  function updateActionsBar() {
    if (!onDraft || !hasUserChanges) {
      actionsBar.hidden = true
      return
    }
    const entries = Object.entries(latestChoices)
    if (!entries.length) {
      actionsBar.hidden = true
      return
    }
    const preview = entries
      .slice(0, 4)
      .map(([k, v]) => `${k}: ${typeof v === 'boolean' ? (v ? '开' : '关') : v}`)
      .join(' · ')
    summaryEl.textContent = entries.length > 4 ? `${preview} 等 ${entries.length} 项` : preview
    actionsBar.hidden = false
  }

  draftBtn.onclick = () => {
    const draft = formatChoicesDraft(latestChoices)
    if (draft) onDraft?.(draft)
  }

  function stateScopeOf(scopeKey) {
    return `${scopeKey}:openblocks`
  }

  function handleState(rawChoices) {
    const clean = sanitizeChoices(rawChoices)
    latestChoices = clean
    const stateScope = stateScopeOf(activeScope)
    for (const [k, v] of Object.entries(clean)) {
      if (!(k in knownValues)) {
        knownValues[k] = v
        continue
      }
      if (!Object.is(knownValues[k], v)) {
        knownValues[k] = v
        hasUserChanges = true
        store?.set?.(stateScope, k, v)
      }
    }
    updateActionsBar()
  }

  function ensureMounted(scopeKey, streaming) {
    if (app && activeScope === scopeKey) return
    app?.dispose()
    activeScope = scopeKey
    mountRoot.dataset.uiScope = stateScopeOf(scopeKey)

    const saved = sanitizeChoices(store?.get?.(stateScopeOf(scopeKey)))
    knownValues = Object.assign(Object.create(null), saved)
    latestChoices = Object.assign(Object.create(null), saved)
    hasUserChanges = Object.keys(saved).length > 0
    updateActionsBar()

    const activePool = pool || (workerURL === DEFAULT_WORKER_URL && typeof Worker !== 'undefined'
      ? getSharedOpenBlocksPool()
      : null)

    app = openblocks.mount(mountRoot, {
      messageId: scopeKey,
      streaming: !!streaming,
      workerURL,
      ...(activePool ? { transport: () => activePool.acquireTransport() } : {}),
      locale,
      theme,
      palette,
      initialState: { ...saved },
      renderMarkdown: (target, mdText) => {
        target.replaceChildren(renderMarkdown(mdText))
      },
      onState: handleState,
      onError: (msg, id) => {
        onError?.(msg, id)
      },
      onWarning: (msg, id) => {
        onWarning?.(msg, id)
      },
    })
  }

  return {
    update(text, scopeKey, streaming) {
      const normalizedScope = scopeKey || '0:0:1'
      ensureMounted(normalizedScope, streaming)
      app.update(String(text ?? ''), {
        streaming: !!streaming,
        messageId: normalizedScope,
      })
    },
    destroy() {
      app?.dispose()
      app = null
      activeScope = ''
      knownValues = Object.create(null)
      latestChoices = Object.create(null)
      hasUserChanges = false
      actionsBar.hidden = true
    },
  }
}
