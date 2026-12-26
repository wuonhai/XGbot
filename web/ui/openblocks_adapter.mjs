import { parseMessage } from '../vendor/openblocks/core.mjs'
import { DEFAULT_WORKER_URL, getSharedOpenBlocksPool } from './openblocks_pool.mjs'

export { DEFAULT_WORKER_URL }

const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype'])
const MAX_STATE_KEYS = 64
const MAX_KEY_LENGTH = 80
const OPENBLOCKS_FENCE_RE = /^ {0,3}(?:`{3,}|~{3,})openblocks[ \t]*$/m
const NUMERIC_CELL_RE = /^[+-−]?\s*(?:¥|￥|\$|€|£)?\s*\d[\d,]*(?:\.\d+)?\s*(?:%|‰|元|万元|亿元|笔|份|人|个|单|家|天|月|年|次|ms|s)?$/i

export const OPENBLOCKS_TABLE_FIX_CSS = [
  'table{width:100%;border-collapse:collapse;text-align:start;font-variant-numeric:tabular-nums}',
  'th,td{text-align:start;padding:10px 12px;border-bottom:1px solid var(--line);vertical-align:middle}',
  'th{color:var(--muted);font-size:13px;font-weight:560;white-space:nowrap}',
  'th[data-num="1"],td[data-num="1"]{text-align:right;white-space:nowrap}',
].join('')

export function isNumericCellText(raw) {
  const s = String(raw ?? '').trim()
  if (!s) return false
  return NUMERIC_CELL_RE.test(s)
}

/**
 * Fix Chrome UA centered <th> inside OpenBlocks scriptless iframes and
 * consistently right-align numeric/currency columns (header + cells).
 */
export function alignOpenBlocksTables(frameDoc) {
  if (!frameDoc?.body) return
  if (frameDoc.head && !frameDoc.head.querySelector?.('style[data-xg-table-fix]')) {
    const st = frameDoc.createElement('style')
    st.setAttribute('data-xg-table-fix', '1')
    st.textContent = OPENBLOCKS_TABLE_FIX_CSS
    frameDoc.head.appendChild(st)
  }
  const tables = frameDoc.body.querySelectorAll?.('table') || []
  for (const table of tables) {
    const headerCells = [...(table.querySelectorAll?.('thead tr:first-child th') || [])]
    const bodyRows = [...(table.querySelectorAll?.('tbody tr') || [])]
    if (!headerCells.length || !bodyRows.length) continue
    for (let c = 0; c < headerCells.length; c++) {
      let nonEmpty = 0
      let numeric = 0
      const colCells = []
      for (const tr of bodyRows) {
        const td = tr.children?.[c]
        if (!td) continue
        colCells.push(td)
        const txt = String(td.textContent ?? '').trim()
        if (!txt || txt === '-' || txt === '—' || txt === '无') continue
        nonEmpty++
        if (isNumericCellText(txt)) numeric++
      }
      const isNumCol = nonEmpty > 0 && (numeric / nonEmpty) >= 0.6
      const th = headerCells[c]
      if (isNumCol) {
        th.setAttribute?.('data-num', '1')
        for (const td of colCells) td.setAttribute?.('data-num', '1')
      } else {
        th.removeAttribute?.('data-num')
        for (const td of colCells) td.removeAttribute?.('data-num')
      }
    }
  }
}

// Sandboxed frames cannot inherit the host's paper and ink CSS variables.
export const OPENBLOCKS_PALETTE = Object.freeze({
  bg: '#faf9f6',
  panel: '#ffffff',
  ink: '#242420',
  line: '#e5e4df',
  muted: '#676762',
  accent: '#266a5c',
  pill: '#edf5f1',
  good: '#15803d',
  warn: '#b45309',
  bad: '#b91c1c',
  brand: '#292822',
  'on-brand': '#ffffff',
})

export const OPENBLOCKS_DARK_PALETTE = Object.freeze({
  bg: '#1b1b1a',
  panel: '#272726',
  ink: '#f4f4f6',
  line: '#40403d',
  muted: '#bdc1c8',
  accent: '#91d6bf',
  pill: '#213c35',
  good: '#34d399',
  warn: '#fbbf24',
  bad: '#f87171',
  brand: '#f4f4f6',
  'on-brand': '#1b1b1a',
})

export function paletteForTheme(theme) {
  return theme === 'dark' ? OPENBLOCKS_DARK_PALETTE : OPENBLOCKS_PALETTE
}

function detectDocumentTheme(doc, explicit) {
  if (explicit === 'dark' || explicit === 'light') return explicit
  return doc?.documentElement?.dataset?.theme === 'dark' ? 'dark' : 'light'
}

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
 * Best-effort extraction of human-readable labels & units for `useValue(key, ...)`
 * state variables from OpenBlocks JSX source so feedback summaries and drafts
 * display domain names ("缓存命中率=80%") instead of raw keys ("cacheHit=80").
 */
export function extractControlLabels(source) {
  const src = String(source ?? '')
  const varToKey = new Map()
  const useValRe = /\[\s*([A-Za-z_$][\w$]*)\s*(?:,\s*[A-Za-z_$][\w$]*\s*)?\]\s*=\s*useValue\(\s*["']([^"']{1,80})["']/g
  let m
  while ((m = useValRe.exec(src))) {
    const [, varName, key] = m
    if (!FORBIDDEN_KEYS.has(key)) varToKey.set(varName, key)
  }
  const labels = Object.create(null)
  const tagRe = /<(Slider|Switch|Checkbox|Select|Tabs|Radio|Input)\b([^>]*?)\/?>/g
  while ((m = tagRe.exec(src))) {
    const attrs = m[2]
    const bind = attrs.match(/\b(?:value|checked)\s*=\s*\{\s*([A-Za-z_$][\w$]*)\s*\}/)
    if (!bind) continue
    const key = varToKey.get(bind[1])
    if (!key) continue
    const lbl = attrs.match(/\blabel\s*=\s*["']([^"']{1,60})["']/)
    if (!lbl) continue
    const unit = attrs.match(/\bunit\s*=\s*["']([^"']{1,16})["']/)
    labels[key] = { label: lbl[1].trim(), unit: unit ? unit[1].trim() : '' }
  }
  return labels
}

/**
 * Format sanitized user-adjusted OpenBlocks choices into a readable composer draft.
 */
export function formatChoicesDraft(choices, controlLabels = null) {
  const clean = sanitizeChoices(choices)
  const entries = Object.entries(clean)
  if (!entries.length) return ''
  const pairs = entries.map(([k, v]) => {
    const meta = controlLabels && Object.prototype.hasOwnProperty.call(controlLabels, k) ? controlLabels[k] : null
    const name = meta?.label || k
    const formatted = typeof v === 'boolean' ? (v ? '是' : '否') : `${v}${meta?.unit || ''}`
    return `${name}=${formatted}`
  })
  return `请基于我调整后的参数继续：${pairs.join('，')}`
}

/**
 * Host adapter wrapping `openblocks-ui/web` `mount()` for a single XGbot assistant message.
 * - Uses pre-warmed Worker pool + render-deduping transport for instant interactive mount.
 * - Synchronizes light/dark theme dynamically via `app.appearance({ theme, palette })`.
 * - Keeps XGbot's safe Markdown renderer (with document cards & quick replies) for surrounding prose.
 * - Persists user-modified `useValue` numeric/boolean choices via XGbot's CAS UIStateStore (`<scope>:openblocks`).
 * - Exposes host-owned, explicit user-triggered draft & follow-up controls + optional export overlay hook.
 * - Disposes cleanly on unmount or when message scope changes (retry / regenerate).
 */
export function createOpenBlocksAdapter(container, {
  openblocks,
  store = null,
  renderMarkdown,
  onDraft = null,
  onAsk = null,
  onMountedPart = null,
  workerURL = DEFAULT_WORKER_URL,
  pool = null,
  locale = 'zh-CN',
  theme = 'auto',
  palette = null,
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
  draftBtn.textContent = '填入草稿'

  actionsBar.append(summaryEl, draftBtn)
  let askBtn = null
  if (onAsk) {
    askBtn = doc.createElement('button')
    askBtn.type = 'button'
    askBtn.className = 'xg-ob-ask-btn'
    askBtn.textContent = '按此方案追问'
    actionsBar.append(askBtn)
  }
  container.replaceChildren(mountRoot, actionsBar)

  let app = null
  let activeScope = ''
  let activeTheme = detectDocumentTheme(doc, theme)
  let knownValues = Object.create(null)
  let latestChoices = Object.create(null)
  let controlLabels = Object.create(null)
  let hasUserChanges = false
  let themeObserver = null
  let frameMountObserver = null
  const enhancedFrames = new WeakSet()
  const frameDocObservers = new Map()
  let lastSource = ''

  function enhanceIframe(iframe) {
    if (!iframe) return
    const apply = () => {
      let fdoc
      try { fdoc = iframe.contentDocument } catch { return }
      if (!fdoc?.body) return
      alignOpenBlocksTables(fdoc)
      const prev = frameDocObservers.get(iframe)
      if (prev?.doc === fdoc) return
      if (prev) prev.obs.disconnect()
      if (typeof MutationObserver !== 'undefined') {
        let scheduled = false
        const obs = new MutationObserver(() => {
          if (scheduled) return
          scheduled = true
          queueMicrotask(() => {
            scheduled = false
            try { alignOpenBlocksTables(iframe.contentDocument) } catch { /* detached */ }
          })
        })
        obs.observe(fdoc.body, { childList: true, subtree: true, characterData: true })
        frameDocObservers.set(iframe, { doc: fdoc, obs })
      }
    }
    apply()
    if (!enhancedFrames.has(iframe)) {
      enhancedFrames.add(iframe)
      iframe.addEventListener?.('load', apply)
    }
  }

  function enhanceMountedFrames() {
    const frames = mountRoot.querySelectorAll?.('iframe') || []
    for (const ifr of frames) enhanceIframe(ifr)
  }

  function attachFrameObserver() {
    if (frameMountObserver || typeof MutationObserver === 'undefined') return
    try {
      frameMountObserver = new MutationObserver(() => enhanceMountedFrames())
      frameMountObserver.observe(mountRoot, { childList: true, subtree: true })
    } catch {
      frameMountObserver = null
    }
  }

  function effectivePalette(t) {
    return palette || paletteForTheme(t)
  }

  function updateActionsBar() {
    if ((!onDraft && !onAsk) || !hasUserChanges) {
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
      .map(([k, v]) => {
        const meta = Object.prototype.hasOwnProperty.call(controlLabels, k) ? controlLabels[k] : null
        const name = meta?.label || k
        const val = typeof v === 'boolean' ? (v ? '开' : '关') : `${v}${meta?.unit || ''}`
        return `${name}: ${val}`
      })
      .join(' · ')
    summaryEl.textContent = entries.length > 4 ? `${preview} 等 ${entries.length} 项` : preview
    actionsBar.hidden = false
  }

  draftBtn.onclick = () => {
    const draft = formatChoicesDraft(latestChoices, controlLabels)
    if (draft) onDraft?.(draft)
  }
  if (askBtn) {
    askBtn.onclick = () => {
      const draft = formatChoicesDraft(latestChoices, controlLabels)
      if (draft) onAsk?.(draft)
    }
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

  function applyTheme(nextTheme) {
    const normalized = nextTheme === 'dark' ? 'dark' : 'light'
    if (normalized === activeTheme) return
    activeTheme = normalized
    app?.appearance?.({ theme: activeTheme, palette: effectivePalette(activeTheme) })
  }

  function attachThemeObserver() {
    if (themeObserver || theme === 'light' || theme === 'dark') return
    if (typeof MutationObserver === 'undefined' || !doc?.documentElement) return
    try {
      themeObserver = new MutationObserver(() => {
        applyTheme(detectDocumentTheme(doc, 'auto'))
      })
      themeObserver.observe(doc.documentElement, { attributes: true, attributeFilter: ['data-theme'] })
    } catch {
      themeObserver = null
    }
  }

  function ensureMounted(scopeKey, streaming) {
    if (app && activeScope === scopeKey) return
    app?.dispose()
    activeScope = scopeKey
    activeTheme = detectDocumentTheme(doc, theme)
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
      theme: activeTheme,
      palette: effectivePalette(activeTheme),
      initialState: { ...saved },
      renderMarkdown: (target, mdText, isStreaming) => {
        target.replaceChildren(renderMarkdown(mdText, !!isStreaming))
      },
      onState: handleState,
      onError: (msg, id) => {
        onError?.(msg, id)
      },
      onWarning: (msg, id) => {
        onWarning?.(msg, id)
      },
    })
    attachThemeObserver()
    attachFrameObserver()
    enhanceMountedFrames()
  }

  return {
    update(text, scopeKey, streaming) {
      const src = String(text ?? '')
      lastSource = src
      controlLabels = extractControlLabels(src)
      const normalizedScope = scopeKey || '0:0:1'
      ensureMounted(normalizedScope, streaming)
      app.update(src, {
        streaming: !!streaming,
        messageId: normalizedScope,
      })
      enhanceMountedFrames()
      updateActionsBar()
      if (!streaming && onMountedPart) {
        onMountedPart(mountRoot, { source: src, choices: latestChoices, labels: controlLabels, theme: activeTheme })
      }
    },
    setTheme: applyTheme,
    getSnapshot() {
      return { source: lastSource, choices: { ...latestChoices }, labels: { ...controlLabels }, theme: activeTheme }
    },
    destroy() {
      themeObserver?.disconnect()
      themeObserver = null
      frameMountObserver?.disconnect()
      frameMountObserver = null
      for (const entry of frameDocObservers.values()) entry.obs.disconnect()
      frameDocObservers.clear()
      app?.dispose()
      app = null
      activeScope = ''
      knownValues = Object.create(null)
      latestChoices = Object.create(null)
      controlLabels = Object.create(null)
      hasUserChanges = false
      actionsBar.hidden = true
    },
  }
}
