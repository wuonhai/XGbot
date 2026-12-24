import test from 'node:test'
import assert from 'node:assert/strict'
import {
  hasOpenBlocks,
  sanitizeChoices,
  extractControlLabels,
  formatChoicesDraft,
  createOpenBlocksAdapter,
  DEFAULT_WORKER_URL,
  OPENBLOCKS_PALETTE,
  OPENBLOCKS_DARK_PALETTE,
  OPENBLOCKS_TABLE_FIX_CSS,
  isNumericCellText,
  alignOpenBlocksTables,
} from './openblocks_adapter.mjs'

function makeFakeDoc(theme = 'light') {
  const mk = (tag = 'div') => {
    const node = {
      tagName: tag.toUpperCase(),
      className: '',
      dataset: {},
      hidden: false,
      textContent: '',
      children: [],
      onclick: null,
      append(...items) {
        for (const it of items) this.children.push(it)
      },
      replaceChildren(...items) {
        this.children = [...items]
      },
      querySelectorAll() { return [] },
      ownerDocument: null,
    }
    node.ownerDocument = doc
    return node
  }
  const doc = {
    createElement: mk,
    documentElement: { dataset: { theme } },
  }
  return { doc, container: mk('div') }
}

test('hasOpenBlocks detects openblocks fences and ignores ordinary jsx/tsx/markdown', () => {
  assert.equal(hasOpenBlocks('Plain markdown with `openblocks` inline mention'), false)
  assert.equal(hasOpenBlocks('```jsx\nconst [n, setN] = useState(1)\nreturn <div>{n}</div>\n```'), false)
  assert.equal(hasOpenBlocks('```openblocks\n// @openblocks\nreturn <Text>Hi</Text>\n```'), true)
  assert.equal(hasOpenBlocks('Intro\n\n```openblocks\nconst [n] = useValue("x", 1)', true), true)
  assert.equal(hasOpenBlocks('Intro\n\n```openblo', true), false)
})

test('sanitizeChoices filters untrusted snapshots to finite numbers and booleans without prototype keys', () => {
  const polluted = JSON.parse('{"__proto__":1,"constructor":true,"ok":42,"flag":false,"str":"evil","nan":null,"arr":[1]}')
  const clean = sanitizeChoices(polluted)
  assert.equal(Object.getPrototypeOf(clean), null)
  assert.deepEqual({ ...clean }, { ok: 42, flag: false })
  assert.equal(formatChoicesDraft(clean), '请基于我调整后的参数继续：ok=42，flag=否')
})

test('createOpenBlocksAdapter persists user changes without writing initial defaults, isolates scopes, and fills draft on click', () => {
  const { container } = makeFakeDoc()
  const mountedCalls = []
  const disposed = []
  let activeCallbacks = null

  const fakeOpenBlocks = {
    mount(root, opts) {
      mountedCalls.push({ root, opts })
      activeCallbacks = opts
      const updates = []
      return {
        update(text, uopts) {
          updates.push({ text, uopts })
        },
        dispose() {
          disposed.push(opts.messageId)
        },
      }
    },
  }

  const saved = new Map([['1:1:1:openblocks', { guests: 7 }]])
  const writes = []
  const store = {
    get(scope) { return saved.get(scope) || {} },
    set(scope, k, v) {
      writes.push({ scope, k, v })
      const cur = saved.get(scope) || {}
      cur[k] = v
      saved.set(scope, cur)
    },
  }
  const drafts = []
  const adapter = createOpenBlocksAdapter(container, {
    openblocks: fakeOpenBlocks,
    store,
    renderMarkdown: text => ({ text }),
    onDraft: text => drafts.push(text),
  })

  // Initial mount restores saved choices and uses same-origin packaged workerURL.
  adapter.update('```openblocks\nreturn <Text>a</Text>\n```', '1:1:1', true)
  assert.equal(mountedCalls.length, 1)
  assert.equal(mountedCalls[0].opts.workerURL, DEFAULT_WORKER_URL)
  assert.deepEqual(mountedCalls[0].opts.initialState, { guests: 7 })

  // First appearance of default key "promo" must NOT trigger a store write.
  activeCallbacks.onState({ guests: 7, promo: false })
  assert.equal(writes.length, 0)

  // User interaction changing "guests" and "promo" persists only changed keys.
  activeCallbacks.onState({ guests: 9, promo: true })
  assert.deepEqual(writes, [
    { scope: '1:1:1:openblocks', k: 'guests', v: 9 },
    { scope: '1:1:1:openblocks', k: 'promo', v: true },
  ])

  // Host-owned trusted draft button fills composer draft without auto-sending.
  const actionsBar = container.children[1]
  assert.equal(actionsBar.hidden, false)
  const draftBtn = actionsBar.children[1]
  draftBtn.onclick()
  assert.deepEqual(drafts, ['请基于我调整后的参数继续：guests=9，promo=是'])

  // Regenerating to attempt 2 disposes previous session and starts fresh isolated scope.
  adapter.update('```openblocks\nreturn <Text>b</Text>\n```', '1:1:2', false)
  assert.deepEqual(disposed, ['1:1:1'])
  assert.equal(mountedCalls.length, 2)
  assert.deepEqual(mountedCalls[1].opts.initialState, {})

  adapter.destroy()
  assert.deepEqual(disposed, ['1:1:1', '1:1:2'])
})

