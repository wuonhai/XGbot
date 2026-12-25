import test from 'node:test'
import assert from 'node:assert/strict'
import { Conversation, buildResolutions, canReconcile, canResume, readEvents } from './events.mjs'
import { Timeline, pageSize } from './timeline.mjs'
import { editPreview, groupState, registerToolRenderer, searchResult, terminalTail, toolRenderer } from './tools.mjs'

const text = text => ({ type: 'text', text })
const assistant = (...content) => ({ role: 'assistant', timestamp: 123, content })
const tool = id => ({ type: 'toolCall', id, name: 'read', arguments: { path: id } })
const start = id => ({ toolName: 'read', toolCallId: id, args: { path: id } })
const result = { content: [text('ok')] }
const cursor = { turn: 1, step: 1, attempt: 2, status: 'running' }

test('POST SSE preserves fragmented UTF-8, keepalives and multiple data lines', async () => {
  const body = new ReadableStream({
    start(controller) {
      const source = ': ping\r\n\r\nevent: message_update\r\ndata: {\r\ndata: "value":"回答"}\r\n\r\nevent: run_end\ndata: {}\n\n'
      for (const byte of new TextEncoder().encode(source)) controller.enqueue(Uint8Array.of(byte))
      controller.close()
    },
  })
  const events = []
  await readEvents(body, (...args) => events.push(args))
  assert.deepEqual(events, [['message_update', { value: '回答' }], ['run_end', {}]])
})

test('optimistic echo, incremental snapshots and history exclude private metadata', () => {
  const c = new Conversation()
  c.add('user', { text: 'go' })
  c.optimistic = true
  c.event('run_start', cursor)
  const user = { role: 'user', content: [text('go\n\n<system-reminder>internal</system-reminder>')] }
  c.event('message_end', { message: user })
  const hidden = { type: 'thinking', redacted: true, thinking: 'secret', thinkingSignature: 'secret' }
  c.event('message_update', { message: assistant(hidden, text('a')) })
  const final = assistant(hidden, text('abc'))
  c.event('message_end', { message: final })
  const restored = Conversation.restore({
    messages: [{ role: 'system', content: 'secret' }, user, final], pending_approvals: [],
  })
  for (const chat of [c, restored]) {
    assert.deepEqual(chat.rows.map(r => r.text), ['go', '', 'abc'])
    assert.doesNotMatch(JSON.stringify(chat.rows), /secret|internal/)
  }
})

test('a live guard warning survives step start and clears on correction or progress', () => {
  const chat = new Conversation()
  const loopGuard = { kind: 'repeat', tool: 'read', count: 3, period: 1 }
  chat.event('step_start', cursor)
  chat.event('step_end', { ...cursor, loopGuard })
  chat.event('step_start', { ...cursor, step: 2 })
  assert.deepEqual(chat.loopGuard, loopGuard)
  chat.event('step_end', { ...cursor, step: 2, loopGuard: null })
  assert.equal(chat.loopGuard, null)
  chat.event('step_end', { ...cursor, loopGuard })
  assert.equal(chat.loopGuard, null)
  chat.event('step_end', { ...cursor, step: 2, loopGuard })
  chat.event('step_start', { ...cursor, step: 3, inboxId: 123 })
  assert.equal(chat.loopGuard, null)
})

