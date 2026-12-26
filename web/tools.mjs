import { el } from './dom.mjs'

// Only trusted, bundled UI code registers renderers. Wire names select a view,
// never a module path. Approvals, lifecycle and raw data stay in the common view.
const renderers = new Map()
const fallback = { icon: 'wrench' }
export function registerToolRenderer(name, renderer) {
  renderers.set(name, renderer)
}
export const toolRenderer = name => renderers.get(name) ?? fallback

export function answeredQuestion(row) {
  const d = row.details
  return row.kind === 'tool' && row.name === 'ask_user' && row.state === 'done' &&
    d?.answered && d.question && d.answer ? d : null
}

export function canGroup(a, b) {
  return a?.kind === 'tool' && b?.kind === 'tool' && a.name === b.name
    && a.batch != null && a.batch === b.batch && !!toolRenderer(a.name).group
}

export function groupState(rows) {
  const priority = ['approval', 'review', 'failed', 'interrupted', 'running', 'paused', 'preparing', 'skipped']
  return priority.find(state => rows.some(r => r.state === state)) || 'done'
}

function resultBlock(title, text) {
  const node = el('div')
  node.append(el('div', 'detailTitle', title), el('pre', '', text))
  return node
}

function rawResult(row) {
  const box = resultBlock(row.name + ' · 调用参数', JSON.stringify(row.args ?? {}, null, 2))
  if (row.output) box.append(resultBlock('工具输出', row.output))
  for (const [name, value] of [['结果详情', row.details], ['结构化结果', row.structured]]) {
    if (value != null && (typeof value !== 'object' || Object.keys(value).length)) {
      box.append(resultBlock(name, JSON.stringify(value, null, 2)))
    }
  }
  return box
}

export function toolBody(row, renderer, description) {
  const special = renderer.body?.(row, description)
  if (!special) return rawResult(row)
  const raw = el('details', 'raw')
  raw.append(el('summary', '', '原始参数与输出'))
  raw.ontoggle = () => {
    if (raw.open && raw.childElementCount === 1) raw.append(rawResult(row))
  }
  const box = el('div', 'tool-body')
  box.append(special, raw)
  return box
}

function diffBlock(lines) {
  const block = el('div', 'diff')
  for (const line of lines.slice(0, 180)) {
    block.append(el('div', line.startsWith('+') ? 'added' : line.startsWith('-') ? 'removed' : '', line))
  }
  if (lines.length > 180) block.append(el('div', '', '… 更多行见原始参数与输出'))
  return block
}

export function editPreview(args) {
  const edits = Array.isArray(args?.edits) ? args.edits : [args]
  if (!edits.length || edits.some(e => typeof e?.oldText !== 'string' || typeof e.newText !== 'string')) return []
  return edits.map(({ oldText, newText }) => [
    ...oldText.split(/\r?\n/).map(line => '- ' + line),
    ...newText.split(/\r?\n/).map(line => '+ ' + line),
  ])
}
function editBody(row) {
  const box = el('div')
  if (row.state === 'done' && typeof row.details?.diff === 'string' && row.details.diff) {
    const lines = row.details.diff.split('\n')
    const header = el('div', 'detailTitle', '实际修改 · ' + (row.args?.path || row.name))
    header.append(el('b', 'plus-stat', '+' + lines.filter(l => l.startsWith('+')).length),
      el('b', 'minus-stat', '−' + lines.filter(l => l.startsWith('-')).length))
    box.append(header, diffBlock(lines))
  } else if (row.state === 'approval') {
    const edits = editPreview(row.args)
    if (!edits.length) return
    box.append(el('div', 'detailTitle', '拟替换片段 · 尚未写入 · ' + row.args.path))
    for (const lines of edits) box.append(diffBlock(lines))
  } else return
  return box
}

