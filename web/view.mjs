import { $, el, icon, button } from './dom.mjs'
import { active } from './events.mjs'
import { Timeline } from './timeline.mjs'
import { groupState, toolBody, toolRenderer } from './tools.mjs'
import { createRichBodyRenderer } from './ui/renderer.mjs'

let toastTimer
export function dismissToast() {
  clearTimeout(toastTimer)
  const node = $('#toast')
  if (!node) return
  node.hidden = true
  node.replaceChildren()
}
export function toast(message, undo = null) {
  const node = $('#toast')
  if (!node) return
  node.replaceChildren(el('span', 'toast-msg', message))
  if (undo) node.append(button('撤销', () => { dismissToast(); undo() }))
  node.hidden = false
  clearTimeout(toastTimer)
  toastTimer = setTimeout(dismissToast, undo ? 6500 : 3500)
}

const httpErrorHints = {
  401: '密钥无效或未配置',
  402: '账户余额不足',
  403: '无访问权限',
  404: '模型或接口不存在',
  429: '请求过于频繁，请稍后重试',
  500: '上游服务内部错误',
  502: '上游网关错误',
  503: '上游服务暂不可用',
  504: '上游响应超时',
}

export function formatError(raw) {
  const text = String(raw ?? '').trim()
  if (!text) return ''
  const match = /^(?:HTTP\s+|API\s+error\s*\(?|Error\s*\(?)?(\d{3})\)?(?:\s+[^:{]+)?(?::|\s+)\s*(\{[\s\S]*\})$/i.exec(text)
  if (match) {
    try {
      const code = Number(match[1])
      const parsed = JSON.parse(match[2])
      const msg = parsed?.error?.message || parsed?.message || (typeof parsed?.error === 'string' ? parsed.error : '')
      if (msg) {
        const hint = httpErrorHints[code]
        return `HTTP ${code}${hint ? `（${hint}）` : ''} · ${String(msg).trim()}`
      }
    } catch { /* Fall through to raw text. */ }
  }
  return text
}

function copy(text) {
  let resetTimer
  const node = button('', async () => {
    try {
      await navigator.clipboard.writeText(text)
      node.classList.add('copied')
      node.title = '已复制'
      node.replaceChildren(icon('check'))
      clearTimeout(resetTimer)
      resetTimer = setTimeout(() => {
        node.classList.remove('copied')
        node.title = '复制'
        node.replaceChildren(icon('copy'))
      }, 1400)
    } catch { toast('无法访问剪贴板，请选中文本复制') }
  }, 'icon', 'copy')
  node.title = '复制'
  node.setAttribute('aria-label', '复制')
  return node
}

// Safe text-only Markdown renderer. No raw HTML, image requests, or javascript: links.
function inline(parent, text) {
  const tokens = /`([^`\n]+)`|\*\*([^*\n]+?)\*\*|(?<!\w)__([^_\n]+?)__(?!\w)|~~([^~\n]+?)~~|\*([^\s*](?:[^*\n]*?[^\s*])?)\*|\[([^\]\n]+)\]\(((?:https?:\/\/|\/files\/download\?)[^)\s]+)\)/gi
  let last = 0
  for (const m of text.matchAll(tokens)) {
    if (m.index > last) parent.append(text.slice(last, m.index))
    let node
    if (m[1] != null) node = el('code', '', m[1])
    else if (m[2] != null || m[3] != null) node = el('strong', '', m[2] ?? m[3])
    else if (m[4] != null) node = el('del', '', m[4])
    else if (m[5] != null) node = el('em', '', m[5])
    else {
      const href = m[7]
      const isDl = href.startsWith('/files/download?')
      node = el('a', isDl ? 'xg-dl-link' : '', m[6])
      node.href = href
      if (isDl) {
        node.setAttribute('download', '')
        node.prepend(icon('down'))
      } else {
        node.target = '_blank'
        node.rel = 'noopener noreferrer'
      }
    }
    parent.append(node)
    last = m.index + m[0].length
  }
  if (last < text.length) parent.append(text.slice(last))
}

function downloadMatrixCSV(headers, bodyRows) {
  const esc = s => {
    const str = String(s ?? '')
    return /[",\r\n]/.test(str) ? `"${str.replace(/"/g, '""')}"` : str
  }
  const csv = '\uFEFF' + [headers.map(esc).join(','), ...bodyRows.map(r => r.map(esc).join(','))].join('\r\n')
  const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = '数据表导出.csv'
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function splitTableCells(line) {
  let trimmed = line.trim()
  if (trimmed.startsWith('|')) trimmed = trimmed.slice(1)
  if (trimmed.endsWith('|')) trimmed = trimmed.slice(0, -1)
  return trimmed.split('|').map(c => c.trim())
}

function parseTableAlign(line) {
  const trimmed = line.trim()
  if (!trimmed.includes('|')) return null
  const cells = splitTableCells(trimmed)
  if (!cells.length || cells.some(c => !/^:?-+:?$/.test(c))) return null
  return cells.map(c => c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : 'left')
}