test('intervention settles an approval and a never-started tool with durable skips', () => {
  const chat = new Conversation()
  const approval = { tool_call_id: 'a', tool_name: 'read', approval_id: 'old' }
  const message = assistant(tool('a'), tool('b'))
  chat.event('step_start', cursor)
  chat.event('message_end', { message })
  chat.event('approval_required', approval)
  chat.event('approval_resolved', { ...approval, decision: 'interrupted' })
  assert.equal(chat.calls.get('a').state, 'interrupted')
  const messages = [message]
  for (const id of ['a', 'b']) {
    const skipped = { ...result, details: { skipped: 'interrupt', inboxId: 5 } }
    chat.event('tool_execution_end', { ...start(id), isError: true, result: skipped })
    messages.push({ role: 'toolResult', ...start(id), ...skipped, isError: true })
  }
  chat.queued({ id: 5, kind: 'interrupt' }, 'replan')
  chat.event('step_start', { ...cursor, step: 2, inboxId: 5 })
  assert.deepEqual(chat.inbox, [])
  for (const c of [chat, Conversation.restore({ messages, pending_approvals: [], run: cursor })]) {
    assert.deepEqual(c.rows.filter(r => r.kind === 'tool').map(r => r.state), ['skipped', 'skipped'])
  }
})

test('a delayed approval event cannot settle a new request for the same tool', () => {
  const chat = new Conversation()
  const old = { tool_call_id: 'a', tool_name: 'read', approval_id: 'old' }
  const next = { ...old, approval_id: 'new' }
  chat.event('approval_required', old)
  chat.event('approval_resolved', { ...old, decision: 'paused' })
  chat.event('approval_required', next)
  chat.event('approval_resolved', { ...old, decision: 'approve' })
  const row = chat.calls.get('a')
  assert.equal(row.approvalId, 'new')
  assert.equal(row.state, 'approval')
  chat.event('approval_resolved', { ...next, decision: 'approve' })
  assert.equal(row.state, 'running')
  assert.equal(row.approvalId, undefined)
})

test('retry_wait and attempt_start keep the logical step and replace empty stream placeholders', () => {
  const chat = new Conversation()
  chat.event('step_start', cursor)
  chat.event('message_start', { message: assistant(text('')) })
  chat.event('retry_wait', { ...cursor, retry: { delayMs: 500 } })
  assert.equal(chat.run.retry.delayMs, 500)
  chat.event('attempt_start', { ...cursor, attempt: 3 })
  chat.event('message_end', { message: assistant(text('new')) })
  assert.equal(chat.run.attempt, 3)
  assert.equal(chat.run.step, 1)
  assert.deepEqual(chat.rows.map(r => r.text), ['new'])
})

test('child dispatch updates remain separate and stale attempts are ignored', () => {
  const chat = new Conversation()
  const usage = { steps: 1, modelCalls: 1, toolCalls: 1 }
  chat.event('run_start', { ...cursor, usage })
  chat.event('budget_update', { ...cursor, usage, childUsage: { modelCalls: 2 } })
  chat.event('budget_update', { ...cursor, attempt: 1, usage, childUsage: { modelCalls: 9 } })
  assert.equal(chat.run.childUsage?.modelCalls, 2)
  assert.equal(chat.run.usage.modelCalls, 1)
})

test('a pause drains live tools, leaves pending approvals resumable and ignores stale notifications', () => {
  const chat = new Conversation()
  chat.event('run_start', { ...cursor })
  chat.event('message_end', { message: assistant(tool('one'), tool('two')) })
  chat.event('tool_execution_start', start('one'))
  chat.event('approval_required', { tool_call_id: 'two', tool_name: 'read' })
  const usage = { steps: 1, modelCalls: 1, toolCalls: 1 }
  chat.event('budget_update', { ...cursor, usage })
  assert.deepEqual(chat.run.usage, usage)
  const draining = { ...cursor, usage, pauseRequested: true }
  chat.event('pause_requested', draining)
  assert.equal(chat.run.pauseRequested, true)
  assert.equal(chat.calls.get('one').state, 'running')
  chat.event('approval_resolved', { tool_call_id: 'two', decision: 'paused' })
  chat.event('tool_execution_end', { ...start('one'), result })
  chat.event('run_end', { ...cursor, status: 'paused', usage })
  chat.event('pause_requested', draining)
  assert.equal(chat.run.status, 'paused')
  assert.equal(canResume(chat.run), true)
  assert.equal(canResume({ ...chat.run, needsReview: ['one'] }), false)
  assert.equal(groupState([...chat.calls.values()]), 'paused')
  assert.equal(chat.calls.get('one').state, 'done')
  chat.event('run_resume', { ...cursor, attempt: 3 })
  chat.event('pause_requested', draining)
  assert.equal(chat.run.attempt, 3)
})