// pi-tools emits path:line: text for hits, path-line- text for context.
// Do not treat context, status notices or a truncated tail as additional hits.
export function searchResult(row) {
  if (row.state !== 'done' || !row.output) return
  const { matchLimitReached, resultLimitReached, truncation, linesTruncated } = row.details || {}
  const [body, notice] = row.output.split(/\n\n(?=\[)/, 2)
  const limited = !!(notice || matchLimitReached || resultLimitReached || truncation?.truncated || linesTruncated)
  const entries = []
  if (row.name === 'find') {
    if (body !== 'No files found matching pattern') {
      for (const path of body.split('\n')) if (path) entries.push({ path })
    }
  } else if (body !== 'No matches found') {
    for (const text of body.split('\n')) {
      const match = /^(.+?)([:-])(\d+)\2 (.*)$/.exec(text)
      if (!match) continue
      entries.push({ path: match[1], context: match[2] === '-', number: match[3], text: match[4] })
    }
    if (!entries.length) return
  }
  const count = entries.filter(e => !e.context).length
  const summary = (limited ? '已显示 ' : '') + count + (row.name === 'find' ? ' 项' : ' 个匹配行')
  return { entries, summary, limited }
}

function searchBody(row, result) {
  if (!result) return
  const box = el('div', 'search-results')
  const info = result.limited ? ' · 结果受限' : ''
  box.append(el('div', 'detailTitle', (row.args?.path || '.') + ' · ' + result.summary + info))
  let path
  for (const entry of result.entries.slice(0, 80)) {
    if (path !== entry.path) {
      path = entry.path
      box.append(el('div', 'search-path', path))
    }
    if (entry.number) {
      const line = el('div', entry.context ? 'hit context' : 'hit')
      line.append(el('span', '', entry.number), el('span', '', entry.text))
      box.append(line)
    }
  }
  if (result.entries.length > 80) box.append(el('div', 'detailTitle', '其余结果见原始输出'))
  return box
}

export function terminalTail(text) {
  // Updates contain a snapshot, not a delta. Keep the full original separately.
  return text.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '').replace(/\r\n?/g, '\n')
    .trimEnd().split('\n').slice(-12).join('\n').slice(-4096)
}

function terminalBody(row) {
  const box = el('div')
  const cmd = row.args?.command
  if (typeof cmd !== 'string') return
  const terminal = el('div', 'terminal-view')
  terminal.append(el('pre', 'command', '$ ' + cmd))
  if (row.output) terminal.append(el('pre', 'output', terminalTail(row.output)))
  box.append(terminal)
  const exit = row.structured?.exit_code ?? row.structured?.exitCode
  if (Number.isInteger(exit)) box.append(el('div', 'detailTitle', '退出码 ' + exit))
  if (row.details?.fullOutputPath) box.append(el('div', 'detailTitle', '完整输出 · ' + row.details.fullOutputPath))
  return box
}

registerToolRenderer('read', {
  icon: 'file', label: '读取文件', group: '读取',
  body: row => row.output && resultBlock(row.args?.path || '文件内容', row.output),
})
registerToolRenderer('edit', { icon: 'edit', label: '编辑文件', body: editBody })
registerToolRenderer('write', { icon: 'edit', label: '写入文件' })
registerToolRenderer('ls', { icon: 'folder', label: '列出目录' })
registerToolRenderer('current_time', { icon: 'meter', label: '查询时间' })
registerToolRenderer('web_search', { icon: 'globe', label: '搜索网页' })
registerToolRenderer('web_fetch', { icon: 'globe', label: '抓取网页' })
registerToolRenderer('ask_user', {
  icon: 'chat',
  label: '向用户提问',
  describe: row => {
    const ans = row.details?.answer
    return ans ? { summary: `已回复：${ans}` } : undefined
  },
  body: row => {
    const q = row.args?.question || ''
    const ans = row.details?.answer || ''
    if (!q && !ans) return
    const box = el('div')
    if (q) box.append(resultBlock('提问内容', q))
    if (ans) box.append(resultBlock('用户回复', ans))
    return box
  },
})
registerToolRenderer('search_transcripts', {
  icon: 'search',
  label: '检索历史对话',
  describe: row => {
    const q = row.args?.query || ''
    const count = row.details?.matches
    const summary = [q, count != null ? `${count} 条命中` : ''].filter(Boolean).join(' · ')
    return summary ? { summary } : undefined
  },
  body: row => row.output && resultBlock(`历史对话检索 · ${row.args?.query || ''}`, row.output),
})
registerToolRenderer('memory_read', {
  icon: 'memory',
  label: '查阅记忆',
  describe: row => {
    const actMap = { list: '目录', read: '读取', search: '检索' }
    const act = actMap[row.args?.action] || row.args?.action || ''
    const target = row.args?.slug || row.args?.query || ''
    const summary = [act, target].filter(Boolean).join(' · ')
    return summary ? { summary } : undefined
  },
  body: row => row.output && resultBlock(`记忆 · ${row.args?.slug || row.args?.query || '目录'}`, row.output),
})
registerToolRenderer('memory_remember', {
  icon: 'memory',
  label: '记录记忆',
  describe: row => {
    const stmt = row.args?.statement || ''
    return stmt ? { summary: stmt.slice(0, 48) } : undefined
  },
  body: row => row.output && resultBlock('记忆记录', row.output),
})
for (const name of ['grep', 'find']) {
  registerToolRenderer(name, {
    icon: 'search', label: name === 'grep' ? '搜索内容' : '查找文件',
    group: '搜索', describe: searchResult, body: searchBody,
  })
}
for (const name of ['shell', 'bash', 'zsh', 'powershell']) {
  registerToolRenderer(name, { icon: 'terminal', label: '执行命令', body: terminalBody })
}
