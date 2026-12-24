import { OPENBLOCKS_PALETTE, OPENBLOCKS_DARK_PALETTE, paletteForTheme } from './openblocks_adapter.mjs'
import { attachExportOverlay, paletteCssBlock, resolveSvgVars } from './openblocks_export.mjs'

export const WIDGET_SANDBOX_URL = '/ui/widget-sandbox.html'

const SVG_CLASSES_CSS = `
.c-blue { fill: #2563eb; stroke: #1d4ed8; color: #2563eb; }
.c-green { fill: #16a34a; stroke: #15803d; color: #16a34a; }
.c-amber { fill: #d97706; stroke: #b45309; color: #d97706; }
.c-red { fill: #dc2626; stroke: #b91c1c; color: #dc2626; }
.c-purple { fill: #7c3aed; stroke: #6d28d9; color: #7c3aed; }
.c-teal { fill: #0d9488; stroke: #0f766e; color: #0d9488; }
.c-gray { fill: #6b7280; stroke: #4b5563; color: #6b7280; }
`

function escapeHtml(text) {
  return String(text ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
}

export function isAdvancedWidgetLang(lang) {
  return /^(html-widget|xg-widget)$/i.test(String(lang ?? '').trim())
}

/**
 * Strictly validate postMessage frames sent from an opaque-origin advanced widget
 * iframe before applying height changes, filling a composer draft, or exporting SVG.
 */
export function validateWidgetMessage(event, expectedSource, expectedNonce) {
  if (!event || event.source !== expectedSource) return null
  const data = event.data
  if (!data || typeof data !== 'object' || data.nonce !== expectedNonce) return null

  if (data.type === 'xg-widget:resize') {
    const raw = Number(data.height)
    if (!Number.isFinite(raw)) return null
    return { type: 'resize', height: Math.max(80, Math.min(1400, Math.ceil(raw))) }
  }
  if (data.type === 'xg-widget:prompt') {
    if (typeof data.text !== 'string') return null
    const text = data.text.trim().slice(0, 2000)
    if (!text) return null
    return { type: 'prompt', text }
  }
  if (data.type === 'xg-widget:export-result') {
    return {
      type: 'export-result',
      reqId: typeof data.reqId === 'string' ? data.reqId : '',
      svg: typeof data.svg === 'string' ? data.svg : '',
      width: Number.isFinite(Number(data.width)) ? Number(data.width) : 640,
      height: Number.isFinite(Number(data.height)) ? Number(data.height) : 320,
      pngDataUrl: typeof data.pngDataUrl === 'string' && data.pngDataUrl.startsWith('data:image/png;base64,') ? data.pngDataUrl : '',
      title: typeof data.title === 'string' ? data.title.trim().slice(0, 80) : '',
    }
  }
  return null
}

/**
 * Wrap an `html-widget` source block into a self-contained offline HTML document
 * for standalone download/sharing, with theme variables and a safe `window.xgbot` stub.
 */
export function assembleStandaloneWidgetHtml(rawSource, {
  title = 'XGbot 高级可视化',
  theme = 'light',
  palette = null,
} = {}) {
  const activeTheme = theme === 'dark' ? 'dark' : 'light'
  const activePalette = palette || (activeTheme === 'dark' ? OPENBLOCKS_DARK_PALETTE : OPENBLOCKS_PALETTE)
  return `<!doctype html>
<html lang="zh-CN" data-theme="${activeTheme}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(title)}</title>
  <style>
${paletteCssBlock(activeTheme, activePalette)}
${SVG_CLASSES_CSS}
* { box-sizing: border-box; }
body { margin: 0; padding: 20px; background: var(--bg); color: var(--ink); font: 14px/1.55 system-ui, -apple-system, "Segoe UI", sans-serif; }
  </style>
  <script>window.xgbot = { sendPrompt: function() {} };</script>
</head>
<body>
${String(rawSource ?? '')}
</body>
</html>`
}

function guessWidgetTitle(source) {
  const m = String(source ?? '').match(/<(?:h1|h2|h3|title)[^>]*>([^<]{2,60})<\/(?:h1|h2|h3|title)>/i)
  return m ? m[1].trim() : 'XGbot 高级可视化'
}

/**
 * Mount a completed `html-widget` block inside a strictly sandboxed opaque-origin
 * iframe (`/ui/widget-sandbox.html`, `sandbox="allow-scripts"`, no `allow-same-origin`,
 * dedicated networkless CSP). Includes live theme sync, validated draft feedback,
 * bounded ResizeObserver height sync, and PNG/SVG/HTML export overlay.
 */
export function createAdvancedWidget(source, { onDraft = null, onToast = null } = {}) {
  const doc = document
  const wrap = doc.createElement('div')
  wrap.className = 'xg-adv-widget'
  wrap.dataset.widget = 'html-widget'

  const header = doc.createElement('div')
  header.className = 'xg-adv-head'
  const badge = doc.createElement('span')
  badge.className = 'xg-adv-badge'
  badge.textContent = '高级沙箱视图'
  header.append(badge)

  const iframe = doc.createElement('iframe')
  iframe.className = 'xg-adv-frame'
  iframe.setAttribute('sandbox', 'allow-scripts')
  iframe.setAttribute('referrerpolicy', 'no-referrer')
  iframe.title = guessWidgetTitle(source)
  iframe.src = WIDGET_SANDBOX_URL

  wrap.append(header, iframe)

  const nonce = typeof crypto !== 'undefined' && crypto.randomUUID
    ? crypto.randomUUID()
    : Math.random().toString(36).slice(2) + Date.now().toString(36)

  const currentTheme = () => doc.documentElement?.dataset?.theme === 'dark' ? 'dark' : 'light'
  let ready = false
  const pendingExports = new Map()

  function postRender() {
    if (!iframe.contentWindow) return
    const t = currentTheme()
    iframe.contentWindow.postMessage({
      type: 'xg-widget:render',
      nonce,
      html: String(source ?? ''),
      theme: t,
      palette: paletteForTheme(t),
    }, '*')
  }

  function postTheme() {
    if (!ready || !iframe.contentWindow) return
    const t = currentTheme()
    iframe.contentWindow.postMessage({
      type: 'xg-widget:theme',
      nonce,
      theme: t,
      palette: paletteForTheme(t),
    }, '*')
  }

  function requestSandboxExport() {
    return new Promise(resolve => {
      if (!ready || !iframe.contentWindow) return resolve(null)
      const reqId = Math.random().toString(36).slice(2)
      const timer = setTimeout(() => {
        pendingExports.delete(reqId)
        resolve(null)
      }, 1500)
      pendingExports.set(reqId, result => {
        clearTimeout(timer)
        resolve(result)
      })
      iframe.contentWindow.postMessage({ type: 'xg-widget:export', nonce, reqId }, '*')
    })
  }

  const onMessage = event => {
    if (event.source !== iframe.contentWindow) return
    if (event.data?.type === 'xg-widget:ready' && !ready) {
      ready = true
      postRender()
      return
    }
    const msg = validateWidgetMessage(event, iframe.contentWindow, nonce)
    if (!msg) return
    if (msg.type === 'resize') {
      iframe.style.height = `${msg.height}px`
    } else if (msg.type === 'prompt') {
      // Never auto-send from untrusted widget JS — populate composer draft only.
      onDraft?.(msg.text)
    } else if (msg.type === 'export-result') {
      const done = pendingExports.get(msg.reqId)
      if (done) {
        pendingExports.delete(msg.reqId)
        done(msg)
      }
    }
  }
  window.addEventListener('message', onMessage)

  let themeObserver = null
  if (typeof MutationObserver !== 'undefined' && doc.documentElement) {
    themeObserver = new MutationObserver(postTheme)
    themeObserver.observe(doc.documentElement, { attributes: true, attributeFilter: ['data-theme'] })
  }

  const overlay = attachExportOverlay(wrap, async () => {
    const t = currentTheme()
    const palette = paletteForTheme(t)
    const exp = await requestSandboxExport()
    const title = exp?.title || guessWidgetTitle(source)
    return {
      title,
      html: assembleStandaloneWidgetHtml(source, { title, theme: t, palette }),
      svg: exp?.svg ? { svg: resolveSvgVars(exp.svg, palette), width: exp.width, height: exp.height } : null,
      pngDataUrl: exp?.pngDataUrl || '',
      palette,
    }
  }, { onToast })

  // Automatic cleanup if detached from DOM by Markdown re-render.
  const cleanupObserver = typeof MutationObserver !== 'undefined' ? new MutationObserver(() => {
    if (!wrap.isConnected) {
      window.removeEventListener('message', onMessage)
      themeObserver?.disconnect()
      overlay.destroy()
      cleanupObserver.disconnect()
    }
  }) : null
  queueMicrotask(() => {
    if (wrap.parentNode && cleanupObserver) {
      cleanupObserver.observe(wrap.parentNode, { childList: true })
    }
  })

  return wrap
}