test('extractControlLabels maps useValue keys to human-readable Chinese labels and units', () => {
  const src = `\`\`\`openblocks
// @openblocks
const [gross, setGross] = useValue("gross", 3200)
const [rate, setRate] = useValue("rate", 6)
const [vip, setVip] = useValue("vip", false)
return <Stack>
  <Slider label="在途毛额" min={500} max={10000} value={gross} unit="元" onChange={setGross} />
  <Slider label="平台抽佣率" min={0} max={15} value={rate} unit="%" onChange={setRate} />
  <Switch label="启用会员折扣" checked={vip} onChange={setVip} />
</Stack>
\`\`\``
  const labels = extractControlLabels(src)
  assert.deepEqual(labels.gross, { label: '在途毛额', unit: '元' })
  assert.deepEqual(labels.rate, { label: '平台抽佣率', unit: '%' })
  assert.deepEqual(labels.vip, { label: '启用会员折扣', unit: '' })
  assert.equal(
    formatChoicesDraft({ gross: 5000, rate: 8, vip: true }, labels),
    '请基于我调整后的参数继续：在途毛额=5000元，平台抽佣率=8%，启用会员折扣=是',
  )
})

test('createOpenBlocksAdapter follows dark theme dynamically and exposes explicit follow-up action', () => {
  const { container } = makeFakeDoc('dark')
  const appearances = []
  let activeCallbacks = null
  let mountedOpts = null
  const fakeOpenBlocks = {
    mount(root, opts) {
      mountedOpts = opts
      activeCallbacks = opts
      return {
        update() {},
        appearance(next) { appearances.push(next) },
        dispose() {},
      }
    },
  }
  const asked = []
  const mdCalls = []
  const adapter = createOpenBlocksAdapter(container, {
    openblocks: fakeOpenBlocks,
    renderMarkdown: (mdText, streaming) => { mdCalls.push({ mdText, streaming }); return { mdText } },
    onDraft: () => {},
    onAsk: text => asked.push(text),
  })
  const src = '```openblocks\nconst [rate, setRate] = useValue("rate", 6)\nreturn <Slider label="税率" unit="%" value={rate} onChange={setRate} />\n```'
  adapter.update(src, '1:1:1', false)
  assert.equal(mountedOpts.theme, 'dark')
  assert.deepEqual(mountedOpts.palette, OPENBLOCKS_DARK_PALETTE)

  // Live theme switch updates OpenBlocks frame appearance without remounting!
  adapter.setTheme('light')
  assert.equal(appearances.length, 1)
  assert.equal(appearances[0].theme, 'light')
  assert.deepEqual(appearances[0].palette, OPENBLOCKS_PALETTE)

  // Markdown callback forwards streaming flag so document cards & quickReplies render when complete.
  const fakeTarget = { replaceChildren() {} }
  mountedOpts.renderMarkdown(fakeTarget, '# doc', false)
  assert.deepEqual(mdCalls, [{ mdText: '# doc', streaming: false }])

  // Explicit user click on follow-up button calls onAsk with semantic Chinese label (never auto-sends on state change).
  activeCallbacks.onState({ rate: 6 })
  activeCallbacks.onState({ rate: 3 })
  assert.equal(asked.length, 0)
  const actionsBar = container.children[1]
  const askBtn = actionsBar.children[2]
  assert.ok(askBtn, 'expected explicit follow-up button in actionsBar')
  askBtn.onclick()
  assert.deepEqual(asked, ['请基于我调整后的参数继续：税率=3%'])
  adapter.destroy()
})

test('alignOpenBlocksTables injects start-aligned th CSS and marks numeric columns consistently', () => {
  assert.equal(isNumericCellText('365200'), true)
  assert.equal(isNumericCellText('21,681.83'), true)
  assert.equal(isNumericCellText('¥6,984.50'), true)
  assert.equal(isNumericCellText('非在途'), false)
  assert.equal(isNumericCellText('招行基本户'), false)

  const makeCell = text => {
    const attrs = new Map()
    return {
      textContent: text,
      attrs,
      setAttribute(k, v) { attrs.set(k, v) },
      removeAttribute(k) { attrs.delete(k) },
    }
  }
  const ths = [makeCell('账户'), makeCell('类别'), makeCell('账面余额（元）')]
  const rows = [
    { children: [makeCell('招行基本户'), makeCell('非在途'), makeCell('365200')] },
    { children: [makeCell('工行一般户'), makeCell('非在途'), makeCell('148500.5')] },
  ]
  const injectedStyles = []
  const fakeTable = {
    querySelectorAll(sel) {
      if (sel.includes('th')) return ths
      if (sel.includes('tbody tr')) return rows
      return []
    },
  }
  const fakeDoc = {
    head: {
      querySelector: () => (injectedStyles.length ? injectedStyles[0] : null),
      appendChild: el => injectedStyles.push(el),
    },
    body: {
      querySelectorAll: sel => (sel === 'table' ? [fakeTable] : []),
    },
    createElement: () => ({ setAttribute() {}, textContent: '' }),
  }

  alignOpenBlocksTables(fakeDoc)
  assert.equal(injectedStyles.length, 1)
  assert.equal(injectedStyles[0].textContent, OPENBLOCKS_TABLE_FIX_CSS)
  assert.equal(ths[0].attrs.get('data-num'), undefined)
  assert.equal(ths[1].attrs.get('data-num'), undefined)
  assert.equal(ths[2].attrs.get('data-num'), '1')
  assert.equal(rows[0].children[2].attrs.get('data-num'), '1')
  assert.equal(rows[1].children[2].attrs.get('data-num'), '1')
})