test('resuming after a final answer keeps one copy of the saved text', () => {
  const message = { ...assistant(text('已保存')), stopReason: 'stop' }
  const chat = Conversation.restore({ run: { ...cursor, status: 'paused' }, messages: [message], pending_approvals: [] })
  chat.event('run_resume', { ...cursor, stepStatus: 'completed' })
  chat.event('message_start', { message })
  chat.event('message_end', { message })
  assert.deepEqual(chat.rows.map(row => row.text), ['已保存'])
})

test('durable inbox handles late acknowledgements and a frozen request retry', () => {
  const chat = new Conversation()
  const steer = { id: 5, kind: 'steer' }
  chat.queued(steer, 'change')
  chat.queued(steer, 'change')
  chat.queued({ id: 6, kind: 'follow_up' }, 'next')
  assert.deepEqual(chat.inbox.map(item => item.message), ['change', 'next'])
  chat.event('step_start', { ...cursor, inboxId: 5 })
  chat.queued(steer, 'change')
  chat.event('step_start', { ...cursor, attempt: 3, inboxId: 5 })
  assert.deepEqual(chat.inbox.map(item => item.message), ['next'])
  chat.event('step_start', { ...cursor, step: 2, inboxId: 6 })
  assert.deepEqual(chat.inbox, [])
})

test('live stream snapshots and interrupted generations never share an answer row', () => {
  const old = { turn: 1, step: 1, attempt: 1, status: 'interrupted', blocks: ['前文', '第二段'] }
  const live = { ...old, attempt: 2, status: 'streaming', blocks: ['重写'] }
  const session = { messages: [], pending_approvals: [], run: cursor, outputs: [old, live] }
  const chat = Conversation.restore(session)
  assert.deepEqual(chat.outputs, [old])
  assert.deepEqual(chat.rows.map(r => r.text), ['重写'])
  assert.equal(chat.rows[0].live, true)
  const failed = { ...assistant(text('第二段')), stopReason: 'error' }
  const retry = Conversation.restore({ ...session, messages: [failed], outputs: [old], run: { ...cursor, status: 'failed' } })
  retry.event('run_resume', cursor)
  retry.event('step_start', cursor)
  retry.event('message_end', { message: assistant(text('新答案')) })
  assert.deepEqual(retry.rows.map(r => r.text), ['新答案'])
  assert.deepEqual(retry.outputs, [old])
})

test('concurrent calls keep identities through approval and out-of-order results', () => {
  const c = new Conversation()
  c.event('message_update', { message: assistant(tool('a')) })
  c.event('message_end', { message: assistant(tool('a'), tool('b')) })
  const [a, b] = c.rows
  assert.equal(a.state, 'preparing')
  for (const id of ['a', 'b']) c.event('tool_execution_start', start(id))
  c.event('approval_required', { tool_call_id: 'a', tool_name: 'read' })
  c.event('tool_execution_update', { ...start('b'), partialResult: result })
  assert.equal(b.output, 'ok')
  c.event('tool_execution_end', { ...start('b'), result, isError: true })
  assert.equal(a.state, 'approval')
  assert.equal(b.state, 'failed')
  c.event('approval_resolved', { tool_call_id: 'a' })
  assert.equal(a.state, 'running')
  c.event('tool_execution_end', { ...start('a'), result, durationMs: 14 })
  c.event('message_end', { message: { role: 'toolResult', ...start('a'), ...result } })
  assert.equal(a.duration, 14)
  assert.equal(a.state, 'done')
  assert.equal(c.rows.length, 2)
  c.event('step_start', { ...cursor, step: 2 })
  c.event('message_end', { message: assistant(tool('a')) })
  assert.equal(c.rows.length, 3)
})

