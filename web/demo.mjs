// Uses the same reducer and views as a real turn. No tool, model or file access.
export const title = '调整 API 请求超时'
const oldText = 'const defaultTimeout = 15 * time.Second'
const newText = 'const defaultTimeout = 30 * time.Second'
const steps = [
  [
    ['read', { path: 'internal/client.go' }, 'func NewClient() *Client {\n\treturn &Client{Timeout: defaultTimeout}\n}'],
    ['read', { path: 'internal/config.go' }, oldText],
    ['read', { path: 'internal/client_test.go' }, 'func TestClientAcceptsOverride(t *testing.T) { /* … */ }'],
  ],
  [['grep', { path: 'internal', pattern: 'defaultTimeout' },
    'client.go:2: \treturn &Client{Timeout: defaultTimeout}\nconfig.go:1: ' + oldText]],
  [['edit', { path: 'internal/config.go', edits: [{ oldText, newText }] }, 'Successfully replaced 1 block(s).']],
  [['bash', { command: 'go test ./internal/...' },
    '=== RUN   TestClientAcceptsOverride\n--- PASS: TestClientAcceptsOverride (0.00s)\n=== RUN   TestClientUsesDefault\n--- PASS: TestClientUsesDefault (0.00s)\nPASS\nok  \tapp/internal\t0.012s']],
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
  const obBlock1 = [
    '```openblocks',
    '// @openblocks',
    'const [batchSize, setBatchSize] = useValue("batchSize", 8)',
    'const [autoRollback, setAutoRollback] = useValue("autoRollback", true)',
    'const total = 48',
    'const batches = Math.ceil(total / batchSize)',
    'const minutes = batches * (autoRollback ? 4 : 3)',
    'return <Stack panel>',
    '  <Row justify="between">',
    '    <Heading>灰度批处理与超时模拟</Heading>',
    '    <Badge tone={batches <= 6 ? "good" : "warn"}>{batches <= 6 ? "节奏紧凑" : "分批较细"}</Badge>',
    '  </Row>',
    '  <Grid min={118}>',
    '    <Metric large label="总发布批次数" value={batches} unit="批" />',
    '    <Metric label="每批实例数" value={batchSize} unit="个" />',
    '    <Metric label="预计耗时" value={minutes} unit="分钟" />',
    '  </Grid>',
    '  <Slider label="每批灰度实例数" min={4} max={16} step={1} value={batchSize} unit=" 个" onChange={setBatchSize} />',
    '  <Switch label="单批异常时自动回滚" checked={autoRollback} onChange={setAutoRollback} />',
    '</Stack>',
    '```',
  ].join('\n')
  const obBlock2 = [
    '```openblocks',
    '// @openblocks',
    'const [batchSize, setBatchSize] = useValue("batchSize", 8)',
    'const [autoRollback] = useValue("autoRollback", true)',
    'const sizes = [4, 6, 8, 10, 12, 16]',
    'const labels = sizes.map(s => s + "个/批")',
    'const data = sizes.map(s => Math.ceil(48 / s) * (autoRollback ? 4 : 3))',
    'const idx = Math.max(0, sizes.indexOf(batchSize))',
    'return <Stack gap={10}>',
    '  <Chart kind="bar" data={data} labels={labels} value={idx} onChange={i => setBatchSize(sizes[i] ?? 8)} format={v => v + " 分钟"} />',
    '  <Caption>点击柱形或拖动上方滑块均可实时联动；当前策略：{autoRollback ? "自动回滚（每批约 4 分钟）" : "人工确认（每批约 3 分钟）"}</Caption>',
    '</Stack>',
    '```',
  ].join('\n')
  const answer = rejected ? '已取消修改。超时设置仍为 **15 秒**，没有执行测试。'
    : '已将 `internal/config.go` 中的默认请求超时改为 **30 秒**。两项客户端测试均已通过。\n\n你可以在下方直接拖动滑块模拟灰度发布批次（基于 OpenBlocks UI 沙箱，后续内容继续流式到达时，你的调整会保持不变并实时联动下方图表）：\n\n'
      + obBlock1
      + '\n\n不同每批规模对应的总发布耗时对比：\n\n'
      + obBlock2
      + '\n\n调整完成后，可点击下方「填入草稿」或「按此方案追问」回传当前参数，也可点击卡片右上角「导出」下载 SVG/PNG/CSV/独立 HTML。'
  for (let n = 6; n < answer.length; n += 18) yield [28, 'message_update', message(content(answer.slice(0, n)))]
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