function renderCodeBlock(lang, source) {
  const wrap = el('div', 'source')
  const head = el('div', 'code-head')
  head.append(el('span', 'code-lang', lang || 'text'), copy(source))
  const pre = el('pre')
  pre.append(el('code', '', source))
  wrap.append(head, pre)
  return wrap
}

export function markdown(text) {
  const out = document.createDocumentFragment()
  const lines = String(text ?? '').replace(/\r\n?/g, '\n').split('\n')
  let para = null
  let quote = null
  const listStack = []
  const flushFlow = () => { para = null; quote = null; listStack.length = 0 }

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i]
    const trimmed = raw.trim()

    // Fenced code blocks (supports 3+ backticks or tildes cleanly)
    const openFence = /^(`{3,}|~{3,})(.*)$/.exec(trimmed)
    if (openFence) {
      flushFlow()
      const marker = openFence[1]
      const lang = openFence[2].trim().split(/\s+/)[0] || ''
      const body = []
      for (i++; i < lines.length; i++) {
        const closeLine = lines[i].trim()
        if (closeLine.length >= marker.length && closeLine[0] === marker[0] && /^(`+|~+)$/.test(closeLine)) break
        body.push(lines[i])
      }
      out.append(renderCodeBlock(lang, body.join('\n').trimEnd()))
      continue
    }

    if (!trimmed) { flushFlow(); continue }

    // GFM tables: header row + delimiter row + body rows
    if (raw.includes('|') && i + 1 < lines.length) {
      const aligns = parseTableAlign(lines[i + 1])
      if (aligns) {
        flushFlow()
        const headers = splitTableCells(raw).slice(0, aligns.length)
        const rawRows = []
        const wrap = el('div', 'md-table-wrap')
        const scrollWrap = el('div', 'md-table-scroll')
        const table = el('table', 'md-table')
        const thead = el('thead')
        const hr = el('tr')
        for (let c = 0; c < aligns.length; c++) {
          const th = el('th')
          if (aligns[c] !== 'left') th.style.textAlign = aligns[c]
          inline(th, headers[c] ?? '')
          hr.append(th)
        }
        thead.append(hr)
        const tbody = el('tbody')
        for (i += 2; i < lines.length; i++) {
          const rowLine = lines[i].trim()
          if (!rowLine || !rowLine.includes('|')) { i--; break }
          const cells = splitTableCells(rowLine)
          const rowVals = []
          const tr = el('tr')
          for (let c = 0; c < aligns.length; c++) {
            const td = el('td')
            if (aligns[c] !== 'left') td.style.textAlign = aligns[c]
            const val = cells[c] ?? ''
            rowVals.push(val)
            inline(td, val)
            tr.append(td)
          }
          rawRows.push(rowVals)
          tbody.append(tr)
        }
        table.append(thead, tbody)
        scrollWrap.append(table)
        if (rawRows.length > 0 && typeof URL !== 'undefined' && typeof Blob !== 'undefined') {
          const bar = el('div', 'md-table-bar')
          bar.append(
            el('span', 'xg-dt-count', `共 ${rawRows.length} 条`),
            button('导出 CSV', () => downloadMatrixCSV(headers, rawRows), 'xg-dt-btn'),
          )
          wrap.append(bar)
        }
        wrap.append(scrollWrap)
        out.append(wrap)
        continue
      }
    }

    // Horizontal rule
    if (/^(?:[-*_]\s*){3,}$/.test(trimmed)) {
      flushFlow()
      out.append(el('hr'))
      continue
    }

    // Headings (# -> h2, ## -> h3, ###+ -> h4)
    const heading = /^(#{1,6})\s+(.*)$/.exec(trimmed)
    if (heading) {
      flushFlow()
      const tag = heading[1].length === 1 ? 'h2' : heading[1].length === 2 ? 'h3' : 'h4'
      const h = el(tag)
      inline(h, heading[2])
      out.append(h)
      continue
    }

    // Blockquotes
    const bq = /^\s*>\s?(.*)$/.exec(raw)
    if (bq) {
      para = null
      listStack.length = 0
      if (!quote) out.append(quote = el('blockquote'))
      else quote.append(el('br'))
      inline(quote, bq[1])
      continue
    }
    quote = null

    // Ordered & unordered lists with nesting & start preservation
    const list = /^(\s*)(?:([-+*])|(\d+)\.)\s+(.*)$/.exec(raw)
    if (list) {
      para = null
      const indent = list[1].replace(/\t/g, '  ').length
      const kind = list[2] ? 'ul' : 'ol'
      const startNum = list[3] ? Number(list[3]) : 1
      while (listStack.length && indent < listStack.at(-1).indent) listStack.pop()
      if (listStack.length && indent > listStack.at(-1).indent && listStack.at(-1).lastLi) {
        const nested = el(kind)
        if (kind === 'ol' && startNum !== 1) nested.start = startNum
        listStack.at(-1).lastLi.append(nested)
        listStack.push({ indent, kind, list: nested, lastLi: null })
      } else {
        if (listStack.length && listStack.at(-1).kind !== kind) listStack.pop()
        if (!listStack.length) {
          const rootList = el(kind)
          if (kind === 'ol' && startNum !== 1) rootList.start = startNum
          out.append(rootList)
          listStack.push({ indent, kind, list: rootList, lastLi: null })
        }
      }
      const item = el('li')
      inline(item, list[4])
      listStack.at(-1).list.append(item)
      listStack.at(-1).lastLi = item
      continue
    }
    listStack.length = 0

    // Paragraph
    if (!para) out.append(para = el('p'))
    else para.append(el('br'))
    inline(para, raw)
  }
  return out
}