test('uncertain effects block resume and a replayed answer reuses the saved call', () => {
  const message = assistant(text('checking'), tool('a'))
  const run = { ...cursor, status: 'interrupted', needsReview: ['a'] }
  assert.equal(canResume(run), false)
  const c = Conversation.restore({ messages: [message], pending_approvals: [], run })
  assert.equal(c.rows[1].state, 'review')
  assert.equal(canResume({ ...run, needsReview: [] }), true)
  c.event('run_resume', cursor)
  c.event('step_start', cursor)
  c.event('message_start', { message })
  c.event('message_end', { message })
  c.event('message_end', { message: { role: 'toolResult', ...start('a'), ...result } })
  assert.equal(c.rows[1].state, 'done')
  assert.equal(c.rows.length, 2)
})

test('a failed partial response is superseded by the retried step', () => {
  const c = new Conversation()
  c.event('message_end', { message: { ...assistant(text('partial')), stopReason: 'error' } })
  c.event('run_end', { ...cursor, status: 'failed' })
  c.event('run_resume', cursor)
  c.event('step_start', cursor)
  c.event('message_end', { message: assistant(text('final')) })
  assert.deepEqual(c.rows.map(r => r.text), ['final'])
})

test('output limit can resume without duplicating text, skipped tools or the continuation reminder', () => {
  const message = { ...assistant(text('前半段'), tool('x')), stopReason: 'length' }
  const skipped = { role: 'toolResult', ...start('x'), ...result, isError: true, details: { skipped: 'output_limit' } }
  const run = { ...cursor, status: 'incomplete', endReason: 'output_limit' }
  assert.equal(canResume(run), true)
  for (const action of ['continue', 'regenerate']) {
    const c = Conversation.restore({ messages: [message, skipped], pending_approvals: [], run })
    assert.equal(c.rows[1].state, 'skipped')
    c.event('run_resume', cursor)
    c.event('step_start', cursor)
    if (action === 'continue') {
      c.event('message_start', { message })
      c.event('message_end', { message })
      c.event('message_end', { message: skipped })
      c.event('step_start', { ...cursor, step: 2 })
      c.event('message_end', { message: { role: 'user', content: '<system-reminder>Continue</system-reminder>' } })
    }
    c.event('message_end', { message: assistant(text('完成')) })
    assert.deepEqual(c.rows.map(r => r.text ?? r.id), action === 'continue' ? ['前半段', 'x', '完成'] : ['完成'])
  }
})

test('the registry has a safe fallback and accepts a local renderer', () => {
  assert.equal(toolRenderer('__proto__').icon, 'wrench')
  const renderer = { icon: 'file', label: 'notes' }
  registerToolRenderer('example-notes', renderer)
  assert.equal(toolRenderer('example-notes'), renderer)
  for (const name of ['bash', 'powershell', 'shell', 'zsh']) assert.equal(toolRenderer(name).icon, 'terminal')
})

test('only adjacent calls in one assistant batch group, never writes or other steps', () => {
  const c = new Conversation()
  const edit = id => ({ ...tool(id), name: 'edit' })
  const first = assistant(tool('a'), tool('b'), text('stop'), tool('c'), edit('d'), edit('e'), tool('f'))
  for (const message of [first, assistant(tool('a'), tool('b'))]) {
    c.event('step_start', cursor)
    c.event('message_end', { message })
  }
  const timeline = new Timeline()
  timeline.sync(c.rows, true)
  assert.deepEqual(timeline.items.map(group => group.length), [2, 1, 1, 1, 1, 1, 2])
  const [a, b] = timeline.items.at(-1)
  c.event('approval_required', { tool_call_id: 'a', tool_name: 'read' })
  c.event('tool_execution_end', { ...start('b'), result, isError: true })
  assert.equal(groupState([a, b]), 'approval')
  c.event('tool_execution_end', { ...start('a'), result })
  assert.equal(groupState([a, b]), 'failed')
  assert.equal(timeline.items[0][0].state, 'preparing')
  assert.equal(c.rows.length, 9)
})

