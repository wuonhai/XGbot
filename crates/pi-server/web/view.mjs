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
  const tokens = /`([^`\n]+)`|\*\*([^*\n]+?)\*\*|(?<!\w)__([^_\n]+?)__(?!\w)|~~([^~\n]+?)~~|\*([^\s*](?:[^*\n]*?[^\s*])?)\*|\[([^\]\n]+)\]\((https?:\/\/[^)\s]+)\)/gi
  let last = 0
  for (const m of text.matchAll(tokens)) {
    if (m.index > last) parent.append(text.slice(last, m.index))
    let node
    if (m[1] != null) node = el('code', '', m[1])
    else if (m[2] != null || m[3] != null) node = el('strong', '', m[2] ?? m[3])
    else if (m[4] != null) node = el('del', '', m[4])
    else if (m[5] != null) node = el('em', '', m[5])
    else {
      node = el('a', '', m[6])
      node.href = m[7]
      node.target = '_blank'
      node.rel = 'noopener noreferrer'
    }
    parent.append(node)
    last = m.index + m[0].length
  }
  if (last < text.length) parent.append(text.slice(last))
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
        const headers = splitTableCells(raw)
        const wrap = el('div', 'md-table-wrap')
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
          const tr = el('tr')
          for (let c = 0; c < aligns.length; c++) {
            const td = el('td')
            if (aligns[c] !== 'left') td.style.textAlign = aligns[c]
            inline(td, cells[c] ?? '')
            tr.append(td)
          }
          tbody.append(tr)
        }
        table.append(thead, tbody)
        wrap.append(table)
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

// Shared shell for a single call, thinking block or group. Body creation is
// deferred until expanded. The parent never makes decisions for its children.
function disclosure(node, decide, child = false) {
  const head = el('button', 'line')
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
  let manual, members, last, description, dirty, children = []
  function expand() {
    const row = members[0]
    const state = node.dataset.state
    const group = members.length > 1
    const force = state === 'approval'
    const running = group ? members.some(r => r.state === 'running') : state === 'running'
    const open = force || (manual ?? ((!child && running) || ['failed', 'review'].includes(state)))
    head.setAttribute('aria-expanded', Boolean(open))
    detail.inert = !open
    node.classList.toggle('open', Boolean(open))
    if (!open) {
      // A collapsed group must not retain a now resolved approval control.
      box.querySelectorAll('.actions').forEach(actions => actions.remove())
      return
    }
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
      return
    }
    const rawOpen = box.querySelector('.raw')?.open
    box.replaceChildren(toolBody(row, toolRenderer(row.name), description))
    if (rawOpen && box.querySelector('.raw')) box.querySelector('.raw').open = true
    if (force) {
      const actions = el('div', 'actions')
      for (const [action, name] of [['reject', '拒绝'], ['approve', '允许本次']]) {
        const b = button(name, () => decide(row, action), action)
        b.disabled = Boolean(row.pending)
        actions.append(b)
      }
      box.append(actions)
    }
    const output = box.querySelector('.terminal-view .output')
    if (output) output.scrollTop = output.scrollHeight
  }
  head.onclick = () => {
    manual = !node.classList.contains('open')
    expand()
  }
  return rows => {
    members = rows
    const row = rows[0]
    const thinking = row.kind === 'thinking'
    const group = rows.length > 1
    const state = group ? groupState(rows) : thinking ? (row.live ? 'running' : 'done') : row.state
    const key = [state, row.text]
    for (const r of rows) key.push(r.state, r.name, r.output, r.pending, r.duration, r.args, r.details, r.structured)
    if (last?.length === key.length && last.every((v, i) => v === key[i])) return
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
  let last
  const update = () => {
    const scopeKey = row.scope ? `${row.scope.turn}:${row.scope.step}:${row.scope.attempt}` : ''
    if (last?.text === row.text && last?.live === row.live && last?.scopeKey === scopeKey) return
    last = { text: row.text, live: row.live, scopeKey }
    if (user) body.textContent = row.text
    else if (rich) rich.update(row.text, row.scope, !!row.live)
    else body.replaceChildren(markdown(row.text))
    node.classList.toggle('streaming', !!row.live)
    meta.replaceChildren()
    if (!row.live) {
      const time = row.time ? new Date(row.time).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' }) : ''
      meta.append(copy(row.text), time)
    }
  }
  update.destroy = () => rich?.destroy()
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
    const visible = new Set(items.map(item => item[0]))
    for (const [row, view] of views) {
      if (!visible.has(row)) {
        view.destroy?.()
        view.node.remove()
        views.delete(row)
      }
    }
    let next = root.firstChild
    const host = uiContext && session?.uiStore && (session.enableUi || session.demo)
      ? { store: session.uiStore, registry: uiContext.registry, onDraft: uiContext.onDraft }
      : null
    for (const rows of items) {
      const row = rows[0]
      if (!views.has(row)) {
        const node = el('article', row.kind)
        const update = ['tool', 'thinking'].includes(row.kind)
          ? disclosure(node, decide) : messageView(node, row, host)
        views.set(row, { node, update, destroy: update.destroy })
      }
      const { node, update } = views.get(row)
      if (node !== next) root.insertBefore(node, next)
      else next = next.nextSibling
      node.hidden = (row.kind === 'text' && !row.text) || (row.kind === 'thinking' && !row.text && !row.live)
      update(rows)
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