const phase = {
  skipped: '已跳过',
  preparing: '准备中', running: '执行中', approval: '等待审批', done: '已完成',
  paused: '待恢复', failed: '失败', interrupted: '已中断', review: '待核实',
}

function groupLabel(members, renderer, state) {
  if (renderer.group === '读取') {
    const paths = new Set(members.map(r => r.args?.path).filter(Boolean))
    if (state === 'done' && paths.size === members.length) return '已读取 ' + paths.size + ' 个文件'
  }
  return members.length + ' 次' + renderer.group
}

const STEP_FOLD_DWELL_MS = 2000
const STEP_HANDOFF_MS = 450
const GROUP_MAX_OPEN_STEPS = 7
const GROUP_DONE_DWELL_MS = 1800

// Shared shell for a single call, thinking block or group. Body creation is
// deferred until expanded. Supports progressive live preview -> auto-fold while
// always yielding to explicit user clicks.
function disclosure(node, decide, child = false) {
  const head = el('button', 'line')
  head.type = 'button'
  const glyph = el('span', 'glyph')
  const label = el('span', 'label')
  const summary = el('span', 'summary')
  const status = el('span', 'phase')
  const detail = el('div', 'detail')
  const content = el('div')
  const box = el('div', 'inner')
  detail.append(content)
  head.append(glyph, label, summary, status, icon('chevron'))
  node.append(head, detail)
  let manual, autoOpen = false, wasActive = false, foldTimer = null
  let members, last, description, dirty, children = []

  function clearFoldTimer() {
    if (foldTimer) {
      clearTimeout(foldTimer)
      foldTimer = null
    }
  }

  function scheduleFold(delay) {
    clearFoldTimer()
    foldTimer = setTimeout(() => {
      foldTimer = null
      autoOpen = false
      expand()
    }, delay)
  }

  function expand() {
    if (!members?.length) return
    const row = members[0]
    const group = members.length > 1
    const open = manual ?? autoOpen
    head.setAttribute('aria-expanded', Boolean(open))
    detail.inert = !open
    node.classList.toggle('open', Boolean(open))
    if (!open) return
    if (!box.parentNode) content.append(box)
    if (group) {
      if (!children.length) box.replaceChildren()
      box.classList.add('batch')
      for (const [i, member] of members.entries()) {
        if (!children[i]) {
          const part = el('div', 'tool member')
          box.append(part)
          children.push(disclosure(part, decide, true))
        }
        children[i]([member])
      }
      return
    }
    if (!dirty) return
    dirty = false
    if (row.kind === 'thinking') {
      box.textContent = row.text
      if (row.live) box.scrollTop = box.scrollHeight
      return
    }
    const rawOpen = box.querySelector('.raw')?.open
    box.replaceChildren(toolBody(row, toolRenderer(row.name), description))
    if (rawOpen && box.querySelector('.raw')) box.querySelector('.raw').open = true
    const output = box.querySelector('.terminal-view .output')
    if (output) output.scrollTop = output.scrollHeight
  }

  head.onclick = () => {
    clearFoldTimer()
    manual = !node.classList.contains('open')
    expand()
  }

  const update = (rows, opts = null) => {
    members = rows
    const row = rows[0]
    const thinking = row.kind === 'thinking'
    const group = rows.length > 1
    const state = group ? groupState(rows) : thinking ? (row.live ? 'running' : 'done') : row.state
    const isStepActive = thinking ? Boolean(row.live) : (state === 'running' || state === 'preparing')
    const liveTurn = Boolean(opts?.liveTurn)
    const isLatest = Boolean(opts?.isLatest)

    if (manual === undefined && liveTurn && !group) {
      if (isStepActive) {
        wasActive = true
        autoOpen = true
        clearFoldTimer()
      } else if (wasActive && autoOpen) {
        if (!isLatest) {
          scheduleFold(STEP_HANDOFF_MS)
        } else if (!foldTimer) {
          scheduleFold(STEP_FOLD_DWELL_MS)
        }
      }
    }

    const key = [state, row.text]
    for (const r of rows) key.push(r.state, r.name, r.output, r.pending, r.duration, r.args, r.details, r.structured)
    if (last?.length === key.length && last.every((v, i) => v === key[i])) {
      expand()
      return
    }
    last = key
    dirty = true
    node.dataset.state = state
    if (thinking) {
      glyph.replaceChildren(icon('atom'))
      label.textContent = row.live ? '思考中' : '思考'
      summary.textContent = row.text ? '·  ' + row.text : '·  未提供可展示的内容'
      head.disabled = !row.text
    } else {
      const renderer = toolRenderer(row.name)
      const args = row.args || {}
      glyph.replaceChildren(icon(renderer.icon || 'wrench'))
      label.textContent = renderer.label || row.name || '准备工具'
      const queryTarget = Array.isArray(args.queries) ? args.queries.join('；') : args.query
      const target = args.pattern || args.path || args.command || queryTarget || args.url || row.name
      if (group) {
        label.textContent = groupLabel(rows, renderer, state)
        const done = rows.filter(r => !active(r.state) && r.state !== 'paused').length
        summary.textContent = done < rows.length ? done + ' / ' + rows.length
          : rows.slice(0, 2).map(r => r.args?.pattern || String(r.args?.path || '').split(/[\\/]/).pop())
            .filter(Boolean).join('、') + (rows.length > 2 ? ' 等' : '')
      } else {
        description = renderer.describe?.(row)
        summary.textContent = description?.summary ? target + ' · ' + description.summary : target
      }
      head.title = [row.name, summary.textContent, phase[state]].join(' · ')
      status.textContent = !group && state === 'done' && row.duration != null
        ? (row.duration < 1000 ? row.duration + ' ms' : (row.duration / 1000).toFixed(1) + ' s') : phase[state]
      if (state === 'done') status.append(icon('check'))
      if (state === 'failed') status.append(icon('alert'))
    }
    expand()
  }
  update.destroy = () => {
    clearFoldTimer()
    for (const c of children) c.destroy?.()
  }
  return update
}