test('live and restored tool calls preserve rich results alongside text', () => {
  const c = new Conversation()
  const details = { diff: '-1 old\n+1 new', firstChangedLine: 1 }
  const msg = { role: 'toolResult', ...start('a'), ...result, details }
  const snapshot = Conversation.restore({ messages: [assistant(tool('a')), msg], pending_approvals: [] })
  c.event('tool_execution_end', { ...start('a'), result: { ...result, details, structuredContent: { exit_code: 0 } } })
  c.event('message_end', { message: msg })
  assert.equal(c.rows.length, 1)
  assert.equal(c.rows[0].structured.exit_code, 0)
  for (const chat of [c, snapshot]) {
    assert.equal(chat.rows[0].output, 'ok')
    assert.deepEqual(chat.rows[0].details, details)
  }
})

test('edit previews accept legacy arguments and multiple verified pairs only', () => {
  const pair = { oldText: 'old', newText: 'new\nnext' }
  assert.deepEqual(editPreview(pair), [['- old', '+ new', '+ next']])
  assert.equal(editPreview({ edits: [pair, pair] }).length, 2)
  assert.deepEqual(editPreview({ edits: [pair, {}] }), [])
})

test('search distinguishes hits, context, limits, empty results and failed tools', () => {
  const row = { name: 'grep', state: 'done', output: 'C:\\src\\a.rs-9- before\nC:\\src\\a.rs:10: value:42: x\n\n[limit reached]' }
  const parsed = searchResult(row)
  assert.equal(parsed.limited, true)
  assert.equal(parsed.entries[0].context, true)
  assert.equal(parsed.entries[1].number, '10')
  assert.equal(parsed.entries[1].text, 'value:42: x')
  assert.equal(parsed.entries[1].path, 'C:\\src\\a.rs')
  assert.match(parsed.summary, /1 个匹配行/)
  assert.equal(searchResult({ ...row, state: 'failed' }), undefined)
  assert.equal(searchResult({ ...row, output: 'No matches found' }).entries.length, 0)
  assert.equal(searchResult({ name: 'find', state: 'done', output: 'a.rs\nb.rs' }).entries.length, 2)
})

test('terminal snapshots replace prior output, show a bounded tail and retain raw text', () => {
  const c = new Conversation()
  for (const output of ['first', 'first\n\x1b[32mnext\x1b[0m']) {
    c.event('tool_execution_update', { ...start('a'), partialResult: { content: [text(output)] } })
  }
  assert.equal(terminalTail(c.rows[0].output), 'first\nnext')
  assert.match(c.rows[0].output, /\x1b/)
  assert.equal(terminalTail('line\n'.repeat(100)).split('\n').length, 12)
})

test('a reader can page through thousands of messages while streaming stays at the tail', () => {
  const rows = Array.from({ length: 2000 }, (_, n) => ({ kind: 'text', text: String(n) }))
  const t = new Timeline()
  t.sync(rows, true)
  assert.equal(t.start, 2000 - pageSize)
  t.earlier()
  t.earlier()
  const window = [t.start, t.end]
  rows.push({ kind: 'user', text: 'new' })
  t.sync(rows, false)
  assert.deepEqual([t.start, t.end], window)
  assert.equal(t.items.length, 2001)
  t.jump(30)
  assert.equal(t.start, 0)
  while (t.end < t.items.length) {
    t.later()
    assert.ok(t.end - t.start <= pageSize * 2)
  }
  rows.length = 20
  t.sync(rows, true)
  assert.deepEqual([t.start, t.end], [0, 20])
})

