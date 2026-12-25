// POST SSE. Each chunk may split a UTF-8 character or a CRLF pair.
export async function readEvents(body, receive) {
  let buffer = '', event = '', lines = []
  for await (const chunk of body.pipeThrough(new TextDecoderStream())) {
    buffer += chunk
    let offset = 0
    for (let end; (end = buffer.indexOf('\n', offset)) >= 0; offset = end + 1) {
      const line = buffer.slice(offset, end).replace(/\r$/, '')
      if (!line) {
        if (lines.length) receive(event, JSON.parse(lines.join('\n')))
        event = ''
        lines = []
      } else if (line.startsWith('event:')) event = line.slice(6).trim()
      else if (line.startsWith('data:')) lines.push(line.slice(5).trimStart())
    }
    buffer = buffer.slice(offset)
  }
}

export function plain(content) {
  if (typeof content === 'string') return content
  return content?.filter(b => b.type === 'text').map(b => b.text).join('\n') || ''
}

export const userText = content => plain(content).replace(/\n\n<system-reminder>[\s\S]*?<\/system-reminder>\s*$/, '')
export const active = state => ['preparing', 'running', 'approval'].includes(state)
export const canResume = run => ['failed', 'interrupted', 'aborted', 'incomplete', 'paused'].includes(run?.status)
  && !run.needsReview?.length
export const canReconcile = run => ['failed', 'interrupted', 'aborted', 'paused'].includes(run?.status)
  && Boolean(run.needsReview?.length)
export function buildResolutions(ids, choices) {
  return ids.map(toolCallId => {
    const entry = choices?.[toolCallId] || {}
    const outcome = entry.outcome
    if (!['completed', 'failed', 'not_executed'].includes(outcome)) {
      throw Error(`无效的核实结果: ${toolCallId}`)
    }
    if (outcome === 'not_executed') return { toolCallId, outcome }
    const result = String(entry.result ?? '').trim()
    if (!result) throw Error(`请为 ${toolCallId} 填写已核实的外部结果`)
    return { toolCallId, outcome, result }
  })
}

// A message_update is a full snapshot. Reuse a block by index while it streams,
// and its tool by ID through execution, approval and the persisted toolResult.
export class Conversation {
  rows = []
  batch = 0
  hasUser = false
  blocks = []
  calls = new Map()
  inbox = []
  loopGuard = null
  delivered = new Set()
  outputs = []
  run = null
  error = ''
  ended = false
  turnUsage = null

  queued(receipt, message) {
    if (receipt.consumed || this.delivered.has(receipt.id) || this.inbox.some(i => i.id === receipt.id)) return
    this.inbox = [...this.inbox, { ...receipt, message }]
  }

  add(kind, fields) {
    const row = { kind, ...fields }
    if (kind === 'user') {
      this.hasUser = true
      this.turnUsage = null
    }
    this.rows.push(row)
    return row
  }

  call(id, name, args) {
    if (!this.calls.has(id)) {
      this.calls.set(id, this.add('tool', { id, name, batch: this.batch, state: 'preparing' }))
    }
    const row = this.calls.get(id)
    if (name) row.name = name
    if (args) row.args = args
    return row
  }

  result(data, result) {
    const row = this.call(data.toolCallId, data.toolName)
    row.state = ['output_limit', 'interrupt', 'abort'].includes(result?.details?.skipped) ? 'skipped' : data.isError ? 'failed' : 'done'
    row.output = plain(result?.content)
    row.details = result?.details ?? row.details
    // The persisted toolResult can follow tool_execution_end without structuredContent.
    row.structured = result?.structuredContent ?? row.structured
    row.duration = data.durationMs ?? row.duration
    row.pending = false
  }

