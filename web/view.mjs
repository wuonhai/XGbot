import { $, el, icon, button } from './dom.mjs'
import { active } from './events.mjs'
import { Timeline, taskLabels } from './timeline.mjs'
import { groupState, toolBody, toolRenderer } from './tools.mjs'
import { createOpenBlocksAdapter, hasOpenBlocks } from './ui/openblocks_adapter.mjs'
import { attachOpenBlocksPartExports } from './ui/openblocks_export.mjs'
import { isAdvancedWidgetLang, createAdvancedWidget } from './ui/advanced_widget.mjs'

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

export function stripMarkdownInline(text) {
  return String(text ?? '')
    .replace(/\[([^\]\n]+)\]\((?:https?:\/\/|\/files\/download\?)[^)\s]+\)/gi, '$1')
    .replace(/`([^`\n]+)`/g, '$1')
    .replace(/\*\*([^*\n]+?)\*\*/g, '$1')
    .replace(/(?<!\w)__([^_\n]+?)__(?!\w)/g, '$1')
    .replace(/~~([^~\n]+?)~~/g, '$1')
    .replace(/\*([^\s*](?:[^*\n]*?[^\s*])?)\*/g, '$1')
    .replace(/\s+/g, ' ')
    .trim()
}

const MD_STRUCTURED_NUM_RE = /^[+-−]?\s*(?:¥|￥|\$|€|£)?\s*\d[\d,]*(?:\.\d+)?\s*(?:%|‰|元|万元|亿元|笔|份|人|个|单|家|天|月|年|次|小时|分钟|ms|s|px|KB|MB|GB)?$/i
const MD_STRUCTURED_DATE_RE = /^(?:\d{4}[-/.年]\d{1,2}(?:[-/.月]\d{1,2}日?)?(?:\s+\d{1,2}:\d{2}(?::\d{2})?)?|\d{1,2}[-/]\d{1,2}|\d{4}Q[1-4])$/i
const MD_STRUCTURED_CODE_RE = /^(?:[A-Z]{1,6}[-_]\d{2,}|#\d+)$/i

function isStructuredCell(val) {
  return MD_STRUCTURED_NUM_RE.test(val) || MD_STRUCTURED_DATE_RE.test(val) || MD_STRUCTURED_CODE_RE.test(val)
}

/**
 * Decide whether a Markdown table represents a real exportable dataset
 * (numeric/date financial records or structured multi-row rosters) rather than
 * a short explanatory prose matrix ("来源 / 有什么 / 没有什么").
 */
export function isExportableDataTable(headers, rawRows) {
  if (!Array.isArray(headers) || !Array.isArray(rawRows) || headers.length < 2 || rawRows.length < 2) {
    return false
  }
  const cleanRows = rawRows.map(r => r.map(stripMarkdownInline))
  let totalNonEmpty = 0
  let totalLen = 0
  let proseCells = 0
  let structuredCols = 0

  for (let c = 0; c < headers.length; c++) {
    let colNonEmpty = 0
    let colStructured = 0
    for (const row of cleanRows) {
      const val = row[c] ?? ''
      if (!val || val === '-' || val === '—') continue
      totalNonEmpty++
      totalLen += val.length
      if (val.length > 28 || /[。；]|：“/.test(val)) proseCells++
      colNonEmpty++
      if (isStructuredCell(val)) colStructured++
    }
    if (colNonEmpty >= 2 && (colStructured / colNonEmpty) >= 0.6) {
      structuredCols++
    }
  }
  if (totalNonEmpty === 0) return false
  const avgLen = totalLen / totalNonEmpty
  const proseRatio = proseCells / totalNonEmpty
  if (proseRatio >= 0.35 || avgLen > 32) return false
  if (structuredCols >= 1) return true
  return cleanRows.length >= 6 && avgLen <= 22
}

function downloadMatrixCSV(headers, bodyRows) {
  const esc = s => {
    const str = stripMarkdownInline(s)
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

export function documentCard(title, source, onOpen) {
  const card = button('', () => onOpen(title, source), 'documentCard')
  card.ariaLabel = '预览 ' + title
  const paper = el('span', 'paper')
  const parts = source.trim().slice(0, 800).split(/\n\s*\n/)
  paper.append(el('strong', '', parts.shift().replace(/^#\s+/, '')))
  for (const part of parts.slice(0, 3)) {
    const heading = /^#+ /.test(part)
    const list = /^([-*]|\d+\.)\s/.test(part)
    paper.append(el(heading ? 'b' : 'span', list ? 'example' : '', part.replace(/^#+\s+/, '').replace(/\*\*/g, '')))
  }
  const strip = el('span', 'fileStrip')
  const info = el('span')
  info.append(el('b', '', title), el('br'), 'MD')
  strip.append(el('span', 'sheet', 'MD'), info)
  card.append(paper, strip)
  return card
}

function renderCodeBlock(lang, source, onDocument, widgetHost) {
  if (onDocument && /^(md|markdown)$/i.test(lang) && /^#\s+\S/.test(source)) {
    const title = source.split('\n', 1)[0].slice(2).trim()
    return documentCard(title, source, onDocument)
  }
  if (widgetHost && isAdvancedWidgetLang(lang)) {
    return createAdvancedWidget(source, widgetHost)
  }
  const wrap = el('div', 'source')
  const head = el('div', 'code-head')
  head.append(el('span', 'code-lang', lang || 'text'), copy(source))
  const pre = el('pre')
  pre.append(el('code', '', source))
  wrap.append(head, pre)
  return wrap
}

export function markdown(text, onDocument, widgetHost = null) {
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
      const closed = i < lines.length
      out.append(renderCodeBlock(lang, body.join('\n').trimEnd(), closed ? onDocument : null, closed ? widgetHost : null))
      continue
    }

    if (!trimmed) { flushFlow(); continue }

    // GFM tables: header row + delimiter row + body rows
    if (raw.includes('|') && i + 1 < lines.length) {
      const rawAlignLine = lines[i + 1]
      const aligns = parseTableAlign(rawAlignLine)
      if (aligns) {
        flushFlow()
        const explicitAligns = splitTableCells(rawAlignLine).map(c => c.startsWith(':') || c.endsWith(':'))
        const headers = splitTableCells(raw).slice(0, aligns.length)
        const rawRows = []
        for (i += 2; i < lines.length; i++) {
          const rowLine = lines[i].trim()
          if (!rowLine || !rowLine.includes('|')) { i--; break }
          const cells = splitTableCells(rowLine)
          const rowVals = []
          for (let c = 0; c < aligns.length; c++) rowVals.push(cells[c] ?? '')
          rawRows.push(rowVals)
        }
        // Auto right-align numeric columns when author did not force explicit Markdown alignment.
        const colAligns = aligns.map((al, c) => {
          if (explicitAligns[c]) return al
          let nonEmpty = 0
          let num = 0
          for (const row of rawRows) {
            const clean = stripMarkdownInline(row[c])
            if (!clean || clean === '-' || clean === '—') continue
            nonEmpty++
            if (MD_STRUCTURED_NUM_RE.test(clean)) num++
          }
          return nonEmpty > 0 && (num / nonEmpty) >= 0.6 ? 'right' : al
        })

        const wrap = el('div', 'md-table-wrap')
        const scrollWrap = el('div', 'md-table-scroll')
        const table = el('table', 'md-table')
        const thead = el('thead')
        const hr = el('tr')
        for (let c = 0; c < colAligns.length; c++) {
          const th = el('th')
          if (colAligns[c] !== 'left') th.style.textAlign = colAligns[c]
          inline(th, headers[c] ?? '')
          hr.append(th)
        }
        thead.append(hr)
        const tbody = el('tbody')
        for (const rowVals of rawRows) {
          const tr = el('tr')
          for (let c = 0; c < colAligns.length; c++) {
            const td = el('td')
            if (colAligns[c] !== 'left') td.style.textAlign = colAligns[c]
            inline(td, rowVals[c])
            tr.append(td)
          }
          tbody.append(tr)
        }
        table.append(thead, tbody)
        scrollWrap.append(table)
        if (isExportableDataTable(headers, rawRows) && typeof URL !== 'undefined' && typeof Blob !== 'undefined') {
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

const GROUP_DONE_DWELL_MS = 1200

// Shared shell for a single call, thinking block or group. Body creation is
// deferred until explicitly clicked by the user — never auto-expands tall detail panes.
function disclosure(node, decide, child = false, onManualOpen = null) {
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
  let manual = false
  let members, last, description, dirty, children = []

  function expand() {
    if (!members?.length) return
    const row = members[0]
    const group = members.length > 1
    const open = Boolean(manual)
    head.setAttribute('aria-expanded', open)
    detail.inert = !open
    node.classList.toggle('open', open)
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
    manual = !node.classList.contains('open')
    if (manual) onManualOpen?.()
    expand()
  }

  const update = rows => {
    members = rows
    const row = rows[0]
    const thinking = row.kind === 'thinking'
    const group = rows.length > 1
    const state = group ? groupState(rows) : thinking ? (row.live ? 'running' : 'done') : row.state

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
      const target = args.question || args.pattern || args.path || args.command || queryTarget || args.url || row.name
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

// Only an explicitly labelled list at the end of a completed answer becomes draft buttons.
// Leave nested lists, links, code and ordinary Markdown untouched.
function quickReplies(body, onDraft) {
  const list = body.lastElementChild
  if (!onDraft || !list?.matches('ul, ol') || list.childElementCount > 5) return
  const label = list.previousElementSibling
  if (!label?.matches('p, h2, h3, h4') || !/^(你可以继续问|推荐追问|快捷回复|接下来你可以问|建议追问)[：:]?$/.test(label.textContent.trim())) return
  const items = [...list.children]
  if (!items.length || items.some(n => n.childElementCount || !n.textContent.trim() || n.textContent.length > 160)) return
  const actions = el('div', 'quickReplies')
  actions.setAttribute('role', 'group')
  actions.ariaLabel = label.textContent
  label.remove()
  for (const li of items) {
    const text = li.textContent.trim()
    actions.append(button(text, () => onDraft(text)))
  }
  list.replaceWith(actions)
}

// Reactions are local to the displayed conversation. Never mutate the model transcript.
const reactions = new WeakMap()
function messageActions(node, meta, row, onDraft, pickerHost = node) {
  const picker = el('div', 'emojis')
  picker.hidden = true
  picker.onfocusout = e => {
    if (!pickerHost.contains(e.relatedTarget) && !node.contains(e.relatedTarget)) picker.hidden = true
  }
  const reaction = button('', () => setReaction(''), 'reaction')
  reaction.ariaLabel = '移除表情'
  function setReaction(value) {
    if (value) reactions.set(row, value)
    else reactions.delete(row)
    reaction.textContent = value
    reaction.hidden = !value
    picker.hidden = true
  }
  setReaction(reactions.get(row) || '')
  const react = button('', () => {
    picker.hidden = !picker.hidden
    if (!picker.hidden) picker.firstChild.focus({ preventScroll: true })
  }, 'icon reactBtn', 'smile')
  react.ariaLabel = react.title = '添加表情'
  for (const symbol of ['👍', '❤️', '😄', '🎉', '🤔', '👀']) {
    picker.append(button(symbol, () => setReaction(symbol)))
  }
  picker.onkeydown = e => {
    if (e.key !== 'Escape') return
    e.stopPropagation()
    picker.hidden = true
    react.focus()
  }
  const reply = button('', () => {
    const text = row.text.slice(0, 600) + (row.text.length > 600 ? '…' : '')
    onDraft(text.split('\n').map(line => '> ' + line).join('\n') + '\n\n')
  }, 'icon replyBtn', 'reply')
  reply.ariaLabel = reply.title = '引用回复'
  meta.append(react, reply, copy(row.text))
  node.append(reaction)
  pickerHost.append(picker)
}

function messageView(node, initialRow, uiHost, uiContext, decide) {
  const { onDraft, onDocument } = uiContext || {}
  const user = initialRow.kind === 'user'
  const body = el('div', user ? 'bubble' : 'markdown')
  const footer = user ? null : el('div', 'answerFooter')
  if (footer) footer.hidden = true
  const soloTokens = user ? null : el('span', 'tokenUsage answerTokensSolo')
  const meta = el('div', 'meta')
  if (soloTokens) {
    soloTokens.hidden = true
    footer.append(soloTokens, meta)
  }
  const wrap = el('div', 'messageWrap')
  const answerBody = user ? null : el('div', 'answerBody')
  const stamp = el('time', 'chatTime')
  if (user) {
    wrap.append(body, meta)
    node.append(stamp, wrap)
  } else {
    wrap.append(body)
    answerBody.append(wrap, footer)
    node.append(stamp, answerBody)
  }
  let obView = null
  let obExport = null
  let actNode = null
  let actUpdate = null
  let last
  let lastMetaSig = ''
  let sawAnswerWrap = false
  const update = (rows, activitySubItems = []) => {
    const cur = rows?.[0] || (user ? initialRow : null)
    const hasText = Boolean(cur?.text)
    const hasAct = !user && activitySubItems.some(r => !(r[0].kind === 'thinking' && !r[0].text && !r[0].live))
    if (!user) {
      const wasHidden = answerBody.hidden
      answerBody.hidden = !hasText && hasAct
      wrap.hidden = !hasText && hasAct
      body.hidden = !hasText
      node.classList.toggle('activity-only', !hasText && hasAct)
      if (!answerBody.hidden && wasHidden && sawAnswerWrap) {
        wrap.classList.add('answer-enter')
      }
      if (!sawAnswerWrap) sawAnswerWrap = true
    }

    if (cur && (user || hasText)) {
      const scopeKey = cur.scope ? `${cur.scope.turn}:${cur.scope.step}:${cur.scope.attempt}` : '0:0:1'
      const advEnabled = Boolean(uiHost && (uiContext?.isAdvancedUiEnabled ? uiContext.isAdvancedUiEnabled() : true))
      const advSig = advEnabled ? '1' : '0'
      if (last?.text !== cur.text || last?.live !== cur.live || last?.scopeKey !== scopeKey || last?.advSig !== advSig) {
        last = { text: cur.text, live: cur.live, scopeKey, advSig }
        const widgetHost = !cur.live && advEnabled ? { onDraft, onToast: toast } : null
        if (user) {
          body.textContent = cur.text
        } else if (uiHost?.openblocks && (obView || hasOpenBlocks(cur.text, !!cur.live))) {
          if (!obView) {
            body.replaceChildren()
            obView = createOpenBlocksAdapter(body, {
              openblocks: uiHost.openblocks,
              store: uiHost.store,
              renderMarkdown: (mdText, streaming) => {
                const curAdv = Boolean(uiContext?.isAdvancedUiEnabled ? uiContext.isAdvancedUiEnabled() : true)
                const curWidgetHost = !streaming && curAdv ? { onDraft, onToast: toast } : null
                const frag = markdown(mdText, streaming ? null : onDocument, curWidgetHost)
                if (!streaming) quickReplies(frag, onDraft)
                return frag
              },
              onDraft: uiHost.onDraft,
              onAsk: uiHost.onAsk,
            })
          }
          obView.update(cur.text, scopeKey, !!cur.live)
          if (!cur.live && !obExport) {
            const obRoot = body.querySelector('.xg-ob-root')
            if (obRoot) {
              obExport = attachOpenBlocksPartExports(obRoot, () => obView.getSnapshot(), { onToast: toast })
            }
          } else if (!cur.live && obExport) {
            obExport.sync?.()
          }
        } else {
          body.replaceChildren(markdown(cur.text, cur.live ? null : onDocument, widgetHost))
          if (!cur.live) quickReplies(body, onDraft)
        }
      }
    }

    // Place transparent thinking/tool activity header at the TOP of the assistant turn (above answerBody).
    if (!user) {
      if (hasAct) {
        if (!actNode) {
          actNode = el('section', 'activity-group')
          actUpdate = activityGroupView(actNode, decide, uiContext)
          node.insertBefore(actNode, answerBody)
        }
        actUpdate(activitySubItems, hasText, Boolean(cur?.live), cur?.time || 0)
      } else if (actNode) {
        actNode.hidden = true
      }
    }

    // Place subtle token stats and action buttons on the same row outside/below the answer bubble.
    const showAssistantFooter = !user && Boolean(cur) && !cur.live && hasText
    const tokenInfo = showAssistantFooter ? formatTokenUsage(cur.usage) : null
    if (footer) {
      if (tokenInfo) {
        soloTokens.textContent = tokenInfo.text
        soloTokens.title = tokenInfo.title
        soloTokens.hidden = false
      } else {
        soloTokens.hidden = true
      }
      footer.hidden = !showAssistantFooter
    }

    const streamingNow = Boolean(cur?.live) || (!user && hasAct && actNode?.dataset?.state === 'running')
    node.classList.toggle('streaming', streamingNow)

    const rawTime = cur?.time || activitySubItems[0]?.[0]?.time || ''
    const time = rawTime ? new Date(rawTime).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' }) : ''
    stamp.textContent = time

    const metaSig = `${Boolean(cur)}:${Boolean(cur?.live)}:${cur?.text || ''}:${time}`
    if (metaSig !== lastMetaSig) {
      lastMetaSig = metaSig
      meta.replaceChildren()
      wrap.querySelectorAll(':scope > .reaction, :scope > .emojis').forEach(n => n.remove())
      footer?.querySelectorAll(':scope > .emojis').forEach(n => n.remove())
      if (cur && !cur.live && (user || hasText)) {
        messageActions(wrap, meta, cur, onDraft, footer || wrap)
        if (time) meta.title = time
      }
    }
  }
  update.destroy = () => {
    obExport?.destroy()
    obExport = null
    obView?.destroy()
    obView = null
    actUpdate?.destroy?.()
    actUpdate = null
    actNode = null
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
  const raw = args.question || args.pattern || args.path || args.command || queryTarget || args.url || row?.name || ''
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

function formatThinkSeconds(ms) {
  if (!ms || ms <= 0) return ''
  const sec = ms / 1000
  if (sec < 1) return '1 秒'
  return sec < 10 && Math.round(sec * 10) % 10 !== 0 ? `${sec.toFixed(1)} 秒` : `${Math.round(sec)} 秒`
}

// Transparent top-of-answer thinking & tool progress view (inspired by Grok):
// - Transparent background & zero card border; keeps the 3x3 rolling square while running.
// - Live turns stream up to 3 recent transparent step lines smoothly (shimmer on active step),
//   then fold smoothly into a crisp single transparent line ("思考了 X 秒 >") once complete.
// - Clicking the header expands/collapses the full transparent timeline tree.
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
  const treeMeta = el('div', 'activity-tree-meta')
  treeMeta.hidden = true
  const body = el('div', 'activity-body activity-tree')
  wrap.append(treeMeta, body)
  detail.append(wrap)
  node.append(head, detail)

  let manual, autoPeek = false, sawLive = false, initialized = false
  let groupFoldTimer = null
  let liveTickTimer = null
  let liveStartMs = 0
  let measuredMs = 0
  let currentSubItems = []
  let expandedMetaText = ''
  const childViews = new Map()

  const childKeyOf = rows => {
    const r = rows[0]
    if (r.kind === 'tool' && r.id) return 'tool:' + r.id
    return r
  }

  function pickLiveItems(visibleItems) {
    if (!visibleItems.length) return []
    const pending = visibleItems.filter(rows => rows.some(r => r.kind === 'tool' && r.state === 'approval'))
    if (pending.length) return pending.slice(-1)
    // Show up to 3 most recent meaningful steps (e.g. completed tool + active thinking/tool)
    // for Grok-style smooth progression without vertical sprawl.
    return visibleItems.slice(-3)
  }

  function clearGroupFoldTimer() {
    if (groupFoldTimer) {
      clearTimeout(groupFoldTimer)
      groupFoldTimer = null
    }
  }

  function stopLiveTick() {
    if (liveTickTimer) {
      clearInterval(liveTickTimer)
      liveTickTimer = null
    }
  }

  function promoteToFull() {
    clearGroupFoldTimer()
    if (manual !== true) {
      manual = true
      applyOpen()
    }
  }

  function renderChildren(mode) {
    const visibleItems = currentSubItems.filter(rows => !(rows[0].kind === 'thinking' && !rows[0].text && !rows[0].live))
    const targetItems = mode === 'peek' ? pickLiveItems(visibleItems) : visibleItems
    const targetKeys = new Set(targetItems.map(childKeyOf))
    for (const [key, view] of childViews) {
      if (!targetKeys.has(key)) {
        view.update.destroy?.()
        view.node.remove()
        childViews.delete(key)
      }
    }
    let next = body.firstChild
    targetItems.forEach(rows => {
      const key = childKeyOf(rows)
      const row = rows[0]
      if (!childViews.has(key)) {
        const part = el('article', `${row.kind} activity-node${mode === 'peek' ? ' peek-enter' : ''}`)
        const update = disclosure(part, decide, true, promoteToFull)
        childViews.set(key, { node: part, update })
      }
      const { node: part, update } = childViews.get(key)
      if (part !== next) body.insertBefore(part, next)
      else next = next.nextSibling
      part.hidden = false
      update(rows)
    })
  }

  function applyOpen() {
    const defaultCollapsed = uiContext?.isActivityCollapsed ? uiContext.isActivityCollapsed() : true
    const mode = manual === true ? 'full'
      : manual === false ? 'collapsed'
      : !defaultCollapsed ? 'full'
      : autoPeek ? 'peek'
      : 'collapsed'
    const showDetail = mode !== 'collapsed'
    node.dataset.view = mode
    head.setAttribute('aria-expanded', String(mode === 'full'))
    detail.inert = !showDetail
    node.classList.toggle('open', showDetail)
    treeMeta.hidden = mode !== 'full' || !expandedMetaText
    if (!treeMeta.hidden) treeMeta.textContent = expandedMetaText
    if (showDetail) renderChildren(mode)
  }

  head.onclick = () => {
    clearGroupFoldTimer()
    manual = node.dataset.view !== 'full'
    applyOpen()
  }

  const update = (subItems, hasFollowingAnswer = false, answerLive = false, answerTime = 0) => {
    currentSubItems = subItems
    const allRows = subItems.flat().filter(r => !(r.kind === 'thinking' && !r.text && !r.live))
    if (!allRows.length) {
      node.hidden = true
      stopLiveTick()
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

    // Running stays active while thinking/tools execute; once prose streams with no active tool/thinking,
    // settle cleanly into the compact elapsed header so the user focuses on the answer!
    let state = 'done'
    if (pendingApproval) state = 'approval'
    else if (activeTool || liveThinking || (!hasFollowingAnswer && answerLive)) state = 'running'
    else if (reviewCount) state = 'review'
    else if (failCount) state = 'failed'
    else if (pausedCount) state = 'paused'
    else if (interruptedCount) state = 'interrupted'
    node.dataset.state = state
    title.classList.toggle('bui-shimmer-text', state === 'running')

    if (!initialized) {
      initialized = true
      if (state === 'running' || state === 'approval') {
        sawLive = true
        liveStartMs = Date.now()
      }
    } else if (state === 'running' || state === 'approval') {
      sawLive = true
      if (!liveStartMs) liveStartMs = Date.now()
    } else if (liveStartMs && !measuredMs) {
      measuredMs = Math.max(1000, Date.now() - liveStartMs)
    }

    if (state === 'running') {
      if (!liveTickTimer) {
        liveTickTimer = setInterval(() => {
          if (node.dataset.state !== 'running') { stopLiveTick(); return }
          const sec = Math.floor((Date.now() - liveStartMs) / 1000)
          title.textContent = sec >= 1 ? `已思考 ${sec} 秒` : '正在思考'
        }, 1000)
      }
    } else {
      stopLiveTick()
    }

    const defaultCollapsed = uiContext?.isActivityCollapsed ? uiContext.isActivityCollapsed() : true
    if (manual === undefined) {
      if (!defaultCollapsed) {
        clearGroupFoldTimer()
        autoPeek = false
      } else if (!sawLive) {
        autoPeek = false
      } else if (activeTool || liveThinking || pendingApproval) {
        clearGroupFoldTimer()
        autoPeek = true
      } else if (autoPeek && !groupFoldTimer) {
        groupFoldTimer = setTimeout(() => {
          groupFoldTimer = null
          autoPeek = false
          applyOpen()
        }, hasFollowingAnswer ? 360 : GROUP_DONE_DWELL_MS)
      }
    }

    const totalToolMs = tools.reduce((acc, r) => acc + (typeof r.duration === 'number' ? r.duration : 0), 0)
    const firstActTime = allRows.find(r => typeof r.time === 'number' && r.time > 0)?.time || 0
    const spanMs = answerTime && firstActTime && answerTime > firstActTime && (answerTime - firstActTime) < 30 * 60 * 1000
      ? answerTime - firstActTime
      : 0
    const effectiveMs = Math.max(measuredMs, totalToolMs, spanMs)
    const dur = formatDuration(totalToolMs)
    expandedMetaText = tools.length
      ? [`共 ${tools.length} 次工具调用`, summarizeTools(tools), dur].filter(Boolean).join(' · ')
      : ''

    let titleText = ''
    let metaText = ''
    if (state === 'approval') {
      if (pendingApproval.name === 'ask_user') {
        titleText = '思考中：等待你的回复'
        metaText = toolTarget(pendingApproval).slice(0, 48)
      } else {
        const renderer = toolRenderer(pendingApproval.name)
        const rawTarget = toolTarget(pendingApproval)
        const shortTgt = rawTarget.includes('\\') || rawTarget.includes('/') ? rawTarget.split(/[\\/]/).pop() || rawTarget : rawTarget
        titleText = `等待确认：${renderer.label || pendingApproval.name}`
        metaText = shortTgt
      }
    } else if (state === 'running') {
      const elapsedSec = liveStartMs ? Math.floor((Date.now() - liveStartMs) / 1000) : 0
      titleText = elapsedSec >= 1 ? `已思考 ${elapsedSec} 秒` : '正在思考'
      metaText = ''
    } else {
      const secText = formatThinkSeconds(effectiveMs)
      if (state === 'failed') titleText = secText ? `思考了 ${secText}（${failCount} 项未完成）` : `完成思考（${failCount} 项未完成）`
      else if (state === 'review') titleText = secText ? `思考了 ${secText}（${reviewCount} 项待核实）` : `完成思考（${reviewCount} 项待核实）`
      else if (state === 'paused') titleText = '已暂停思考'
      else if (state === 'interrupted') titleText = '已中断思考'
      else titleText = secText ? `思考了 ${secText}` : '思考完成'
      metaText = ''
    }

    title.textContent = titleText
    meta.textContent = metaText
    head.title = [titleText, expandedMetaText].filter(Boolean).join(' · ')
    applyOpen()
  }
  update.destroy = () => {
    clearGroupFoldTimer()
    stopLiveTick()
    for (const view of childViews.values()) view.update.destroy?.()
  }
  return update
}

function taskView(card, open, onClaimVerdict) {
  const node = el('section', 'taskCard')
  node.dataset.task = card.id
  const title = el('strong')
  const status = el('span', 'taskState')
  const detail = el('p')
  const bunnyRow = el('div', 'taskBunnyRow')
  const date = el('time')
  const toggle = button('', () => { card.expanded = !expanded(); update() }, 'taskFold')
  const expanded = () => card.live || (card.expanded ?? !card.folded)
  const arrow = icon('chevron')
  const glyph = el('span','taskGlyph')
  const tools = el('div','taskTools')
  let toolSig, bunnySig
  glyph.append(icon(card.scheduledAt ? 'calendar' : 'task'))
  toggle.append(glyph, title, status, arrow)
  const bottom = el('div','taskFoot')
  const jump = button('进入任务', () => open(card.sessionId), 'openTask', 'diagonal')
  bottom.append(date, jump)
  node.append(toggle, detail, bunnyRow, tools, bottom)
  function update() {
    const label = taskLabels[card.status] || '任务'
    node.dataset.status = card.status
    node.classList.toggle('folded', !expanded())
    node.classList.toggle('live', card.live)
    toggle.disabled = card.live
    toggle.setAttribute('aria-expanded', String(expanded()))
    arrow.hidden = card.live
    title.textContent = card.title
    status.textContent = label + (card.step ? ' · 第 ' + card.step + ' 步' : '')
    detail.textContent = card.detail || (card.live ? '正在准备…' : '进入任务，发送第一条消息')
    const isAdmin = typeof document !== 'undefined' && document.body.classList.contains('adminMode')
    const bSig = [isAdmin ? 1 : 0, card.bunnyTier, card.bunnyAttention, card.bunnyStatus, card.bunnyReworkCount, card.bunnyClaimPending, card.bunnyClaimRevision].join('|')
    if (bSig !== bunnySig) {
      bunnySig = bSig
      bunnyRow.replaceChildren()
      if (isAdmin) {
        if (card.bunnyTier) bunnyRow.append(el('span', 'bunnyBadge tier-' + card.bunnyTier, '验收:' + card.bunnyTier))
        if (card.bunnyAttention) bunnyRow.append(el('span', 'bunnyBadge attn-' + card.bunnyAttention, card.bunnyAttention))
        if (card.bunnyReworkCount > 0) bunnyRow.append(el('span', 'bunnyBadge rework', '静默返工 ' + card.bunnyReworkCount + '/2'))
      } else {
        if (card.bunnyClaimPending) bunnyRow.append(el('span', 'bunnyBadge attn-L2', '待你确认'))
        else if (card.bunnyStatus === 'completed') bunnyRow.append(el('span', 'bunnyBadge attn-L1', '已核验'))
      }
      if (card.bunnyClaimPending && onClaimVerdict) {
        bunnyRow.append(button('确认验收', () => onClaimVerdict(card), 'bunnyClaimBtn'))
      }
    }
    const sig = JSON.stringify(card.tools)
    if (sig !== toolSig) {
      toolSig = sig
      tools.replaceChildren(...card.tools.map(t => {
        const tag = el('span', '', t.name + ' · ' + (phase[t.state] || t.state))
        tag.classList.toggle('active', active(t.state))
        return tag
      }))
    }
    date.textContent = (card.scheduledAt ? '预定 · ' : '') + new Date(card.scheduledAt || card.time).toLocaleString('zh-CN', {month:'numeric', day:'numeric', hour:'2-digit', minute:'2-digit'})
    jump.setAttribute('aria-label', '进入任务 ' + card.title)
  }
  return {node, update}
}

// Keep keyed disclosures across stream updates and page changes. An explicit
// scroll anchor prevents growth at the other end from moving the reader.
export function transcript(root, scroll, decide, uiContext = null) {
  const older = $('#older'), newer = $('#newer')
  const views = new Map()
  let session, timeline = new Timeline()
  function draw() {
    const items = timeline.items.slice(timeline.start, timeline.end)
    // Coalesce contiguous thinking/tool items together with their streaming assistant answer
    // into a single unified assistant block (prose above, live step/summary/tokens at bottom).
    const entries = []
    for (const rows of items) {
      const kind = rows[0].kind
      if (kind === 'tool' || kind === 'thinking') {
        const prev = entries.at(-1)
        if (prev?.kind === 'assistant' && !prev.textRows) prev.activity.push(rows)
        else entries.push({ kind: 'assistant', key: rows[0], activity: [rows], textRows: null })
      } else if (kind === 'text') {
        const prev = entries.at(-1)
        if (prev?.kind === 'assistant' && !prev.textRows) prev.textRows = rows
        else entries.push({ kind: 'assistant', key: rows[0], activity: [], textRows: rows })
      } else {
        entries.push({ kind, key: rows[0], rows })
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
      ? {
          openblocks: uiContext.openblocks,
          store: session.uiStore,
          onDraft: uiContext.onDraft,
          onAsk: uiContext.onAsk,
        }
      : null
    let lastTime = 0
    for (const entry of entries) {
      if (!views.has(entry.key)) {
        if (entry.kind === 'task') {
          views.set(entry.key, taskView(entry.key, uiContext.openTask, uiContext.onClaimVerdict))
        } else if (entry.kind === 'assistant') {
          const node = el('article', 'text')
          const update = messageView(node, { kind: 'text' }, host, uiContext, decide)
          views.set(entry.key, { node, update, destroy: update.destroy })
        } else {
          const row = entry.key
          const node = el('article', row.kind)
          const update = messageView(node, row, host, uiContext, decide)
          views.set(entry.key, { node, update, destroy: update.destroy })
        }
      }
      const { node, update } = views.get(entry.key)
      if (node !== next) root.insertBefore(node, next)
      else next = next.nextSibling
      if (entry.kind === 'task') {
        update()
      } else if (entry.kind === 'assistant') {
        const hasText = Boolean(entry.textRows?.[0]?.text)
        const hasAct = entry.activity.some(r => !(r[0].kind === 'thinking' && !r[0].text && !r[0].live))
        node.hidden = !hasText && !hasAct
        const rawTime = entry.textRows?.[0]?.time || entry.activity[0]?.[0]?.time
        const time = rawTime ? new Date(rawTime).getTime() : 0
        node.firstChild.hidden = !time || (lastTime && time - lastTime < 300000)
        if (time) lastTime = time
        update(entry.textRows, entry.activity)
      } else {
        const row = entry.key
        const time = new Date(row.time).getTime()
        node.firstChild.hidden = !time || (lastTime && time - lastTime < 300000)
        if (time) lastTime = time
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
    sync(s, follow, rows = s.chat.rows) {
      if (s !== session) {
        session = s
        timeline = new Timeline()
      }
      timeline.sync(rows, follow)
      draw()
    },
    questions() {
      return timeline.items.flatMap(([r], index) => r.kind === 'user' ? [{ text: r.text, index }] : [])
    },
    jump(index) {
      timeline.jump(index)
      draw()
      const smooth = !matchMedia('(prefers-reduced-motion: reduce)').matches
      views.get(timeline.items[index]?.[0])?.node.scrollIntoView({ behavior: smooth ? 'smooth' : 'auto', block: 'start' })
    },
    anchors() {
      const qs = timeline.items.flatMap(([r], index) => r.kind === 'user' && r.text?.trim() ? [{ row: r, text: r.text.trim(), index }] : [])
      if (qs.length < 2) return []
      return qs.map((q, i) => ({
        id: 'q:' + q.index,
        label: `第 ${i + 1} 轮`,
        text: q.text,
        getEl: () => views.get(q.row)?.node || null,
        jump: () => {
          timeline.jump(q.index)
          draw()
          const smooth = !matchMedia('(prefers-reduced-motion: reduce)').matches
          views.get(q.row)?.node.scrollIntoView({ behavior: smooth ? 'smooth' : 'auto', block: 'start' })
        },
      }))
    },
    lastAnswerNode() {
      const list = root.querySelectorAll('article.text:not([hidden]):not(.activity-only)')
      return list.length ? list[list.length - 1] : null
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
