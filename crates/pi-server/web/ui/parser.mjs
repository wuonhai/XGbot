// Incremental hybrid Markdown + `xg-ui` fenced block parser.
// Streaming-safe: an unclosed `xg-ui` fence yields `ui_pending` (never renders half-JSON).
const MAX_TREE_NODES = 200
const MAX_TREE_DEPTH = 14
const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype'])

function sanitizeId(raw, fallbackIndex) {
  const s = typeof raw === 'string' ? raw.trim() : ''
  if (s && s.length <= 96 && !FORBIDDEN_KEYS.has(s) && /^[a-zA-Z0-9._-]+$/.test(s) && !s.includes('..')) {
    return s
  }
  return `block-${fallbackIndex}`
}

function validateSpecTree(spec) {
  if (!spec || typeof spec !== 'object' || Array.isArray(spec)) {
    return 'Root xg-ui payload must be a JSON object'
  }
  if (spec.version !== 1) {
    return `Unsupported xg-ui version: ${String(spec.version)}`
  }
  if (!Array.isArray(spec.children)) {
    return 'xg-ui root must include a "children" array'
  }
  let nodes = 0
  let entries = 0
  function walk(list, depth) {
    if (depth > MAX_TREE_DEPTH) return 'xg-ui tree exceeds maximum nesting depth'
    for (const node of list) {
      if (!node || typeof node !== 'object' || Array.isArray(node)) {
        return 'Each xg-ui node must be an object'
      }
      nodes++
      if (nodes > MAX_TREE_NODES) return `xg-ui tree exceeds ${MAX_TREE_NODES} nodes`
      if (typeof node.type !== 'string' || !node.type.trim()) {
        return 'Each xg-ui node requires a string "type"'
      }
      const type = node.type.toLowerCase().replace(/[_ -]/g, '')
      if (node.id != null && (typeof node.id !== 'string' || !node.id || node.id.length > 96 || FORBIDDEN_KEYS.has(node.id))) return '组件标识无效'
      for (const list of [node.options, node.items, node.tabs, node.columns]) {
        if (!Array.isArray(list)) continue
        entries += list.length
        if (list.length > 256 || entries > 512) return '选项或字段过多'
      }
      if (type === 'select' && (!Array.isArray(node.options) ||
        node.options.some(opt => opt == null || (typeof opt === 'object' && opt.value == null)))) {
        return '选项需要明确的值'
      }
      if (type === 'tabs' && (!Array.isArray(node.tabs) ||
        node.tabs.some(tab => !tab || typeof tab !== 'object' || Array.isArray(tab)))) {
        return '页签项格式无效'
      }
      if (type === 'compare') {
        if (!Array.isArray(node.options) ||
          node.options.some(opt => !opt || typeof opt !== 'object' || Array.isArray(opt))) {
          return '对比方案格式无效'
        }
        for (const opt of node.options) {
          for (const sub of [opt.metrics, opt.pros, opt.cons]) {
            if (!Array.isArray(sub)) continue
            entries += sub.length
            if (sub.length > 256 || entries > 512) return '选项或字段过多'
          }
          if (opt.metrics != null && (!Array.isArray(opt.metrics) ||
            opt.metrics.some(m => !m || typeof m !== 'object' || Array.isArray(m)))) {
            return '对比指标格式无效'
          }
        }
      }
      if (type === 'table' && (!Array.isArray(node.columns) ||
        node.columns.some(c => typeof (typeof c === 'string' ? c : c?.key) !== 'string'))) return '表格列缺少字段名'
      if (Array.isArray(node.children)) {
        const err = walk(node.children, depth + 1)
        if (err) return err
      }
      if (Array.isArray(node.tabs)) {
        for (const tab of node.tabs) {
          if (Array.isArray(tab?.children)) {
            const err = walk(tab.children, depth + 1)
            if (err) return err
          }
        }
      }
      if (Array.isArray(node.items)) {
        for (const item of node.items) {
          if (Array.isArray(item?.children)) {
            const err = walk(item.children, depth + 1)
            if (err) return err
          }
        }
      }
      if (Array.isArray(node.options)) {
        for (const opt of node.options) {
          if (Array.isArray(opt?.children)) {
            const err = walk(opt.children, depth + 1)
            if (err) return err
          }
        }
      }
    }
    return null
  }
  return walk(spec.children, 1)
}

// Only newline-terminated lines advance the permanent cursor. The last
// line is provisional: "```" can still become "```example" in the next chunk.
function finishCard(raw, state) {
  const index = state.cards++
  const fallback = error => ({ kind: 'ui_fallback', key: 'fallback-' + index, raw, error })
  if (index >= 8 || raw.length > 65536 || new TextEncoder().encode(raw).length > 65536) {
    return fallback('超出单条回答的组件数量或大小限制')
  }
  try {
    const spec = JSON.parse(raw)
    const error = validateSpecTree(spec)
    if (error) return fallback(error)
    let id = sanitizeId(spec.id, index)
    if (state.ids.has(id)) {
      let n = index
      const base = id.slice(0, 88)
      while (state.ids.has(id)) id = base + '-' + n++
    }
    state.ids.add(id)
    return { kind: 'ui', key: 'ui:' + id, id, raw, spec: { ...spec, id } }
  } catch {
    return fallback('无效的组件描述')
  }
}

function markdown(s, source, end) {
  if (end <= s.start) return
  const text = source.slice(s.start, end)
  if (text.trim()) s.parts.push({ kind: 'markdown', key: 'md-' + s.start, text })
}

function scan(s, source, end) {
  const line = source.slice(s.offset, end).trim()
  const start = s.offset
  s.offset = end + 1
  if (s.fence) {
    if (line.length >= s.fence.length && line[0] === s.fence[0] && /^(`+|~+)$/.test(line)) {
      if (s.ui) {
        s.parts.push(finishCard(source.slice(s.start, start - 1), s))
        s.start = s.offset
        s.ui = false
      }
      s.fence = ''
    }
    return
  }
  if (!line) {
    markdown(s, source, start - 1)
    s.start = s.offset
    return
  }
  const match = /^(`{3,}|~{3,})(.*)$/.exec(line)
  if (!match) return
  s.fence = match[1]
  if (s.fence[0] === '`' && match[2].trim().toLowerCase() === 'xg-ui') {
    markdown(s, source, start - 1)
    s.start = s.offset
    s.ui = true
  }
}

export function createAnswerParser() {
  let previous = '', state
  return text => {
    const source = String(text ?? '')
    if (!state || !source.startsWith(previous)) {
      previous = ''
      state = { parts: [], ids: new Set(), cards: 0, start: 0, offset: 0, fence: '', ui: false }
    }
    for (let end = source.indexOf('\n', previous.length); end >= 0; end = source.indexOf('\n', state.offset)) {
      scan(state, source, end)
    }
    previous = source
    const tail = { ...state, parts: [...state.parts], ids: new Set(state.ids) }
    if (tail.offset < source.length) scan(tail, source, source.length)
    if (tail.ui) {
      tail.parts.push({ kind: 'ui_pending', key: 'pending-' + tail.cards, raw: source.slice(tail.start) })
    } else {
      markdown(tail, source, source.length)
    }
    return tail.parts
  }
}

export function parseAnswerSegments(text) {
  return createAnswerParser()(text)
}