  message(message, final, explicitScope = null) {
    if (message.role === 'user' && final) {
      const text = userText(message.content)
      if (!this.optimistic && !/^<system-reminder>[\s\S]*<\/system-reminder>$/.test(text)) {
        this.add('user', { text, time: message.timestamp })
      }
      this.optimistic = false
    }
    if (message.role === 'toolResult' && final) this.result(message, message)
    if (message.role !== 'assistant') return
    const blocks = message.content
    // Recovery re-emits the saved assistant message and its tool results. The
    // timestamp and call IDs belong to this step, never to a later model call.
    if (this.replaying) {
      const saved = this.lastAnswer === message.timestamp &&
        (this.run?.stepStatus === 'completed' || blocks.some(b => b.type === 'toolCall' && this.calls.has(b.id)))
      if (final || !saved) this.replaying = false
      if (saved) return
      this.calls.clear()
    }
    const scope = explicitScope || (this.run
      ? { turn: this.run.turn || 0, step: this.run.step || 0, attempt: this.run.answerAttempt || this.run.attempt || 1 }
      : null)
    this.answerStart ??= this.rows.length
    let lastTextRow = null
    for (const [i, block] of blocks.entries()) {
      if (block.type === 'toolCall' && block.id) {
        this.call(block.id, block.name, block.arguments)
      } else if (block.type === 'thinking' || block.type === 'text') {
        const row = this.blocks[i] ??= this.add(block.type, { time: message.timestamp, scope })
        if (scope && !row.scope) row.scope = scope
        row.text = block.redacted ? '' : block[block.type]
        row.live = !final && i === blocks.length - 1
        if (block.type === 'text' && row.text) lastTextRow = row
      }
    }
    if (final) {
      if (message.usage) {
        const u = message.usage
        const input = Number(u.input || 0)
        const output = Number(u.output || 0)
        const cacheRead = Number(u.cacheRead || 0)
        const cacheWrite = Number(u.cacheWrite || 0)
        const total = Number(u.totalTokens || 0) || (input + output + cacheRead + cacheWrite)
        if (total > 0) {
          const prev = this.turnUsage || { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, calls: 0 }
          this.turnUsage = {
            input: prev.input + input,
            output: prev.output + output,
            cacheRead: prev.cacheRead + cacheRead,
            cacheWrite: prev.cacheWrite + cacheWrite,
            totalTokens: prev.totalTokens + total,
            calls: prev.calls + 1,
          }
        }
      }
      if (lastTextRow && this.turnUsage) {
        lastTextRow.usage = { ...this.turnUsage }
      }
      this.batch++
      this.lastAnswer = message.timestamp
      // A continuation re-emits the truncated answer. A regeneration replaces it.
      this.failedAt = ['error', 'aborted', 'length'].includes(message.stopReason) ? this.answerStart : undefined
      this.answerStart = undefined
      this.blocks = []
      if (message.stopReason === 'error') this.error = message.errorMessage || '模型请求失败'
    }
  }

  finish(run) {
    this.loopGuard = null
    this.run = run
    this.ended = true
    if (run?.status === 'paused') this.error = ''
    for (const row of this.rows) {
      row.live = false
      if (active(row.state)) row.state = run?.needsReview?.includes(row.id) ? 'review'
        : run?.status === 'paused' ? 'paused' : 'interrupted'
    }
  }

  event(type, data) {
    switch (type) {
      case 'run_start':
      case 'run_resume':
      case 'step_start':
        this.run = data
        this.ended = false
        this.error = ''
        this.blocks = []
        if (type === 'run_resume') {
          this.outputs = this.outputs.filter(o => o.status !== 'recorded')
          if (this.failedAt != null) this.rows.length = this.failedAt
          this.replaying = data.step > 0 && this.failedAt == null
          this.optimistic = data.step === 0 && this.rows.at(-1)?.kind === 'user'
        }
        if (type === 'run_start') this.replaying = false
        if (type !== 'step_start' || data.inboxId != null) this.loopGuard = null
        if (type === 'step_start') {
          this.batch++
          if (data.inboxId != null) {
            this.delivered.add(data.inboxId)
            this.inbox = this.inbox.filter(item => item.id !== data.inboxId)
          }
        }
        if (!this.replaying) this.calls.clear()
        this.failedAt = undefined
        this.answerStart = undefined
        break
      case 'step_end':
        if (!this.ended && data.turn === this.run?.turn && data.step === this.run.step && data.attempt === this.run.attempt) {
          this.loopGuard = data.loopGuard
        }
        break
      case 'retry_wait':
        this.run = data
        break
      case 'attempt_start':
        // An automatic retry starts before any content was exposed. Discard
        // empty placeholders left by the provider's first start event.
        if (this.answerStart != null) this.rows.length = this.answerStart
        this.answerStart = undefined
        this.blocks = []
        this.calls.clear()
        this.replaying = false
        this.run = data
        break
      case 'budget_update':
      case 'pause_requested':
        if (!this.ended && data.turn === this.run?.turn && data.step === this.run.step && data.attempt === this.run.attempt) {
          if (type === 'pause_requested') this.run = data
          else {
            this.run.usage = data.usage
            if (data.childUsage) this.run.childUsage = data.childUsage
          }
        }
        break
      case 'message_start':
      case 'message_update':
      case 'message_end':
        this.message(data.message, type === 'message_end')
        break
      case 'tool_execution_start':
      case 'tool_execution_update': {
        const row = this.call(data.toolCallId, data.toolName, data.args)
        if (row.state !== 'approval') row.state = 'running'
        if (data.partialResult) {
          row.output = plain(data.partialResult.content)
          row.details = data.partialResult.details
        }
        break
      }
      case 'approval_required': {
        const row = this.call(data.tool_call_id, data.tool_name, data.args)
        row.approvalId = data.approval_id
        row.scopeKey = data.scope_key || ''
        row.risk = data.risk || ''
        row.reason = data.reason || ''
        row.connectorName = data.connector_name || ''
        row.state = 'approval'
        row.pending = false
        break
      }
      case 'approval_resolved': {
        const row = this.calls.get(data.tool_call_id)
        if (row?.state === 'approval' && row.approvalId === data.approval_id) {
          row.approvalId = undefined
          row.state = data.decision === 'paused' ? 'paused' : ['cancelled', 'interrupted'].includes(data.decision) ? 'interrupted' : 'running'
        }
        break
      }
      case 'tool_execution_end': this.result(data, data.result); break
      case 'run_end': this.finish(data); break
      case 'error': this.error = data.message; break
    }
  }

