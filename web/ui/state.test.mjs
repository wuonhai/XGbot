import test from 'node:test'
import assert from 'node:assert/strict'
import { UIStateStore, createSyncedStore, scopeKeyOf } from './state.mjs'

function installMockDom() {
  const prevDoc = globalThis.document
  let activeElement = null
  class MockClassList {
    constructor(node) { this.node = node; this.set = new Set() }
    add(...names) { names.filter(Boolean).forEach(n => this.set.add(n)); this.sync() }
    remove(...names) { names.forEach(n => this.set.delete(n)); this.sync() }
    toggle(name, force) {
      const on = force === undefined ? !this.set.has(name) : Boolean(force)
      if (on) this.set.add(name); else this.set.delete(name)
      this.sync()
      return on
    }
    contains(name) { return this.set.has(name) }
    sync() { this.node._className = [...this.set].join(' ') }
  }
  class MockNode {
    constructor(nodeType, tagName = '') {
      this.nodeType = nodeType
      this.tagName = tagName.toUpperCase()
      this.localName = tagName.toLowerCase()
      this.childNodes = []
      this.parentNode = null
      this.attributes = new Map()
      this.dataset = {}
      this.style = {}
      this.listeners = new Map()
      this._className = ''
      this.classList = new MockClassList(this)
      this._value = ''
      this.checked = false
      this.disabled = false
      this.hidden = false
      this.open = false
    }
    get className() { return this._className }
    set className(v) {
      this._className = String(v || '')
      this.classList.set = new Set(this._className.split(/\s+/).filter(Boolean))
    }
    get value() { return this._value }
    set value(v) { this._value = String(v ?? '') }
    get children() { return this.childNodes.filter(c => c.nodeType === 1) }
    get firstChild() { return this.childNodes[0] || null }
    get textContent() {
      if (this.nodeType === 3) return this._text
      return this.childNodes.map(c => c.textContent).join('')
    }
    set textContent(v) {
      if (this.nodeType === 3) { this._text = String(v ?? ''); return }
      this.childNodes.forEach(c => { c.parentNode = null })
      this.childNodes = []
      const s = String(v ?? '')
      if (s) this.appendChild(doc.createTextNode(s))
    }
    setAttribute(k, v) { this.attributes.set(k, String(v)) }
    getAttribute(k) { return this.attributes.has(k) ? this.attributes.get(k) : null }
    removeAttribute(k) { this.attributes.delete(k) }
    appendChild(child) {
      if (child.nodeType === 11) {
        for (const c of [...child.childNodes]) this.appendChild(c)
        return child
      }
      if (child.parentNode) child.remove()
      child.parentNode = this
      this.childNodes.push(child)
      return child
    }
    insertBefore(child, ref) {
      if (!ref) return this.appendChild(child)
      if (child.nodeType === 11) {
        for (const c of [...child.childNodes]) this.insertBefore(c, ref)
        return child
      }
      if (child.parentNode) child.remove()
      const idx = this.childNodes.indexOf(ref)
      if (idx < 0) return this.appendChild(child)
      child.parentNode = this
      this.childNodes.splice(idx, 0, child)
      return child
    }
    append(...items) {
      for (const item of items) {
        if (item == null || item === false) continue
        this.appendChild(typeof item === 'object' ? item : doc.createTextNode(String(item)))
      }
    }
    prepend(...items) {
      const first = this.firstChild
      for (const item of items) {
        if (item == null || item === false) continue
        this.insertBefore(typeof item === 'object' ? item : doc.createTextNode(String(item)), first)
      }
    }
    replaceChildren(...items) {
      for (const c of [...this.childNodes]) c.remove()
      this.append(...items)
    }
    remove() {
      if (activeElement === this) activeElement = null
      if (!this.parentNode) return
      const i = this.parentNode.childNodes.indexOf(this)
      if (i >= 0) this.parentNode.childNodes.splice(i, 1)
      this.parentNode = null
    }
    focus() { activeElement = this }
    findAll(pred) {
      const out = []
      const walk = n => {
        if (pred(n)) out.push(n)
        for (const c of n.childNodes) walk(c)
      }
      walk(this)
      return out
    }
  }
  const doc = {
    body: null,
    get activeElement() { return activeElement },
    createElement: tag => new MockNode(1, tag),
    createElementNS: (_ns, tag) => new MockNode(1, tag),
    createTextNode: text => { const n = new MockNode(3); n._text = String(text ?? ''); return n },
    createDocumentFragment: () => new MockNode(11),
  }
  doc.body = doc.createElement('body')
  globalThis.document = doc
  return { doc, restore() { globalThis.document = prevDoc } }
}