test('approval lifecycle transitions tool rows cleanly on approve and reject', () => {
  for (const decision of ['approve', 'reject']) {
    const c = new Conversation()
    c.event('run_start', { turn: 1, step: 0, attempt: 1, status: 'running' })
    c.event('approval_required', {
      approval_id: 'ap-1',
      tool_call_id: 'tc-edit',
      tool_name: 'edit',
      args: { path: 'a.txt', oldText: 'old', newText: 'new' },
      risk: 'medium',
      reason: '修改重要文件前确认',
      connector_name: '工作区与文件',
    })
    assert.equal(c.rows.find(r => r.id === 'tc-edit').state, 'approval')
    assert.equal(c.rows.find(r => r.id === 'tc-edit').connectorName, '工作区与文件')
    c.event('approval_resolved', { approval_id: 'ap-1', tool_call_id: 'tc-edit', decision })
    const accepted = decision === 'approve'
    c.event('tool_execution_end', {
      toolCallId: 'tc-edit',
      toolName: 'edit',
      isError: !accepted,
      result: { content: [text(accepted ? 'edited' : 'rejected')] },
    })
    c.event('run_end', { turn: 1, step: 1, attempt: 1, status: 'completed' })
    assert.equal(c.rows.find(r => r.id === 'tc-edit').state, accepted ? 'done' : 'failed')
    assert.equal(c.run.status, 'completed')
  }
})

test('reconcile helpers validate needsReview decisions and shape resume payloads', () => {
  assert.equal(canReconcile({ status: 'failed', needsReview: ['c1'] }), true)
  assert.equal(canReconcile({ status: 'interrupted', needsReview: ['c1', 'c2'] }), true)
  assert.equal(canReconcile({ status: 'running', needsReview: ['c1'] }), false)
  assert.equal(canReconcile({ status: 'failed', needsReview: [] }), false)
  assert.deepEqual(
    buildResolutions(['c1', 'c2', 'c3'], {
      c1: { outcome: 'completed', result: '  receipt #42  ' },
      c2: { outcome: 'failed', result: 'timeout on bank API' },
      c3: { outcome: 'not_executed', result: '' },
    }),
    [
      { toolCallId: 'c1', outcome: 'completed', result: 'receipt #42' },
      { toolCallId: 'c2', outcome: 'failed', result: 'timeout on bank API' },
      { toolCallId: 'c3', outcome: 'not_executed' },
    ],
  )
  assert.throws(() => buildResolutions(['c1'], { c1: { outcome: 'completed', result: '   ' } }))
  assert.throws(() => buildResolutions(['c1'], { c1: { outcome: 'failed', result: '' } }))
  assert.throws(() => buildResolutions(['c1'], { c1: { outcome: 'bogus', result: 'ok' } }))
})

test('Conversation attaches stable (turn, step, attempt) scopes on live stream and restore', () => {
  const live = new Conversation()
  live.event('step_start', { turn: 2, step: 3, attempt: 1, status: 'running' })
  live.event('message_end', { message: assistant(text('hello ui')) })
  assert.deepEqual(live.rows[0].scope, { turn: 2, step: 3, attempt: 1 })

  const restored = Conversation.restore({
    messages: [assistant(text('hello ui'))],
    answerScopes: [{ turn: 2, step: 3, attempt: 1, timestamp: 123 }],
    pending_approvals: [],
    run: { turn: 2, step: 3, attempt: 1, status: 'completed' },
  })
  assert.deepEqual(restored.rows[0].scope, { turn: 2, step: 3, attempt: 1 })
})

test('polling keeps the original text row across drafts and final delivery but not a regenerated answer', () => {
  const poll = (blocks, attempt = 1) => ({ messages: [], pending_approvals: [], is_streaming: true,
    outputs: [{ status: 'streaming', turn: 1, step: 1, attempt, blocks }] })
  const a = Conversation.restore(poll(['card']))
  const b = Conversation.restore(poll(['card and text']), a)
  assert.equal(b.rows[0], a.rows[0])
  assert.equal(b.rows[0].text, 'card and text')
  const c = Conversation.restore({ messages: [assistant(text('card and text'))], pending_approvals: [],
    answerScopes: [{turn:1,step:1,attempt:1,timestamp:123}] }, b)
  assert.equal(c.rows[0], a.rows[0])
  assert.equal(c.rows[0].live, false)
  const retry = Conversation.restore(poll(['card'], 2), c)
  assert.notEqual(retry.rows[0], c.rows[0])
})

