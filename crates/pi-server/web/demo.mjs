// Uses the same reducer and views as a real turn. No tool, model or file access.
export const title = '调整 API 请求超时'
const oldText = 'pub const DEFAULT_TIMEOUT_SECS: u64 = 15;'
const newText = 'pub const DEFAULT_TIMEOUT_SECS: u64 = 30;'
const steps = [
  [
    ['read', { path: 'src/client.rs' }, 'fn client() -> Client {\n    Client::new(DEFAULT_TIMEOUT_SECS)\n}'],
    ['read', { path: 'src/config.rs' }, oldText],
    ['read', { path: 'tests/client.rs' }, '#[test]\nfn client_accepts_override() { /* … */ }'],
  ],
  [['grep', { path: 'src', pattern: 'DEFAULT_TIMEOUT_SECS' },
    'client.rs:8:     Client::new(DEFAULT_TIMEOUT_SECS)\nconfig.rs:1: ' + oldText]],
  [['edit', { path: 'src/config.rs', edits: [{ oldText, newText }] }, 'Successfully replaced 1 block(s).']],
  [['bash', { command: 'cargo test --test client' },
    'running 2 tests\ntest client_accepts_override ... ok\ntest client_uses_default ... ok\ntest result: ok. 2 passed; 0 failed']],
]
const summary = '查看客户端和配置文件，定位默认超时，再验证相关测试。'
const callId = (i, j) => 'demo-' + i + '-' + j
const content = text => [{ type: 'text', text }]

export function* playback() {
  const cursor = { turn: 1, step: 0, attempt: 1, status: 'running' }
  const message = (blocks, role = 'assistant') => ({ message: { role, content: blocks, timestamp: Date.now() } })
  yield [0, 'run_start', cursor]
  yield [0, 'message_end', message('把 API 的默认请求超时从 15 秒改成 30 秒，再跑一下相关测试。', 'user')]
  let rejected = false
  for (const [i, batch] of steps.entries()) {
    cursor.step = i + 1
    yield [160, 'step_start', { ...cursor }]
    const blocks = []
    if (!i) {
      for (let n = 2; n < summary.length; n += 2) {
        yield [62, 'message_update', message([{ type: 'thinking', thinking: summary.slice(0, n) }])]
      }
      blocks.push({ type: 'thinking', thinking: summary })
    }
    const calls = batch.map(([toolName, args], j) => ({ toolCallId: callId(i, j), toolName, args }))
    for (const call of calls) {
      blocks.push({ type: 'toolCall', id: call.toolCallId, name: call.toolName, arguments: call.args })
    }
    yield [200, 'message_end', message(blocks)]
    for (const call of calls) yield [130, 'tool_execution_start', call]
    for (const j of i === 0 ? [1, 0, 2] : [0]) {
      const call = calls[j]
      const [name, args, text] = batch[j]
      const result = { content: content(text) }
      if (name === 'edit') {
        const tool_call_id = call.toolCallId
        const decision = yield [150, 'approval_required', { tool_call_id, tool_name: name, args }]
        rejected = decision !== 'approve'
        yield [0, 'approval_resolved', { tool_call_id, decision }]
        if (rejected) result.content = content('已拒绝这次修改')
        else result.details = { diff: '-1 ' + oldText + '\n+1 ' + newText, firstChangedLine: 1 }
      } else if (name === 'bash') {
        const lines = text.split('\n')
        for (let n = 1; n <= lines.length; n++) {
          yield [400, 'tool_execution_update', { ...call, partialResult: { content: content(lines.slice(0, n).join('\n')) } }]
        }
        result.structuredContent = { exit_code: 0 }
      }
      const delay = name === 'grep' ? 960 : 480
      yield [delay, 'tool_execution_end', { ...call, durationMs: delay, isError: rejected, result }]
    }
    if (rejected) break
  }
  cursor.step++
  yield [250, 'step_start', { ...cursor }]
  const answer = rejected ? '已取消修改。超时设置仍为 **15 秒**，没有执行测试。'
    : '已将 `src/config.rs` 中的默认请求超时改为 **30 秒**。两项客户端测试均已通过。'
  for (let n = 2; n < answer.length; n += 2) yield [43, 'message_update', message(content(answer.slice(0, n)))]
  yield [0, 'message_end', message(content(answer))]
  yield [0, 'run_end', { ...cursor, status: 'completed' }]
}

export function demoTurns(chat) {
  const { run, rows } = chat
  if (!run) return []
  return [{ ...run, steps: Array.from({ length: run.step }, (_, i) => {
    const live = run.status === 'running' && i === run.step - 1
    const calls = (steps[i] || []).flatMap(([name], j) => {
      const row = rows.find(r => r.id === callId(i, j))
      if (!row) return []
      const state = ['done', 'failed'].includes(row.state) ? 'recorded' : 'running'
      return [{ name, state }]
    })
    return { step: i + 1, attempt: 1, status: live ? (calls.length ? 'tools_pending' : 'requesting') : 'completed', calls }
  }) }]
}
