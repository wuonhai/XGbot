// Run in the XGbot root with Node 22+, Chrome and playwright-core.
// Build first: cargo build --locked -p pi-server --bin pi-server
// node crates/pi-server/tests/browser/intelligent-ui.cjs
// Optional overrides: PLAYWRIGHT_CORE, CHROME_PATH, PI_SERVER_BIN
// Uses a loopback mock provider, a private temporary workspace and no real API key.
// The tests check desired user-visible behavior. A failed check sets exit code 1.
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const http = require('node:http')
const { spawn } = require('node:child_process')
const { once } = require('node:events')
const { setTimeout: delay } = require('node:timers/promises')
const core = process.env.PLAYWRIGHT_CORE || require.resolve('playwright-core', {
  paths: [process.cwd(), __dirname]
})
const { chromium } = require(core)
const bin = path.resolve(process.env.XGBOT_BIN || process.env.PI_SERVER_BIN || 'xgbot' + (process.platform === 'win32' ? '.exe' : ''))
const chrome = process.env.CHROME_PATH || (process.platform === 'win32' ? 'C:/Program Files/Google/Chrome/Application/chrome.exe' : undefined)
const fence = String.fromCharCode(96).repeat(3)
const slider = { type: 'slider', id: 'size', min: 4, max: 16, value: 8, label: '每批数量' }
const field = { type: 'input', id: 'note', label: '备注' }
const metric = { type: 'metric', label: '每批', value: '$size' }
const btn = { type: 'button', label: '填入指令', action: { type: 'fill_prompt', template: '每批 {{size}} 份' } }
function box(children = [slider, field, metric, btn]) {
  return [fence + 'xg-ui', JSON.stringify({ version: 1, id: 'plan', children }), fence, ''].join('\n')
}
const listen = server => new Promise((resolve, reject) => {
  server.once('error', reject)
  server.listen(0, '127.0.0.1', () => resolve(server.address().port))
})
const results = []
function check(name, ok, detail) {
  results.push({ name, ok, detail })
  console.log(ok ? 'PASS' : 'FAIL', name, JSON.stringify(detail))
}
async function main() {
  if (!fs.existsSync(bin)) throw Error('Build pi-server first')
  const tmp = fs.realpathSync(os.tmpdir())
  const root = fs.mkdtempSync(path.join(tmp, 'xgbot-ui-review-'))
  const data = path.join(root, 'data')
  const portHolder = http.createServer()
  const port = await listen(portHolder)
  const base = 'http://127.0.0.1:' + port
  let content = '', finishReason = 'stop', waitForTail = false, release, calls = 0, child, browser
  const mock = http.createServer(async (req, res) => {
    for await (const chunk of req) {}
    calls++
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    function send(delta, finish_reason = null) {
      const body = { id: 'mock', object: 'chat.completion.chunk', choices: [{ index: 0, delta, finish_reason }] }
      res.write('data: ' + JSON.stringify(body) + '\n\n')
    }
    send({ role: 'assistant', content })
    if (waitForTail) {
      await new Promise(resolve => { release = resolve })
      send({ content: '补充完成。' })
    }
    send({}, finishReason)
    res.end('data: [DONE]\n\n')
  })
  const mockPort = await listen(mock)
  portHolder.close()
  async function start() {
    child = spawn(bin, [
      '--host', '127.0.0.1', '--port', String(port), '--cwd', root, '--sessions-dir', data,
      '--tools', 'read_only', '--provider', 'openai', '--api', 'openai-completions',
      '--base-url', 'http://127.0.0.1:' + mockPort + '/v1', '--model', 'mock-local',
      '--api-key', 'mock-only', '--thinking', 'off'
    ], { windowsHide: true, cwd: root, stdio: ['ignore', 'ignore', 'inherit'] })
    for (let i = 0; i < 70; i++) {
      await delay(75)
      if (child.exitCode !== null) throw Error('pi-server stopped')
      try { if ((await fetch(base + '/health')).ok) return } catch {}
    }
    throw Error('pi-server startup timeout')
  }
  async function stop() {
    if (!child || child.exitCode !== null || child.signalCode !== null) return
    const exit = once(child, 'exit')
    child.kill()
    await exit
  }
  try {
    await start()
    browser = await chromium.launch({ executablePath: chrome, headless: true, args: ['--no-first-run', '--disable-background-networking'] })
    const page = await browser.newPage()
    const errors = []
    page.setDefaultTimeout(6000)
    page.on('pageerror', e => errors.push(e.message))
    const q = s => page.locator(s)
    const range = q('.xg-slider input')
    const note = q('.xg-input')
    const card = q('.xg-ui-card')
    const prompt = q('#prompt')
    const api = async (url, body) => {
      const init = body ? { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) } : {}
      const r = await fetch(base + url, init)
      if (!r.ok) throw Error(url + ' ' + r.status + ' ' + await r.text())
      return r.json()
    }
    const snap = c => api('/sessions/' + c.id)
    const saved = (target = page) => target.waitForResponse(r =>
      r.url().endsWith('/ui-state') && r.request().method() === 'PUT' && r.ok(), { timeout: 6000 })
    async function visit(c, target = page) {
      await target.goto('about:blank')
      await target.goto(base + '/#session/' + c.id)
      await target.locator('.online').first().waitFor({ timeout: 6000 })
    }
    async function go(body, { enableUi = true, streaming = false, reason = 'stop' } = {}) {
      const c = await api('/sessions', { name: 'UI review', enableUi })
      content = body
      waitForTail = streaming
      finishReason = reason
      await visit(c)
      await prompt.fill('批处理')
      const response = page.waitForResponse(r => r.url().endsWith('/prompt'))
      await q('#send').click()
      const stream = await response
      if (!stream.ok()) throw Error('Prompt failed ' + stream.status())
      if (!streaming) await stream.finished()
      await delay(200)
      return c
    }
    async function settle() {
      release()
      release = null
      waitForTail = false
      await delay(420)
    }
    async function resume(id, next) {
      content = next
      finishReason = 'stop'
      const wait = page.waitForResponse(r => r.url().endsWith('/resume'))
      await q('#' + id).click()
      const r = await wait
      if (!r.ok()) throw Error('Resume failed ' + r.status())
      await r.finished()
      await delay(400)
    }

    const off = await go(box(), { enableUi: false })
    const offCards = await card.count()
    if (offCards) {
      await range.press('ArrowRight')
      await delay(400)
    }
    const offState = (await snap(off)).uiState || {}
    check('关闭时不挂载控件，不写入交互状态', !offCards && !Object.keys(offState).length, { offCards, offState })

    const live = await go(box(), { streaming: true })
    await Promise.all([saved(), range.press('ArrowRight')])
    await settle()
    const focused = await range.evaluate(x => x === document.activeElement)
    check('同一条 SSE 流保留用户选择和焦点', focused && await range.inputValue() === '9', { focused, value: await range.inputValue() })
    await visit(live)
    await range.waitFor()
    check('已确认保存的选择在重新打开后还原', await range.inputValue() === '9', await range.inputValue())
    await range.press('ArrowRight')
    const expected = await range.inputValue()
    await Promise.all([saved(), page.reload()])
    await range.waitFor()
    check('最后一次改变后立刻刷新', await range.inputValue() === expected, { expected, actual: await range.inputValue() })

    const original = '保留我手写的说明'
    await prompt.fill(original)
    const before = calls
    await q('.xg-btn').first().click()
    const after = await prompt.inputValue()
    check('非空草稿需确认替换或保留原文', after.includes(original), { original, after })
    check('填入草稿不会自动向模型发送', calls === before, { before, after: calls })

    const undo = q('#toast').getByRole('button', { name: '撤销' })
    await undo.click()
    const restored = await prompt.inputValue()
    await q('.xg-btn').first().click()
    await prompt.press('End')
    await prompt.pressSequentially('X')
    await undo.click()
    check('撤销保留原稿，后续编辑不丢失', restored === original && (await prompt.inputValue()).endsWith('X') && calls === before, { restored })

    const reconnect = await go(box(), { streaming: true })
    await visit(reconnect)
    await note.fill('写到一半')
    const old = await note.elementHandle()
    await page.waitForResponse(r => r.url() === base + '/sessions/' + reconnect.id && r.ok())
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))
    const retained = await old.evaluate(n => n.isConnected && n === document.activeElement)
    check('刷新后轮询保留输入焦点', retained, { retained, value: await note.inputValue() })
    await settle()
    await delay(1500)
    const tab2 = await browser.newPage()
    await visit(reconnect, tab2)
    await tab2.locator('.xg-input').waitFor({ timeout: 6000 })
    await Promise.all([saved(), range.press('ArrowRight')])
    const getPlan = async () => (await snap(reconnect)).uiState['1:1:1:plan']
    const first = await getPlan()
    await Promise.all([saved(tab2), tab2.locator('.xg-input').fill('另一页备注')])
    const second = await getPlan()
    check('两个标签页编辑不同字段均保留', first?.size === 9 && second?.size === 9 && second?.note === '另一页备注', { first, second })
    await tab2.close()

    for (const choice of ['resume', 'regenerate']) {
      const c = await go(box() + '未完', { reason: 'length' })
      await q('#resume').waitFor()
      await Promise.all([saved(), range.press('ArrowRight')])
      const scope = await card.getAttribute('data-ui-scope')
      await resume(choice, choice === 'resume' ? '后续正文' : box() + '重新回答')
      await visit(c)
      await range.waitFor()
      const scopeAfter = await card.getAttribute('data-ui-scope')
      const value = await range.inputValue()
      const success = choice === 'resume' ? scope === scopeAfter && value === '9' : scope !== scopeAfter && value === '8'
      check(choice === 'resume' ? '继续生成保留原回答状态' : '重新生成隔离原回答状态', success, { scope, scopeAfter, value })
    }

    const truncated = await go(box().slice(0, -4), { reason: 'length' })
    await resume('resume', fence + '\n后续正文')
    const pending = await q('.xg-ui-pending').count()
    check('截断后继续完成，已结束的卡片不能永久等待', pending === 0, { status: (await snap(truncated)).run.status, pending })

    const bad = await go('开头\n' + box([{ type: 'select', id: 'choice', options: [null, 'ok'] }]) + '后续正文')
    await visit(bad)
    await delay(400)
    const visible = await q('#messages').innerText()
    const notice = await q('#notice').innerText()
    check('格式不合规的选项不影响后续正文及会话重开', visible.includes('后续正文') && !notice.includes('同步失败') && errors.length === 0, { visible, notice, errors })

    await page.setViewportSize({ width: 390, height: 844 })
    await go(box([
      { ...slider, min: 1, max: 10, value: 25 }, metric, btn,
      { type: 'line_chart', series: [
        { name: '甲', data: [{ label: '一月', value: 10 }, { label: '二月', value: 12 }, { label: '三月', value: '$size' }] },
        { name: '乙', data: [{ label: '一月', value: 5 }, { label: '二月', value: 8 }] }
      ] },
      { ...btn, label: '按当前选定的每批处理数量以及灰度回滚策略填入下一步执行指令' }
    ]))
    await card.waitFor()
    const actual = await range.inputValue()
    const shown = await q('.xg-slider-val').textContent()
    const metricValue = await q('.xg-metric-value').textContent()
    check('滑块原生值与显示和计算一致', actual === shown && actual === metricValue, { actual, shown, metricValue })
    const dots = await q('.xg-line-dot').evaluateAll(nodes => nodes.map(n => [n.textContent, n.getAttribute('cx')]))
    check('同一月份的数据点横坐标一致', dots[1]?.[1] === dots[4]?.[1], dots)
    const overflow = await q('.xg-btn').last().evaluate(x => x.scrollWidth - x.clientWidth)
    check('移动端长按钮文字在可视区域内', overflow <= 1, { overflow })
    await page.goto('about:blank')

    // Damage only a synthetic UI sidecar in our disposable test session.
    const source = path.resolve(live.session_file)
    if (path.dirname(source) !== data || !source.endsWith('.jsonl')) throw Error('Unexpected fixture path')
    const sidecar = source.slice(0, -6) + '.ui.json'
    if (!fs.existsSync(sidecar)) throw Error('No persisted state for test session')
    await stop()
    fs.writeFileSync(sidecar, '{')
    await start()
    const r = await fetch(base + '/sessions/' + live.id)
    check('损坏的界面偏好不能阻止读取会话', r.ok, { status: r.status })
    await visit(live)
    await range.waitFor()
    await q('#uiMode').click()
    await page.getByRole('button', { name: '备份并重置交互状态' }).click()
    await q('dialog').waitFor({ state: 'hidden' })
    await Promise.all([saved(), range.press('ArrowRight')])
    const recovered = await snap(live)
    const backup = fs.readdirSync(data).find(f => f.endsWith('.bak'))
    const backedUp = !!backup && fs.readFileSync(path.join(data, backup), 'utf8') === '{'
    check('备份损坏文件，重置后可以保存新调整', backedUp && !recovered.uiStateUnavailable && recovered.uiState['1:1:1:plan']?.size === 9, { backedUp })
    if (errors.length) throw Error(errors.join('\n'))
    console.log('Checks:', results.length, 'Passed:', results.filter(t => t.ok).length, 'Failed:', results.filter(t => !t.ok).length)
    if (results.some(t => !t.ok)) process.exitCode = 1
  } finally {
    release?.()
    await browser?.close()
    await stop()
    mock.closeAllConnections()
    mock.close()
    if (path.dirname(root) === tmp && path.basename(root).startsWith('xgbot-ui-review-') && fs.realpathSync(root) === root) {
      fs.rmSync(root, { recursive: true, force: true, maxRetries: 3 })
    }
  }
}
main().catch(err => { console.error(err); process.exitCode = 2 })
