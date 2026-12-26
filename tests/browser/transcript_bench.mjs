// Evaluated by Playwright on the real application origin. Time the same
// visible history and token sequence without a provider, SSE or network.
async () => {
  const { transcript, markdown } = await import('/ui/view.mjs')
  const root = document.createElement('div')
  const scroll = document.createElement('div')
  scroll.append(root)
  document.body.append(scroll)
  const view = transcript(root, scroll)
  const usage = { input: 120, output: 16, totalTokens: 136 }
  const rows = []
  for (let i = 0; i < 48; i++) {
    const time = 1700000000000 + i * 60000
    rows.push({ kind: 'user', text: '查看周报 ' + i, time })
    if (i % 12 === 0) rows.push({ kind: 'thinking', text: '核对资料', time, live: false })
    rows.push({ kind: 'text', text: '这是第 **' + i + '** 周的进度。', time, usage, live: false })
  }
  const last = rows.at(-1)
  last.live = true
  last.usage = null
  const session = { chat: { rows } }
  view.sync(session, true)
  const history = [...root.children].slice(0, -1)
  const observer = new MutationObserver(() => {})
  for (const row of history) observer.observe(row, { attributes: true, subtree: true, characterData: true, childList: true })
  const times = []
  for (let n = 0; n < 50; n++) {
    last.text += ' 新内容'
    const start = performance.now()
    view.sync(session, true)
    times.push(performance.now() - start)
  }
  const writes = observer.takeRecords().length
  observer.disconnect()
  const stable = history.every((row, i) => root.children[i] === row)
  const streamed = root.lastChild.querySelector('.markdown').textContent.split('新内容').length === 51
  const group = root.querySelector('.activity-group')
  group.querySelector('.activity-head').click()
  group.querySelector('.line').click()
  observer.observe(group, { attributes: true, subtree: true, characterData: true, childList: true })
  last.text += '。'
  view.sync(session, true)
  const expandedWrites = observer.takeRecords().length
  observer.disconnect()
  const expanded = group.querySelector('.line').getAttribute('aria-expanded') === 'true' &&
    group.querySelector('.inner').textContent === '核对资料'
  last.live = false
  last.usage = usage
  rows[2].text = '已修订'
  view.sync(session, true)
  const settled = !root.lastChild.querySelector('.answerFooter').hidden &&
    root.lastChild.querySelector('.answerFooter .meta button')?.ariaLabel.includes('复制') &&
    root.children[1].textContent.includes('已修订')

  // Measure churn inside the *current* answer separately from prior messages.
  last.live = true
  last.text = Array.from({ length: 160 }, (_, i) => '第 **' + i + '** 项，核对周末的行程。\n\n').join('') + '另外'
  view.sync(session, true)
  const body = root.lastChild.querySelector('.markdown')
  const sections = [...body.children].slice(0, -1)
  const longTimes = []
  for (let n = 0; n < 50; n++) {
    last.text += '，补充'
    const start = performance.now()
    view.sync(session, true)
    longTimes.push(performance.now() - start)
  }
  const retained = sections.filter((node, i) => body.children[i] === node).length
  const expected = document.createElement('div')
  function matchesFullRender() {
    view.sync(session, true)
    expected.replaceChildren(markdown(last.text))
    return expected.innerHTML === body.innerHTML
  }
  let equivalent = matchesFullRender()
  // Split a CRLF, a list, a link, a table and a code fence with an internal blank line.
  last.text = '已修订'
  for (const chunk of ['\r', '\n第二行\r\n', '\r\n1. 第一条\n', '2. 第二条\n\n> 提示\n',
    '> [来源](https://example.org)\n\n| 城市 | 时间 |\n', '|---|---|\n| 北京 | 9 |\n\n',
    '~~~js\nconst a = 1\n\n', 'const b = 2\n~~~\n\n', '**继续', '回答**']) {
    last.text += chunk
    equivalent &&= matchesFullRender()
  }
  last.text = '完全改写\n\n新内容'
  equivalent &&= matchesFullRender()
  last.live = false
  equivalent &&= matchesFullRender()
  view.sync({ chat: { rows: [] } }, true)
  scroll.remove()
  times.sort((a, b) => a - b)
  longTimes.sort((a, b) => a - b)
  return {
    writes, expandedWrites, expanded, stable, streamed, settled, p50_ms: +times[24].toFixed(3), p95_ms: +times[47].toFixed(3),
    retained, equivalent, long_p50_ms: +longTimes[24].toFixed(3), long_p95_ms: +longTimes[47].toFixed(3),
  }
}