test('state store isolates attempts, honors persisted overrides over defaults, and blocks prototype pollution', () => {
  const saved = []
  const store = new UIStateStore({
    initial: { '1:1:1:openblocks': { batchSize: 13 } },
    onPersist(key, val) { saved.push([key, val]) },
  })
  const k1 = scopeKeyOf({ turn: 1, step: 1, attempt: 1 }, 'openblocks')
  const k2 = scopeKeyOf({ turn: 1, step: 1, attempt: 2 }, 'openblocks')
  assert.equal(k1, '1:1:1:openblocks')
  assert.equal(k2, '1:1:2:openblocks')

  const s1 = store.ensure(k1, { batchSize: 8 })
  assert.equal(s1.batchSize, 13)
  const s2 = store.ensure(k2, { batchSize: 8 })
  assert.equal(s2.batchSize, 8)

  store.set(k2, 'batchSize', 11)
  assert.equal(store.get(k1).batchSize, 13)
  assert.equal(store.get(k2).batchSize, 11)
  assert.equal(saved.at(-1)[0], k2)
  assert.equal(saved.at(-1)[1].batchSize, 11)

  store.set(k1, '__proto__', { hacked: true })
  assert.equal(Object.prototype.hacked, undefined)
})

test('save status follows acknowledgments, retaining unrelated edits when one field conflicts', async () => {
  const key = '1:1:1:openblocks'
  const changes = [], errors = [], statuses = []
  const store = createSyncedStore('abc', { [key]: { size: 8 } }, {
    onPending: pending => statuses.push(pending),
    onError: err => errors.push(err.status),
    save: async patch => {
      changes.push(structuredClone(patch))
      if (changes.length === 1) throw Object.assign(Error('conflict'), { status: 409 })
      return { [key]: { size: 13, ...patch.state } }
    },
  })
  store.reload = async () => ({ [key]: { size: 13 } })
  store.ensure(key, { size: 8, note: '' })
  store.patch(key, { size: 10, note: 'keep me' })
  assert.equal(statuses.at(-1), true)
  await store.flush()
  assert.deepEqual(errors, [409])
  assert.deepEqual(changes[1], { scopeKey: key, expected: {}, state: { note: 'keep me' } })
  assert.deepEqual(store.get(key), { size: 13, note: 'keep me' })
  assert.equal(statuses.at(-1), false)
  store.dispose()
})

test('a session poll started before a write cannot roll back its acknowledgment', async () => {
  const key = '1:1:1:openblocks'
  const store = createSyncedStore('abc', {}, {
    save: async patch => ({ [key]: patch.state }),
    onError: assert.fail,
  })
  store.ensure(key, { size: 8 })
  const before = store.revision
  store.set(key, 'size', 9)
  await store.flush()
  store.sync({}, before)
  assert.equal(store.get(key).size, 9)
  store.sync({ [key]: { size: 10 } }, store.revision)
  assert.equal(store.get(key).size, 10)
  store.dispose()
})

test('no-op edits and edits reverted before debounce flush do not queue empty PUTs or mark pending', async () => {
  const key = '1:1:1:openblocks'
  const storeData = new Map()
  const cache = {
    getItem: k => storeData.get(k) ?? null,
    setItem: (k, v) => storeData.set(k, v),
    removeItem: k => storeData.delete(k),
  }
  const sent = []
  const store = createSyncedStore('noop', { [key]: { size: 8 } }, {
    cache,
    save: async p => { sent.push(structuredClone(p)); return { [key]: { size: 8, ...p.state } } },
    onError: assert.fail,
  })
  store.ensure(key, { size: 8, mode: 'fast' })
  store.constrain(key, 'size', v => Math.max(1, Math.min(10, Number(v) || 1)))

  store.set(key, 'mode', 'fast')
  store.set(key, 'size', 8)
  assert.equal(store.pending, false)
  assert.equal(storeData.size, 0)

  store.set(key, 'size', 10)
  assert.equal(store.pending, true)
  store.set(key, 'size', 8)
  assert.equal(store.pending, false)
  assert.equal(storeData.size, 0)

  await store.flush()
  assert.equal(sent.length, 0)
  store.dispose()
})

test('markdown renders tables, blockquotes, hr, inline styles, nested lists, and fenced code safely', async t => {
  const env = installMockDom()
  t.after(env.restore)
  const { markdown } = await import('../view.mjs')
  const sample = [
    '# 主标题',
    '',
    '## 方案对比',
    '',
    '含 *斜体*、~~删除线~~、__粗体__、snake_case_id 和 [安全链接](https://example.com) 与 [危险](javascript:alert(1))。',
    '',
    '| 方案 | 延迟 | 成本 |',
    '| :--- | :---: | ---: |',
    '| A | 12ms | 低 |',
    '| B | 30ms | 中 |',
    '',
    '> 注意先备份数据',
    '> 第二行引用',
    '',
    '1. 第一步',
    '   - 子项 a',
    '   - 子项 b',
    '2. 第二步',
    '3. 第三步',
    '',
    '---',
    '',
    '````rust',
    'fn demo() { println!("```ok```"); }',
    '````',
  ].join('\n')

  const frag = markdown(sample)
  env.doc.body.appendChild(frag)
  assert.equal(env.doc.body.findAll(n => n.localName === 'h2').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'h3').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'em').map(n => n.textContent).join(','), '斜体')
  assert.equal(env.doc.body.findAll(n => n.localName === 'del').map(n => n.textContent).join(','), '删除线')
  assert.equal(env.doc.body.findAll(n => n.localName === 'strong').map(n => n.textContent).join(','), '粗体')
  const links = env.doc.body.findAll(n => n.localName === 'a')
  assert.equal(links.length, 1)
  assert.equal(links[0].href, 'https://example.com')
  assert.equal(env.doc.body.findAll(n => n.localName === 'table').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'th').length, 3)
  assert.equal(env.doc.body.findAll(n => n.localName === 'td').length, 6)
  assert.equal(env.doc.body.findAll(n => n.localName === 'blockquote').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'hr').length, 1)
  const ols = env.doc.body.findAll(n => n.localName === 'ol')
  assert.equal(ols.length, 1)
  assert.equal(ols[0].children.filter(c => c.localName === 'li').length, 3)
  assert.match(env.doc.body.findAll(n => n.localName === 'pre')[0]?.textContent || '', /```ok```/)
})