  static restore(session, previous) {
    const chat = new Conversation()
    chat.run = session.run
    chat.inbox = session.inbox || []
    chat.outputs = (session.outputs || []).filter(o => o.status !== 'streaming')
    const scopes = Array.isArray(session.answerScopes) ? session.answerScopes : []
    let scopeCursor = 0
    for (const m of session.messages) {
      if (m.role === 'assistant' || m.role === 'user') chat.calls.clear()
      // A failed stream has a separate text-only attempt. Keep its error
      // metadata without displaying the same fragment as a completed answer.
      const failed = m.role === 'assistant' && ['error', 'aborted'].includes(m.stopReason)
      let explicitScope = null
      if (m.role === 'assistant' && !failed && scopeCursor < scopes.length) {
        // Match by exact timestamp when available, otherwise advance sequentially.
        let matchIdx = -1
        for (let k = scopeCursor; k < scopes.length; k++) {
          if (scopes[k].timestamp === m.timestamp) { matchIdx = k; break }
        }
        const chosen = matchIdx >= 0 ? scopes[matchIdx] : scopes[scopeCursor]
        scopeCursor = matchIdx >= 0 ? matchIdx + 1 : scopeCursor + 1
        explicitScope = { turn: chosen.turn, step: chosen.step, attempt: chosen.attempt }
      }
      chat.message(failed && chat.outputs.length ? { ...m, content: [] } : m, true, explicitScope)
    }
    for (const output of session.outputs || []) {
      if (output.status !== 'streaming') continue
      const scope = { turn: output.turn, step: output.step, attempt: output.attempt }
      chat.blocks = output.blocks.map(text => chat.add('text', { text, live: true, scope }))
    }
    for (const p of session.pending_approvals) chat.event('approval_required', p)
    if (session.run?.status !== 'running' && !session.is_streaming) chat.finish(session.run)
    // A poll rebuilds the transcript, but mounted nodes (user bubbles, collapsed
    // activity groups, and streaming/interactive cards) must keep stable identities
    // so periodic sync never tears down DOM nodes or flickers animations.
    if (previous) {
      const rowKey = row => {
        if (row.kind === 'tool' && row.id) return 'tool:' + row.id
        if (row.kind === 'user') return 'user:' + (row.time ?? '') + ':' + (row.text ?? '')
        if (row.kind === 'text' && row.scope) {
          const { turn, step, attempt } = row.scope
          return 'text:' + [turn, step, attempt].join(':')
        }
        if (row.kind === 'thinking') {
          const scope = row.scope ? [row.scope.turn, row.scope.step, row.scope.attempt].join(':') : ''
          return 'thinking:' + scope + ':' + (row.time ?? '')
        }
        return null
      }
      const index = rows => {
        const map = new Map()
        for (const row of rows) {
          const key = rowKey(row)
          if (!key) continue
          if (!map.has(key)) map.set(key, [])
          map.get(key).push(row)
        }
        return map
      }
      const old = index(previous.rows)
      const reused = new Map()
      for (const [key, rows] of index(chat.rows)) {
        const prior = old.get(key)
        if (!prior) continue
        rows.forEach((row, i) => {
          const target = prior[i]
          if (!target) return
          for (const prop of Object.keys(target)) delete target[prop]
          Object.assign(target, row)
          reused.set(row, target)
        })
      }
      chat.rows = chat.rows.map(row => reused.get(row) || row)
      chat.blocks = chat.blocks.map(row => reused.get(row) || row)
      for (const [id, row] of chat.calls) {
        if (reused.has(row)) chat.calls.set(id, reused.get(row))
      }
    }
    if (chat.run?.status !== 'failed') chat.error = ''
    return chat
  }
}