test('a poll replaces earlier tool rows even when the focused last answer row was reused', () => {
  const timeline = new Timeline()
  const card = { kind:'text', text:'plan' }
  const call = { kind:'tool', name:'read', status:'running' }
  timeline.sync([call, card], true)
  const done = { ...call, status:'completed' }
  timeline.sync([done, card], true)
  assert.equal(timeline.items[0][0], done)
  assert.equal(timeline.items[1][0], card)
})

test('polling preserves user, thinking and tool row identities across syncs without flicker', () => {
  const userMsg = { role: 'user', timestamp: 100, content: [text('创建测试文件')] }
  const asstMsg = assistant(
    { type: 'thinking', thinking: 'Checking path' },
    { type: 'toolCall', id: 'tc-1', name: 'write', arguments: { path: 'a.txt', content: 'hi' } },
  )
  const snapshot1 = {
    messages: [userMsg, asstMsg],
    answerScopes: [{ turn: 1, step: 1, attempt: 1, timestamp: 123 }],
    pending_approvals: [{ approval_id: 'ap-1', tool_call_id: 'tc-1', tool_name: 'write', args: { path: 'a.txt', content: 'hi' }, scope_key: 'write', risk: 'medium' }],
    is_streaming: true,
    run: { turn: 1, step: 1, attempt: 1, status: 'running' },
  }
  const first = Conversation.restore(snapshot1)
  const second = Conversation.restore(snapshot1, first)
  assert.equal(second.rows.length, first.rows.length)
  assert.equal(second.rows[0], first.rows[0])
  assert.equal(second.rows[1], first.rows[1])
  assert.equal(second.rows[2], first.rows[2])
  assert.equal(second.calls.get('tc-1'), first.calls.get('tc-1'))
  assert.equal(second.rows[2].state, 'approval')

  const resolved = Conversation.restore({
    ...snapshot1,
    messages: [userMsg, asstMsg, { role: 'toolResult', toolCallId: 'tc-1', toolName: 'write', content: [text('ok')] }],
    pending_approvals: [],
    is_streaming: false,
    run: { turn: 1, step: 1, attempt: 1, status: 'completed' },
  }, second)
  assert.equal(resolved.rows[2], first.rows[2])
  assert.equal(resolved.rows[2].state, 'done')
  assert.equal(resolved.rows[2].approvalId, undefined)
})

test('Conversation accumulates per-turn token usage across multi-step tool calls onto final reply', () => {
  const step1 = {
    role: 'assistant', timestamp: 200,
    content: [tool('tc-1')],
    usage: { input: 800, output: 120, cacheRead: 4000, cacheWrite: 0, totalTokens: 4920 },
  }
  const res1 = { role: 'toolResult', toolCallId: 'tc-1', toolName: 'read', content: [text('file data')] }
  const step2 = {
    role: 'assistant', timestamp: 210,
    content: [text('核对完成，合计 15,000 元。')],
    usage: { input: 300, output: 280, cacheRead: 4900, cacheWrite: 0, totalTokens: 5480 },
  }
  const restored = Conversation.restore({
    messages: [{ role: 'user', timestamp: 190, content: [text('帮我核对')] }, step1, res1, step2],
    pending_approvals: [],
    run: { turn: 1, step: 2, attempt: 1, status: 'completed' },
  })
  const reply = restored.rows.find(r => r.kind === 'text')
  assert.deepEqual(reply.usage, {
    input: 1100,
    output: 400,
    cacheRead: 8900,
    cacheWrite: 0,
    totalTokens: 10400,
    calls: 2,
  })
})
