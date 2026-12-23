import test from 'node:test'
import assert from 'node:assert/strict'
import {
  hasOpenBlocks,
  sanitizeChoices,
  formatChoicesDraft,
  createOpenBlocksAdapter,
  DEFAULT_WORKER_URL,
} from './openblocks_adapter.mjs'

function makeFakeDoc() {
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
      ownerDocument: null,
    }
    node.ownerDocument = doc
    return node
  }
  const doc = { createElement: mk }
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
