import { canGroup } from './tools.mjs'
import { active } from './events.mjs'

export const taskLabels = {
  running: '执行中', approval: '等待审批', completed: '已完成', paused: '已暂停',
  failed: '执行失败', interrupted: '已中断', incomplete: '待续写', aborted: '已停止',
  review: '待核实', ready: '待开始', history: '历史任务',
}

// Cards are display-only. Keep a stable identity across deltas and never
// insert another session's messages or tool IDs into the main Conversation.
export class TaskFeed {
  cards = new Map()

  // Keep only the final answer excerpt for this page. Never persist drafts,
  // tool contents or text from a failed attempt on the timeline.
  finish({id, chat}) {
    if (chat.run?.status !== 'completed') return
    const card = [...this.cards.values()].find(c => c.sessionId === id)
    const last = chat.rows.findLast(r => r.kind === 'user' || (r.kind === 'text' && r.text))
    if (card && last?.kind === 'text' && !last.live) card.result = last.text.slice(0, 180)
  }

  merge(rows, tasks, sessions, now = Date.now()) {
    const next = new Map()
    const cards = tasks.map(task => {
      const { id, sessionId } = task
      const saved = this.cards.get(id)
      const card = saved?.sessionId === sessionId ? saved : { kind: 'task', id, sessionId }
      const s = sessions.get(sessionId)
      if (s?.busy) delete card.result
      const run = s?.chat.run
      const tools = s ? [...s.chat.calls.values()].filter(t => active(t.state)) : []
      const attention = tools.find(t => t.state === 'approval')
      const status = attention ? 'approval' : (run?.needsReview?.length || task.needsReview) ? 'review' :
        s?.busy ? 'running' : run?.status || task.status || (task.preview ? 'history' : 'ready')
      const live = ['running','approval'].includes(status)
      const history = s?.chat.rows || []
      card.tools = history.slice(history.findLastIndex(r => r.kind === 'user') + 1)
        .filter(r => r.kind === 'tool').slice(-4).map(({name, state}) => ({name, state}))
      const last = s?.chat.rows.findLast(r => r.kind === 'user' || (r.kind === 'text' && r.text))
      const preview = last?.live && last.text.length > 180 ? '…' + last.text.slice(-179) : last?.text
      const detail = attention?.name || tools.map(t => t.name).join('、') ||
        (run?.pauseRequested ? '正在收尾' : preview || card.result || task.preview || '')
      Object.assign(card, {
        title: task.title, topicId: task.topicId, scheduledAt: task.scheduledAt, status, live, step: run?.step ?? task.step,
        detail: (task.bunnyPyramidL2 || detail).slice(0, 180), time: s?.started || Date.parse(task.modified),
        bunnyAssignmentId: task.bunnyAssignmentId || '',
        bunnyTier: task.bunnyTier || '',
        bunnyStatus: task.bunnyStatus || '',
        bunnyAttention: task.bunnyAttention || '',
        bunnyReworkCount: task.bunnyReworkCount || 0,
        bunnyClaimPending: Boolean(task.bunnyClaimPending),
        bunnyClaimRevision: task.bunnyClaimRevision || '',
      })
      next.set(id, card)
      return card
    }).sort((a, b) => a.time - b.time)
    this.cards = next
    let recent = 0
    for (let i = cards.length - 1; i >= 0; i--) {
      const c = cards[i]
      c.folded = ['completed','history','aborted','ready'].includes(c.status)
        && (now - c.time >= 86400000 || ++recent > 3)
    }
    if (!cards.length) return rows
    const cached = this.cached
    if (cached?.rows === rows && cached.count === rows.length && cached.last === rows.at(-1)
      && cards.length === cached.cards.length && cards.every((c, i) => c === cached.cards[i] && c.time === cached.times[i])) {
      return cached.result
    }
    // Insert between turns only, keeping tool batches and their replies intact.
    const result = []
    let i = 0
    for (const row of rows) {
      if (row.kind === 'user') {
        while (i < cards.length && cards[i].time < row.time) result.push(cards[i++])
      }
      result.push(row)
    }
    while (i < cards.length) result.push(cards[i++])
    this.cached = { rows, count: rows.length, last: rows.at(-1), result, cards, times: cards.map(c => c.time) }
    return result
  }
}

// A display item references the original rows. Calls are never merged in the
// transcript or in the journal. Only index newly appended rows during a stream.
export const pageSize = 100
export class Timeline {
  items = []
  seen = 0
  start = 0
  end = 0

  sync(rows, follow) {
    const wasLatest = this.end === this.items.length
    // A restored snapshot may reuse the final answer while replacing earlier tools.
    if (this.seen && (this.rows !== rows || this.last !== rows[this.seen - 1] || this.lastName !== this.last.name)) {
      this.items = []
      this.seen = 0
    }
    for (; this.seen < rows.length; this.seen++) {
      const row = rows[this.seen]
      if (canGroup(rows[this.seen - 1], row)) this.items.at(-1).push(row)
      else this.items.push([row])
    }
    this.rows = rows
    this.last = rows.at(-1)
    this.lastName = this.last?.name
    if (follow || !this.end || this.end > this.items.length) this.latest()
    // Appending below a reader must not evict the row they're inspecting.
    else if (wasLatest) this.end = Math.min(this.items.length, this.start + 2 * pageSize)
  }

  latest() {
    this.end = this.items.length
    this.start = Math.max(0, this.end - pageSize)
  }

  earlier() {
    this.start = Math.max(0, this.start - pageSize)
    this.end = Math.min(this.end, this.start + 2 * pageSize)
  }

  later() {
    this.end = Math.min(this.items.length, this.end + pageSize)
    this.start = Math.max(this.start, this.end - 2 * pageSize)
  }

  jump(index) {
    this.start = Math.max(0, index - Math.floor(pageSize / 2))
    this.end = Math.min(this.items.length, this.start + pageSize)
  }
}