function formatCompactTokens(n) {
  const num = Number(n || 0)
  if (num >= 1_000_000) return (num / 1_000_000).toFixed(2).replace(/\.?0+$/, '') + 'M'
  if (num >= 1_000) return (num / 1_000).toFixed(1).replace(/\.0$/, '') + 'k'
  return String(Math.round(num))
}

export function formatTokenUsage(usage) {
  if (!usage) return null
  const input = Number(usage.input || 0)
  const output = Number(usage.output || 0)
  const cacheRead = Number(usage.cacheRead || 0)
  const cacheWrite = Number(usage.cacheWrite || 0)
  const total = Number(usage.totalTokens || 0) || (input + output + cacheRead + cacheWrite)
  if (total <= 0) return null
  const parts = [`输入 ${formatCompactTokens(input)}`]
  if (cacheRead > 0) parts.push(`缓存 ${formatCompactTokens(cacheRead)}`)
  parts.push(`输出 ${formatCompactTokens(output)}`)
  const text = `${formatCompactTokens(total)} tokens（${parts.join(' · ')}）`
  const promptTotal = input + cacheRead + cacheWrite
  const hitRate = promptTotal > 0 && cacheRead > 0 ? ` (${Math.round((cacheRead / promptTotal) * 100)}%)` : ''
  const tipParts = [
    `输入 ${input.toLocaleString('en-US')}`,
    ...(cacheRead > 0 ? [`缓存命中 ${cacheRead.toLocaleString('en-US')}${hitRate}`] : []),
    ...(cacheWrite > 0 ? [`缓存写入 ${cacheWrite.toLocaleString('en-US')}`] : []),
    `输出 ${output.toLocaleString('en-US')}`,
    `总计 ${total.toLocaleString('en-US')} tokens`,
    ...(usage.calls > 1 ? [`${usage.calls} 次模型调用`] : []),
  ]
  return { text, title: tipParts.join(' · ') }
}

