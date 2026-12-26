import { OPENBLOCKS_PALETTE, OPENBLOCKS_DARK_PALETTE, paletteForTheme } from './openblocks_adapter.mjs'

function escapeHtml(text) {
  return String(text ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
}

function escapeStyleClose(css) {
  return String(css ?? '').replace(/<\/style/gi, '<\\/style')
}

function stripScripts(html) {
  return String(html ?? '').replace(/<script\b[\s\S]*?<\/script>/gi, '')
}

export function slugifyTitle(text, fallback = 'xgbot-visual') {
  const cleaned = String(text ?? '')
    .trim()
    .replace(/[\\/:*?"<>|\s]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 64)
  return cleaned || fallback
}

/**
 * Resolve CSS `var(--token)` references inside an exported SVG string using the
 * active palette so standalone .svg and rasterized .png files preserve theme colors.
 */
export function resolveSvgVars(svgMarkup, palette = OPENBLOCKS_PALETTE) {
  const p = palette || OPENBLOCKS_PALETTE
  return String(svgMarkup ?? '').replace(/var\(\s*--([a-zA-Z0-9_-]+)\s*(?:,\s*([^)]+))?\)/g, (_, name, fb) => {
    if (Object.prototype.hasOwnProperty.call(p, name) && p[name]) return p[name]
    if (fb && fb.trim()) return fb.trim()
    return name === 'ink' ? OPENBLOCKS_PALETTE.ink : OPENBLOCKS_PALETTE.muted
  })
}

export function rowsToCsv(rows) {
  const esc = cell => {
    const s = String(cell ?? '')
    return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
  }
  return '\uFEFF' + rows.map(r => r.map(esc).join(',')).join('\r\n')
}

export function extractChoicesCsv(choices, labels = null) {
  if (!choices || typeof choices !== 'object') return ''
  const entries = Object.entries(choices)
  if (!entries.length) return ''
  const rows = [['参数', '数值', '单位']]
  for (const [k, v] of entries) {
    const meta = labels && Object.prototype.hasOwnProperty.call(labels, k) ? labels[k] : null
    const name = meta?.label || k
    const val = typeof v === 'boolean' ? (v ? '是' : '否') : String(v)
    const unit = typeof v === 'boolean' ? '' : (meta?.unit || '')
    rows.push([name, val, unit])
  }
  return rowsToCsv(rows)
}

export function paletteCssBlock(theme, palette) {
  const p = palette || paletteForTheme(theme)
  const vars = Object.entries(p).map(([k, v]) => `  --${k}: ${v};`).join('\n')
  return `:root {\n  color-scheme: ${theme === 'dark' ? 'dark' : 'light'};\n${vars}\n}`
}

export function buildStandaloneHtml({
  title = 'XGbot 可视化快照',
  bodyHtml = '',
  styleCss = '',
  theme = 'light',
  palette = null,
} = {}) {
  const activeTheme = theme === 'dark' ? 'dark' : 'light'
  const activePalette = palette || (activeTheme === 'dark' ? OPENBLOCKS_DARK_PALETTE : OPENBLOCKS_PALETTE)
  const safeBody = stripScripts(bodyHtml)
  const safeCss = stripScripts(escapeStyleClose(styleCss))
  return `<!doctype html>
<html lang="zh-CN" data-theme="${activeTheme}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(title)}</title>
  <style>
${paletteCssBlock(activeTheme, activePalette)}
body { margin: 0; padding: 24px; background: var(--bg); color: var(--ink); font: 14px/1.55 system-ui, -apple-system, "Segoe UI", sans-serif; }
.xg-export-wrap { max-width: 820px; margin: 0 auto; display: grid; gap: 14px; }
${safeCss}
  </style>
</head>
<body>
  <div class="xg-export-wrap">${safeBody}</div>
</body>
</html>`
}

export function triggerFileDownload(content, filename, mime = 'text/plain;charset=utf-8') {
  const blob = content instanceof Blob ? content : new Blob([content], { type: mime })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  document.body.append(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 10000)
}

function findPrimarySvg(doc) {
  if (!doc?.querySelectorAll) return null
  const svgs = [...doc.querySelectorAll('svg')]
  let best = null
  let bestArea = 0
  for (const svg of svgs) {
    const rect = svg.getBoundingClientRect?.()
    const w = rect?.width || Number(svg.getAttribute('width')) || 0
    const h = rect?.height || Number(svg.getAttribute('height')) || 0
    if (w < 60 && h < 60) continue
    const area = Math.max(w, 1) * Math.max(h, 1)
    if (area > bestArea) {
      bestArea = area
      best = svg
    }
  }
  return best
}

function serializeSvgElement(svg, palette) {
  const clone = svg.cloneNode(true)
  if (!clone.getAttribute('xmlns')) clone.setAttribute('xmlns', 'http://www.w3.org/2000/svg')
  const rect = svg.getBoundingClientRect?.()
  const w = Math.round(rect?.width || Number(svg.getAttribute('width')) || 640)
  const h = Math.round(rect?.height || Number(svg.getAttribute('height')) || 320)
  if (!clone.getAttribute('width')) clone.setAttribute('width', String(w))
  if (!clone.getAttribute('height')) clone.setAttribute('height', String(h))
  if (!clone.getAttribute('viewBox')) clone.setAttribute('viewBox', `0 0 ${w} ${h}`)
  const xml = new XMLSerializer().serializeToString(clone)
  return { svg: resolveSvgVars(xml, palette), width: w, height: h }
}

/**
 * Rasterize a standalone SVG string to a crisp 2x PNG Blob using a data: URL
 * (fully compatible with XGbot's strict `img-src 'self' data: https:` CSP).
 */
export function svgToPngBlob(svgMarkup, { width = 640, height = 320, scale = 2, background = '#ffffff' } = {}) {
  return new Promise((resolve, reject) => {
    const img = new Image()
    img.onload = () => {
      try {
        const w = Math.max(1, Math.round(width || img.naturalWidth || 640))
        const h = Math.max(1, Math.round(height || img.naturalHeight || 320))
        const canvas = document.createElement('canvas')
        canvas.width = w * scale
        canvas.height = h * scale
        const ctx = canvas.getContext('2d')
        ctx.scale(scale, scale)
        ctx.fillStyle = background
        ctx.fillRect(0, 0, w, h)
        ctx.drawImage(img, 0, 0, w, h)
        canvas.toBlob(blob => {
          if (blob) resolve(blob)
          else reject(Error('PNG 编码失败'))
        }, 'image/png')
      } catch (err) {
        reject(err)
      }
    }
    img.onerror = () => reject(Error('SVG 渲染为图片失败'))
    img.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(svgMarkup)
  })
}

/**
 * Inspect all mounted OpenBlocks iframes inside `mountRoot` to collect live
 * rendered HTML, styles, primary chart SVG, and table/parameter CSV data.
 */
export function inspectOpenBlocksRoot(mountRoot, { choices = null, labels = null, theme = 'light' } = {}) {
  const activeTheme = theme === 'dark' ? 'dark' : 'light'
  const palette = paletteForTheme(activeTheme)
  const iframes = [...mountRoot.querySelectorAll('iframe')]
  const styleParts = []
  const bodyParts = []
  let primarySvg = null
  let primaryArea = 0
  let title = ''
  let csv = ''

  for (const ifr of iframes) {
    let doc
    try { doc = ifr.contentDocument } catch { continue }
    if (!doc?.body) continue
    if (!title) {
      const h = doc.body.querySelector('h1,h2,h3,strong,[role="heading"]')
      if (h?.textContent?.trim()) title = h.textContent.trim()
    }
    for (const st of doc.querySelectorAll('style')) {
      if (st.textContent) styleParts.push(st.textContent)
    }
    bodyParts.push(`<section class="xg-ob-frame-snap">${doc.body.innerHTML}</section>`)

    const svg = findPrimarySvg(doc)
    if (svg) {
      const rect = svg.getBoundingClientRect?.()
      const area = Math.max(rect?.width || 0, 1) * Math.max(rect?.height || 0, 1)
      if (area >= primaryArea) {
        primaryArea = area
        primarySvg = serializeSvgElement(svg, palette)
      }
    }

    if (!csv) {
      const table = doc.body.querySelector('table')
      if (table) {
        const rows = [...table.querySelectorAll('tr')].map(tr =>
          [...tr.querySelectorAll('th,td')].map(td => td.textContent.trim()),
        ).filter(r => r.length)
        if (rows.length) csv = rowsToCsv(rows)
      }
    }
  }

  if (!csv) csv = extractChoicesCsv(choices, labels)
  const html = bodyParts.length
    ? buildStandaloneHtml({
        title: title || 'XGbot 交互视图',
        bodyHtml: bodyParts.join('\n'),
        styleCss: [...new Set(styleParts)].join('\n'),
        theme: activeTheme,
        palette,
      })
    : ''

  return {
    title: title || 'XGbot 交互视图',
    html,
    svg: primarySvg,
    csv,
    theme: activeTheme,
    palette,
  }
}

/**
 * Attach a discreet, keyboard-accessible export menu overlay to a visual host
 * container (OpenBlocks container or Advanced HTML Widget).
 *
 * `getPayload()` may return sync or async `{ title, html, svg, pngDataUrl, csv, palette }`.
 */
export function attachExportOverlay(hostEl, getPayload, { onToast = null } = {}) {
  const doc = hostEl.ownerDocument
  if (!doc?.createElement) return { destroy() {} }
  const existing = hostEl.querySelector?.(':scope > .xg-export-bar')
  if (existing) existing.remove()

  const bar = doc.createElement('div')
  bar.className = 'xg-export-bar'

  const trigger = doc.createElement('button')
  trigger.type = 'button'
  trigger.className = 'xg-export-trigger'
  trigger.textContent = '导出'
  trigger.ariaLabel = '导出可视化'
  trigger.setAttribute('aria-haspopup', 'menu')
  trigger.setAttribute('aria-expanded', 'false')

  const menu = doc.createElement('div')
  menu.className = 'xg-export-menu'
  menu.setAttribute('role', 'menu')
  menu.hidden = true

  let open = false
  const close = () => {
    if (!open) return
    open = false
    menu.hidden = true
    trigger.setAttribute('aria-expanded', 'false')
  }

  function addItem(label, handler) {
    const b = doc.createElement('button')
    b.type = 'button'
    b.className = 'xg-export-item'
    b.setAttribute('role', 'menuitem')
    b.textContent = label
    b.onclick = async e => {
      e.stopPropagation()
      close()
      try { await handler() }
      catch (err) { onToast?.('导出失败：' + (err?.message || err)) }
    }
    menu.append(b)
    return b
  }

  trigger.onclick = async e => {
    e.stopPropagation()
    if (open) {
      close()
      return
    }
    const payload = await getPayload()
    if (!payload) return
    menu.replaceChildren()
    const base = slugifyTitle(payload.title)
    if (payload.svg || payload.pngDataUrl) {
      addItem('导出 PNG 图片', async () => {
        if (payload.pngDataUrl) {
          const res = await fetch(payload.pngDataUrl)
          triggerFileDownload(await res.blob(), `${base}.png`, 'image/png')
          return
        }
        const blob = await svgToPngBlob(payload.svg.svg, {
          width: payload.svg.width,
          height: payload.svg.height,
          background: payload.palette?.panel || '#ffffff',
        })
        triggerFileDownload(blob, `${base}.png`, 'image/png')
      })
    }
    if (payload.svg) {
      addItem('导出 SVG 矢量图', () => {
        triggerFileDownload(payload.svg.svg, `${base}.svg`, 'image/svg+xml;charset=utf-8')
      })
    }
    if (payload.csv) {
      addItem('导出数据 CSV', () => {
        triggerFileDownload(payload.csv, `${base}.csv`, 'text/csv;charset=utf-8')
      })
    }
    if (payload.html) {
      addItem('下载独立 HTML', () => {
        triggerFileDownload(payload.html, `${base}.html`, 'text/html;charset=utf-8')
      })
      addItem('复制 HTML 代码', async () => {
        await navigator.clipboard.writeText(payload.html)
        onToast?.('已复制独立 HTML 到剪贴板')
      })
    }
    if (!menu.children.length) return
    open = true
    menu.hidden = false
    trigger.setAttribute('aria-expanded', 'true')
  }

  const onDocPointer = e => {
    if (open && !bar.contains(e.target)) close()
  }
  const onDocKey = e => {
    if (open && e.key === 'Escape') {
      e.stopPropagation()
      close()
      trigger.focus()
    }
  }
  doc.addEventListener?.('pointerdown', onDocPointer)
  doc.addEventListener?.('keydown', onDocKey)

  bar.append(trigger, menu)
  hostEl.append(bar)
  return {
    destroy() {
      close()
      doc.removeEventListener?.('pointerdown', onDocPointer)
      doc.removeEventListener?.('keydown', onDocKey)
      bar.remove()
    },
  }
}

/**
 * Attach an export trigger cleanly to the top-right corner of EACH OpenBlocks
 * interactive block (`[data-ob-part]` containing an `<iframe>`), rather than
 * stranding a single button at the very bottom of the whole message.
 */
export function attachOpenBlocksPartExports(obRoot, getSnapshot, { onToast = null } = {}) {
  const handles = new Map()

  const sync = () => {
    const parts = [...(obRoot.querySelectorAll?.(':scope > [data-ob-part]') || [])]
    const active = new Set()
    for (const part of parts) {
      if (!part.querySelector?.(':scope > iframe')) continue
      active.add(part)
      if (!handles.has(part)) {
        handles.set(part, attachExportOverlay(
          part,
          () => inspectOpenBlocksRoot(part, getSnapshot()),
          { onToast },
        ))
      }
    }
    for (const [part, handle] of handles) {
      if (!active.has(part)) {
        handle.destroy()
        handles.delete(part)
      }
    }
  }

  sync()
  let obs = null
  if (typeof MutationObserver !== 'undefined') {
    try {
      obs = new MutationObserver(sync)
      obs.observe(obRoot, { childList: true, subtree: true })
    } catch {
      obs = null
    }
  }

  return {
    sync,
    destroy() {
      obs?.disconnect()
      obs = null
      for (const handle of handles.values()) handle.destroy()
      handles.clear()
    },
  }
}