test('formatError unwraps raw provider JSON errors and dismissToast clears active toast cleanly', async t => {
  const env = installMockDom()
  t.after(env.restore)
  const toastEl = env.doc.createElement('div')
  toastEl.id = 'toast'
  toastEl.hidden = true
  env.doc.body.appendChild(toastEl)
  env.doc.querySelector = sel => (sel === '#toast' ? toastEl : null)

  const { formatError, toast, dismissToast } = await import('../view.mjs')
  assert.equal(
    formatError('401: {"error":{"message":"invalid api key (mock)","type":"auth"}}'),
    'HTTP 401（密钥无效或未配置） · invalid api key (mock)',
  )
  assert.equal(formatError('网络连接失败'), '网络连接失败')

  toast('已填入草稿', () => {})
  assert.equal(toastEl.hidden, false)
  dismissToast()
  assert.equal(toastEl.hidden, true)
  assert.equal(toastEl.childNodes.length, 0)
})

test('markdown hides CSV export on explanatory prose tables, shows it on financial data tables, and strips markdown syntax', async t => {
  const env = installMockDom()
  t.after(env.restore)
  const { markdown, isExportableDataTable, stripMarkdownInline } = await import('../view.mjs')

  // 1. Markdown syntax is stripped cleanly for CSV export.
  assert.equal(
    stripMarkdownInline('本地 `data/sample.db` 为 **0 条**，见 [来源](https://example.com)'),
    '本地 data/sample.db 为 0 条，见 来源',
  )

  // 2. Explanatory prose comparison table (like "来源 / 有什么 / 没有什么") must NOT show CSV export.
  const proseHeaders = ['来源', '有什么', '没有什么']
  const proseRows = [
    ['规格书 2.2（文档，2026-12-16 版）', '汇总一行：“付款归属不完整 59 笔 / 出纳补交易方”', '逐笔流水、金额、缺失项'],
    ['本地 `data/sample.db`', '8 条种子流水、15 个账户', '`payment_allocations` 为 **0 条**，没有清单'],
    ['正式账套（工作台）', '59 笔的原始记录与“待补归属”筛选', '我这边没有只读接口，读不到'],
  ]
  assert.equal(isExportableDataTable(proseHeaders, proseRows), false)

  // 3. Real financial data table MUST be exportable.
  const dataHeaders = ['账户', '类别', '账面余额（元）']
  const dataRows = [
    ['招行基本户', '非在途', '365200'],
    ['工行一般户', '非在途', '148500'],
    ['美团在途', '在途', '8964.4'],
  ]
  assert.equal(isExportableDataTable(dataHeaders, dataRows), true)

  // 4. Rendered DOM omits .md-table-bar for prose table and includes it for numeric table.
  const mdBoth = [
    '| 来源 | 有什么 | 没有什么 |',
    '| --- | --- | --- |',
    '| 规格书 2.2（文档） | 汇总一行：“付款归属不完整 59 笔” | 逐笔流水、金额、缺失项 |',
    '| 本地 `data/sample.db` | 8 条种子流水、15 个账户 | `payment_allocations` 为 **0 条** |',
    '| 正式账套 | 59 笔原始记录与筛选 | 我这边没有只读接口，读不到 |',
    '',
    '| 渠道 | 金额（元） |',
    '| --- | --- |',
    '| POS堂食扫码收银 | 14826 |',
    '| 美团外卖与团购核销 | 6984.5 |',
  ].join('\n')
  env.doc.body.appendChild(markdown(mdBoth))
  const wraps = env.doc.body.findAll(n => n.className === 'md-table-wrap')
  assert.equal(wraps.length, 2)
  assert.equal(wraps[0].findAll(n => n.className === 'md-table-bar').length, 0)
  assert.equal(wraps[1].findAll(n => n.className === 'md-table-bar').length, 1)
  // Auto right-aligned numeric column header & cells on financial table.
  const finThs = wraps[1].findAll(n => n.localName === 'th')
  assert.equal(finThs[1].style.textAlign, 'right')
})