function messageView(node, row, uiHost) {
  const user = row.kind === 'user'
  const body = el('div', user ? 'bubble' : 'markdown')
  const meta = el('div', 'meta')
  node.append(body, meta)
  const rich = !user && uiHost
    ? createRichBodyRenderer(body, {
        store: uiHost.store,
        registry: uiHost.registry,
        renderMarkdown: markdown,
        onDraft: uiHost.onDraft,
      })
    : null
  let siuView = null
  let siuInitValues = null
  let siuScopeKey = ''
  let last
  const buildSiuProps = (text, live, scopePrefix) => {
    if (!siuInitValues || siuScopeKey !== scopePrefix) {
      siuScopeKey = scopePrefix
      const parsed = uiHost.siu.parseReply(text, { streaming: live })
      const count = parsed.segments.filter(s => s.type === 'card').length
      const arr = []
      for (let i = 0; i < Math.max(count, 8); i++) {
        const saved = uiHost.store?.get?.(`${scopePrefix}:card-${i}`)
        arr.push(saved && Object.keys(saved).length ? { ...saved } : undefined)
      }
      siuInitValues = arr
    }
    return {
      text,
      streaming: live,
      initialValues: siuInitValues,
      renderMarkdown: markdown,
      onValuesChange: (delta, { cardIndex }) => {
        if (!delta || typeof delta !== 'object' || !uiHost.store) return
        const key = `${scopePrefix}:card-${cardIndex}`
        for (const [k, v] of Object.entries(delta)) {
          uiHost.store.set(key, k, v)
        }
      },
      onAction: (req, { card }) => {
        const answer = uiHost.siu.cardAnswerText(card, {
          status: 'done',
          values: req.form_value || {},
          result: {
            action: req.action,
            actionId: req.action_id,
            buttonText: req.button_text,
            values: req.form_value || {},
          },
        }, { locale: 'zh' })
        const fallback = [req.button_text || req.action?.action || '', req.form_value && Object.keys(req.form_value).length ? JSON.stringify(req.form_value) : ''].filter(Boolean).join(' ')
        const draft = (answer || fallback).trim()
        if (draft) uiHost.onDraft?.(draft)
      },
    }
  }
  const update = rows => {
    const cur = rows?.[0] || row
    const scopeKey = cur.scope ? `${cur.scope.turn}:${cur.scope.step}:${cur.scope.attempt}` : '0:0:1'
    const usageSig = cur.usage ? `${cur.usage.totalTokens}:${cur.usage.output}:${cur.usage.cacheRead}:${cur.usage.calls || 1}` : ''
    if (last?.text === cur.text && last?.live === cur.live && last?.scopeKey === scopeKey && last?.usageSig === usageSig) return
    last = { text: cur.text, live: cur.live, scopeKey, usageSig }
    if (user) {
      body.textContent = cur.text
    } else if (uiHost?.siu && (siuView || uiHost.siu.mayHaveInlineCards(cur.text))) {
      const props = buildSiuProps(cur.text, !!cur.live, scopeKey)
      if (!siuView) {
        rich?.destroy()
        body.replaceChildren()
        siuView = uiHost.siu.mountInlineMessage(body, props)
      } else {
        siuView.update(props)
      }
    } else if (rich) {
      rich.update(cur.text, cur.scope, !!cur.live)
    } else {
      body.replaceChildren(markdown(cur.text))
    }
    node.classList.toggle('streaming', !!cur.live)
    meta.replaceChildren()
    if (!cur.live) {
      const time = cur.time ? new Date(cur.time).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' }) : ''
      meta.append(copy(cur.text))
      if (time) meta.append(el('span', 'metaTime', time))
      if (!user) {
        const tokenInfo = formatTokenUsage(cur.usage)
        if (tokenInfo) {
          const tok = el('span', 'tokenUsage', tokenInfo.text)
          tok.title = tokenInfo.title
          meta.append(el('span', 'metaDot', '·'), tok)
        }
      }
    }
  }
  update.destroy = () => {
    siuView?.unmount()
    siuView = null
    rich?.destroy()
  }
  return update
}

function formatDuration(ms) {
  if (!ms || ms <= 0) return ''
  return ms < 1000 ? ms + ' ms' : (ms / 1000).toFixed(1) + ' s'
}

function toolTarget(row) {
  const args = row?.args || {}
  const queryTarget = Array.isArray(args.queries) ? args.queries.join('；') : args.query
  const raw = args.pattern || args.path || args.command || queryTarget || args.url || row?.name || ''
  return String(raw).replace(/\s+/g, ' ').trim()
}

function summarizeTools(tools) {
  const counts = { read: 0, web: 0, search: 0, shell: 0, edit: 0, other: 0 }
  for (const t of tools) {
    const n = String(t.name || '').toLowerCase()
    if (n === 'read') counts.read++
    else if (n === 'web_search' || n === 'web_fetch') counts.web++
    else if (n === 'grep' || n === 'find' || n === 'ls') counts.search++
    else if (n === 'bash' || n === 'zsh' || n === 'sh' || n === 'powershell' || n === 'shell') counts.shell++
    else if (n === 'edit' || n === 'write') counts.edit++
    else counts.other++
  }
  const parts = []
  if (counts.read) parts.push(`读取 ${counts.read} 个文件`)
  if (counts.search) parts.push(`检索 ${counts.search} 次`)
  if (counts.web) parts.push(`联网 ${counts.web} 次`)
  if (counts.shell) parts.push(`命令 ${counts.shell} 次`)
  if (counts.edit) parts.push(`修改 ${counts.edit} 次`)
  if (counts.other) parts.push(`其他 ${counts.other} 次`)
  return parts.slice(0, 3).join('、')
}

function buildWaveDots() {
  const grid = el('span', 'bui-wave-dots')
  grid.setAttribute('aria-hidden', 'true')
  for (let i = 0; i < 9; i++) grid.append(el('i'))
  return grid
}

// Progressive tree-structured turn activity group:
// - Restored history turns start collapsed (when auto-collapse setting is on).
// - Live turns open progressively as a tree, previewing each active thinking/tool
//   step and folding it smoothly ~2s after completion.
// - Once a turn exceeds GROUP_MAX_OPEN_STEPS (7 steps) or finishes answering, the
//   outer tree smoothly folds into its compact 1-line summary bar.
function activityGroupView(node, decide, uiContext = null) {
  const head = el('button', 'activity-head')
  head.type = 'button'
  const indicator = el('span', 'activity-indicator')
  const dot = el('span', 'activity-dot')
  const wave = buildWaveDots()
  indicator.append(dot, wave)
  const title = el('span', 'activity-title')
  const meta = el('span', 'activity-meta')
  head.append(indicator, title, meta, icon('chevron'))
  const detail = el('div', 'activity-detail')
  const wrap = el('div')
  const body = el('div', 'activity-body activity-tree')
  wrap.append(body)
  detail.append(wrap)
  node.append(head, detail)

  let manual, autoOpen = false, sawLive = false, initialized = false
  let autoCollapsedByCount = false, groupFoldTimer = null
  let currentSubItems = []
  const childViews = new Map()

  const childKeyOf = rows => {
    const r = rows[0]
    if (r.kind === 'tool' && r.id) return 'tool:' + r.id
    return r
  }

  function clearGroupFoldTimer() {
    if (groupFoldTimer) {
      clearTimeout(groupFoldTimer)
      groupFoldTimer = null
    }
  }

  function renderChildren() {
    const visibleItems = currentSubItems.filter(rows => !(rows[0].kind === 'thinking' && !rows[0].text && !rows[0].live))
    const visibleKeys = new Set(visibleItems.map(childKeyOf))
    for (const [key, view] of childViews) {
      if (!visibleKeys.has(key)) {
        view.update.destroy?.()
        view.node.remove()
        childViews.delete(key)
      }
    }
    let next = body.firstChild
    visibleItems.forEach((rows, idx) => {
      const key = childKeyOf(rows)
      const row = rows[0]
      if (!childViews.has(key)) {
        const part = el('article', `${row.kind} activity-node`)
        const update = disclosure(part, decide, true)
        childViews.set(key, { node: part, update })
      }
      const { node: part, update } = childViews.get(key)
      if (part !== next) body.insertBefore(part, next)
      else next = next.nextSibling
      part.hidden = false
      update(rows, { liveTurn: sawLive, isLatest: idx === visibleItems.length - 1 })
    })
  }

  function applyOpen() {
    const defaultCollapsed = uiContext?.isActivityCollapsed ? uiContext.isActivityCollapsed() : true
    const open = manual ?? (defaultCollapsed ? autoOpen : true)
    head.setAttribute('aria-expanded', Boolean(open))
    detail.inert = !open
    node.classList.toggle('open', Boolean(open))
    if (open) renderChildren()
  }

  head.onclick = () => {
    clearGroupFoldTimer()
    manual = !node.classList.contains('open')
    applyOpen()
  }

  const update = (subItems, hasFollowingAnswer = false) => {
    currentSubItems = subItems
    const allRows = subItems.flat().filter(r => !(r.kind === 'thinking' && !r.text && !r.live))
    if (!allRows.length) {
      node.hidden = true
      return
    }
    node.hidden = false
    const thinkings = allRows.filter(r => r.kind === 'thinking')
    const tools = allRows.filter(r => r.kind === 'tool')
    const pendingApproval = tools.find(r => r.state === 'approval')
    const activeTool = [...tools].reverse().find(r => active(r.state))
    const liveThinking = [...thinkings].reverse().find(r => r.live)
    const failCount = tools.filter(r => r.state === 'failed').length
    const reviewCount = tools.filter(r => r.state === 'review').length
    const pausedCount = tools.filter(r => r.state === 'paused').length
    const interruptedCount = tools.filter(r => r.state === 'interrupted').length

    let state = 'done'
    if (pendingApproval) state = 'approval'
    else if (activeTool || liveThinking) state = 'running'
    else if (reviewCount) state = 'review'
    else if (failCount) state = 'failed'
    else if (pausedCount) state = 'paused'
    else if (interruptedCount) state = 'interrupted'
    node.dataset.state = state
    title.classList.toggle('bui-shimmer-text', state === 'running')

    const visibleStepCount = subItems.filter(rows => !(rows[0].kind === 'thinking' && !rows[0].text && !rows[0].live)).length
    if (!initialized) {
      initialized = true
      if (state === 'running') sawLive = true
    } else if (state === 'running') {
      sawLive = true
    }

    const defaultCollapsed = uiContext?.isActivityCollapsed ? uiContext.isActivityCollapsed() : true
    if (manual === undefined) {
      if (!defaultCollapsed) {
        clearGroupFoldTimer()
        autoOpen = true
      } else if (!sawLive) {
        autoOpen = false
      } else if (visibleStepCount > GROUP_MAX_OPEN_STEPS) {
        autoCollapsedByCount = true
        clearGroupFoldTimer()
        autoOpen = false
      } else if (state === 'running') {
        clearGroupFoldTimer()
        autoOpen = !autoCollapsedByCount
      } else if (state === 'approval') {
        clearGroupFoldTimer()
        autoOpen = !autoCollapsedByCount && visibleStepCount <= GROUP_MAX_OPEN_STEPS
      } else if (autoOpen && !groupFoldTimer) {
        groupFoldTimer = setTimeout(() => {
          groupFoldTimer = null
          autoOpen = false
          applyOpen()
        }, hasFollowingAnswer ? 600 : GROUP_DONE_DWELL_MS)
      }
    }

    let titleText = ''
    let metaText = ''
    if (state === 'approval') {
      const renderer = toolRenderer(pendingApproval.name)
      titleText = `等待确认 · ${renderer.label || pendingApproval.name}`
      const rawTarget = toolTarget(pendingApproval)
      metaText = rawTarget.includes('\\') || rawTarget.includes('/') ? rawTarget.split(/[\\/]/).pop() || rawTarget : rawTarget
    } else if (state === 'running') {
      if (activeTool) {
        const renderer = toolRenderer(activeTool.name)
        const doneCount = tools.filter(r => !active(r.state) && r.state !== 'paused').length
        titleText = `正在${renderer.label || activeTool.name}…`
        const tgt = toolTarget(activeTool)
        const shortTgt = tgt.includes('\\') || tgt.includes('/') ? tgt.split(/[\\/]/).pop() || tgt : tgt
        metaText = [tools.length > 1 ? `${doneCount}/${tools.length} 步` : '', shortTgt].filter(Boolean).join(' · ')
      } else {
        titleText = '正在思考…'
        const preview = String(liveThinking?.text || '').replace(/\s+/g, ' ').trim().slice(0, 64)
        metaText = tools.length ? `已调用 ${tools.length} 次工具` : preview
      }
    } else {
      const totalMs = tools.reduce((acc, r) => acc + (typeof r.duration === 'number' ? r.duration : 0), 0)
      const dur = formatDuration(totalMs)
      if (!tools.length) {
        titleText = '思考过程'
        const lastThought = thinkings.at(-1)?.text || ''
        metaText = String(lastThought).replace(/\s+/g, ' ').trim().slice(0, 72)
      } else {
        const prefix = thinkings.length ? '思考与 ' : ''
        const base = `${prefix}${tools.length} 次工具调用`
        if (state === 'failed') titleText = `${base}（${failCount} 项未完成）`
        else if (state === 'review') titleText = `${base}（${reviewCount} 项待核实）`
        else if (state === 'paused') titleText = `已暂停 · ${base}`
        else if (state === 'interrupted') titleText = `已中断 · ${base}`
        else titleText = `已完成${base}`
        metaText = [summarizeTools(tools), dur].filter(Boolean).join(' · ')
      }
    }

    title.textContent = titleText
    meta.textContent = metaText
    head.title = [titleText, metaText].filter(Boolean).join(' · ')
    applyOpen()
  }
  update.destroy = () => {
    clearGroupFoldTimer()
    for (const view of childViews.values()) view.update.destroy?.()
  }
  return update
}

// Keep keyed disclosures across stream updates and page changes. An explicit
// scroll anchor prevents growth at the other end from moving the reader.
export function transcript(root, scroll, decide, uiContext = null) {
  const older = $('#older'), newer = $('#newer')
  const views = new Map()
  let session, timeline = new Timeline()
  function draw() {
    const items = timeline.items.slice(timeline.start, timeline.end)
    // Coalesce contiguous thinking/tool items into collapsed turn activity groups.
    const entries = []
    for (const rows of items) {
      const isActivity = rows[0].kind === 'tool' || rows[0].kind === 'thinking'
      if (isActivity) {
        const prev = entries.at(-1)
        if (prev?.kind === 'activity') prev.subItems.push(rows)
        else entries.push({ kind: 'activity', key: rows[0], subItems: [rows] })
      } else {
        entries.push({ kind: 'message', key: rows[0], rows })
      }
    }
    const visible = new Set(entries.map(e => e.key))
    for (const [key, view] of views) {
      if (!visible.has(key)) {
        view.destroy?.()
        view.node.remove()
        views.delete(key)
      }
    }
    let next = root.firstChild
    const host = uiContext && session?.uiStore && (session.enableUi || session.demo)
      ? { siu: uiContext.siu, store: session.uiStore, registry: uiContext.registry, onDraft: uiContext.onDraft }
      : null
    for (const [idx, entry] of entries.entries()) {
      if (!views.has(entry.key)) {
        if (entry.kind === 'activity') {
          const node = el('section', 'activity-group')
          const update = activityGroupView(node, decide, uiContext)
          views.set(entry.key, { node, update, destroy: update.destroy })
        } else {
          const row = entry.key
          const node = el('article', row.kind)
          const update = messageView(node, row, host)
          views.set(entry.key, { node, update, destroy: update.destroy })
        }
      }
      const { node, update } = views.get(entry.key)
      if (node !== next) root.insertBefore(node, next)
      else next = next.nextSibling
      if (entry.kind === 'activity') {
        const nextEntry = entries[idx + 1]
        const hasFollowingAnswer = Boolean(nextEntry?.kind === 'message' && nextEntry.key.kind === 'text' && nextEntry.key.text)
        update(entry.subItems, hasFollowingAnswer)
      } else {
        const row = entry.key
        node.hidden = row.kind === 'text' && !row.text
        update(entry.rows)
      }
    }
    older.hidden = timeline.start === 0
    newer.hidden = timeline.end === timeline.items.length
  }

  function page(up) {
    if (up ? older.hidden : newer.hidden) return
    const top = scroll.getBoundingClientRect().top
    const anchor = Array.from(root.children).find(n => !n.hidden && n.getBoundingClientRect().bottom > top)
      || root.lastElementChild
    const y = anchor?.getBoundingClientRect().top
    if (up) timeline.earlier()
    else timeline.later()
    draw()
    if (anchor?.isConnected) scroll.scrollTop += anchor.getBoundingClientRect().top - y
  }
  older.onclick = () => page(true)
  newer.onclick = () => page(false)
  return {
    sync(s, follow) {
      if (s !== session) {
        session = s
        timeline = new Timeline()
      }
      timeline.sync(s.chat.rows, follow)
      draw()
    },
    questions() {
      return timeline.items.flatMap(([r], index) => r.kind === 'user' ? [{ text: r.text, index }] : [])
    },
    jump(index) {
      timeline.jump(index)
      draw()
      views.get(timeline.items[index]?.[0])?.node.scrollIntoView({ block: 'start' })
    },
    onScroll() {
      if (scroll.scrollTop < 150 && !older.hidden) page(true)
      else if (scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 150 && !newer.hidden) page(false)
    },
    get atEnd() { return newer.hidden },
  }
}

const states = {
  incomplete: '达到输出上限', truncated: '已截断', skipped: '已跳过',
  paused: '已暂停', running: '运行中', failed: '失败', completed: '已完成', interrupted: '中断', aborted: '已停止',
  requesting: '请求模型', tools_pending: '调用工具', needs_review: '待核实',
  retryable: '可重试', pending: '准备中', recorded: '结果已记录',
}

function attempt(output, open = false) {
  const { turn, step, attempt, status, blocks } = output
  const label = status === 'recorded' ? '回答已保存，等待恢复' : (states[status] || '已中断') + ' · 部分回答'
  const node = el('details', 'attempt')
  node.open = open
  node.append(el('summary', '', `第 ${turn} 轮 · 步骤 ${step} · 第 ${attempt} 次生成 · ${label}`))
  for (const text of blocks) node.append(el('div', 'fragment', text))
  return node
}

let previousQueue, previousOutputs, previousTurn, previousGuard
export function showRecovery(chat) {
  if (previousGuard !== chat.loopGuard) {
    previousGuard = chat.loopGuard
    const status = $('#loopGuard')
    status.hidden = !chat.loopGuard
    status.textContent = chat.loopGuard ? guardLabel(chat.loopGuard) : ''
  }
  if (previousQueue !== chat.inbox) {
    previousQueue = chat.inbox
    const root = $('#queued')
    root.hidden = !chat.inbox.length
    root.replaceChildren(...chat.inbox.map(item => {
      const row = el('div')
      row.title = item.message
      row.append(el('span', '', item.kind === 'interrupt' ? '优先调整' : item.kind === 'steer' ? '下一步' : '完成后'), item.message)
      return row
    }))
  }
  const turn = chat.run?.turn
  if (previousOutputs === chat.outputs && previousTurn === turn) return
  previousOutputs = chat.outputs
  previousTurn = turn
  const root = $('#attempts')
  const attempts = chat.outputs.filter(output => output.turn === turn)
  root.hidden = !attempts.length
  root.replaceChildren(...attempts.map(o => attempt(o, o.step === chat.run.step && o.attempt === chat.run.attempt)))
}

export function usageLabel({ usage, budget, childUsage }) {
  const count = (n, cap) => cap == null ? n : n + '/' + cap
  return '步骤 ' + count(usage.steps, budget?.maxSteps)
    + ' · 模型 ' + count(usage.modelCalls, budget?.maxModelCalls)
    + ' · 工具 ' + count(usage.toolCalls, budget?.maxToolCalls)
    + (childUsage?.modelCalls ? ' · 子模型 ' + childUsage.modelCalls : '')
}

export function guardLabel({ kind, count, tool }) {
  const pattern = { batch: '整批重复', alternating: '交替调用', error: '重复报错', poll: '轮询结果未变', repeat: '重复调用' }
  return (pattern[kind] || '重复调用') + ' · 连续 ' + count + (kind === 'batch' ? ' 批' : ' 次') + '没有新结果，最后调用了 ' + tool
}

export function showTrace(turns, outputs = []) {
  const root = $('#trace')
  root.replaceChildren()
  if (!turns.length) root.append(el('p', 'empty', '发出消息后，可以在这里查看每一轮的执行步骤。'))
  for (const turn of turns) {
    const h = el('h3', '', '第 ' + turn.turn + ' 轮')
    h.append(el('span', 'tag', states[turn.status]))
    root.append(h)
    if (turn.usage) root.append(el('p', 'usage', usageLabel(turn)))
    for (const step of turn.steps) {
      const node = el('div', 'step')
      const label = el('strong', '', '步骤 ' + step.step)
      node.append(label, el('span', '', '第 ' + step.attempt + ' 次尝试'), el('span', 'stepState', states[step.status]))
      if (step.loopGuard) node.append(el('div', 'guard', guardLabel(step.loopGuard)))
      for (const call of step.calls) {
        const line = el('div', 'call')
        line.append(icon('wrench'), el('code', '', call.name), el('span', '', call.skipped === 'interrupt' ? '用户干预，已跳过' : call.skipped === 'abort' ? '已停止，跳过' : call.childLimited ? '子任务达到上限' : states[call.state]))
        node.append(line)
      }
      for (const o of outputs) {
        if (o.turn === turn.turn && o.step === step.step) node.append(attempt(o))
      }
      root.append(node)
    }
  }
}
