import test from 'node:test'
import assert from 'node:assert/strict'
import { parseAnswerSegments } from './parser.mjs'
import { evalExpr, interpolateText } from './eval.mjs'
import { UIStateStore, scopeKeyOf } from './state.mjs'
import { runUiAction } from './actions.mjs'
import { createDefaultRegistry } from './registry.mjs'
import { createRichBodyRenderer } from './renderer.mjs'

// Minimal zero-dependency DOM shim so Node tests execute the real renderer & components.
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
    get nextSibling() {
      if (!this.parentNode) return null
      const i = this.parentNode.childNodes.indexOf(this)
      return i >= 0 ? this.parentNode.childNodes[i + 1] || null : null
    }
    get isConnected() {
      let cur = this
      while (cur) { if (cur === doc.body) return true; cur = cur.parentNode }
      return false
    }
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
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, [])
      this.listeners.get(type).push(fn)
    }
    dispatch(type, extra = {}) {
      const ev = { type, target: this, preventDefault() {}, stopPropagation() {}, ...extra }
      if (typeof this['on' + type] === 'function') this['on' + type](ev)
      for (const fn of this.listeners.get(type) || []) fn(ev)
    }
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
  return {
    doc,
    restore() { globalThis.document = prevDoc },
  }
}

test('parser handles streaming pending fence, completed xg-ui, normal code blocks and malformed fallback', () => {
  // 1. Plain markdown with normal code block stays pure markdown
  const plain = '说明文字\n```rust\nfn main() {}\n```\n结束'
  const s1 = parseAnswerSegments(plain)
  assert.equal(s1.length, 1)
  assert.equal(s1[0].kind, 'markdown')
  assert.equal(s1[0].text, plain)

  // 2. Unclosed xg-ui fence while streaming yields ui_pending (not active yet)
  const streaming = '先选批次：\n```xg-ui\n{"version":1,"id":"plan","children":[{"type":"slider"'
  const s2 = parseAnswerSegments(streaming)
  assert.deepEqual(s2.map(s => s.kind), ['markdown', 'ui_pending'])

  // 3. Completed xg-ui + trailing streaming markdown keeps stable ui key
  const complete = '先选批次：\n```xg-ui\n{"version":1,"id":"plan","children":[{"type":"slider","id":"size","min":4,"max":16,"value":8}]}\n```\n后续说明持续输出...'
  const s3 = parseAnswerSegments(complete)
  assert.deepEqual(s3.map(s => s.kind), ['markdown', 'ui', 'markdown'])
  assert.equal(s3[1].key, 'ui:plan')
  assert.equal(s3[1].spec.id, 'plan')

  // 4. Malformed JSON / wrong version degrades cleanly to ui_fallback
  const badJson = '```xg-ui\n{not valid json\n```'
  assert.equal(parseAnswerSegments(badJson)[0].kind, 'ui_fallback')
  const badVer = '```xg-ui\n{"version":99,"id":"x","children":[]}\n```'
  assert.equal(parseAnswerSegments(badVer)[0].kind, 'ui_fallback')
})

test('restricted expression evaluator computes allowlisted ops and blocks prototype pollution', () => {
  const state = { batchSize: 8, price: 19.5, items: [{ ok: true, n: 10 }, { ok: false, n: 20 }, { ok: true, n: 30 }] }
  assert.equal(evalExpr({ op: 'ceilDiv', args: [48, '$batchSize'] }, state), 6)
  assert.equal(evalExpr({ op: 'ceilDiv', args: [48, 0] }, state), 0)
  assert.equal(evalExpr({ op: 'mul', args: ['$batchSize', '$price'] }, state), 156)
  assert.equal(evalExpr({ op: 'if', args: [{ op: 'gt', args: ['$batchSize', 10] }, '大批次', '小批次'] }, state), '小批次')
  assert.equal(evalExpr({ op: 'countWhere', args: ['$items', 'ok', true] }, state), 2)
  assert.equal(evalExpr({ op: 'sum', args: [{ op: 'pluck', args: ['$items', 'n'] }] }, state), 60)
  assert.equal(interpolateText('每批 {{batchSize}} 份，共 {{batches}} 批', { batchSize: 13, batches: 4 }), '每批 13 份，共 4 批')

  // Security: forbidden prototype properties and unknown ops fail safely
  assert.equal(evalExpr('$__proto__', state), undefined)
  assert.equal(evalExpr('$constructor', state), undefined)
  assert.equal(evalExpr({ op: 'eval', args: ['process.exit(1)'] }, state), null)
  assert.equal(evalExpr({ op: 'Function', args: ['return 1'] }, state), null)
})

test('state store isolates attempts, honors persisted overrides over defaults, and emits persist callbacks', () => {
  const saved = []
  const store = new UIStateStore({
    initial: { '1:1:1:plan': { batchSize: 13 } },
    onPersist(key, val) { saved.push([key, val]) },
  })
  const k1 = scopeKeyOf({ turn: 1, step: 1, attempt: 1 }, 'plan')
  const k2 = scopeKeyOf({ turn: 1, step: 1, attempt: 2 }, 'plan')
  assert.equal(k1, '1:1:1:plan')
  assert.equal(k2, '1:1:2:plan')

  // Persisted override (13) wins over default (8) for attempt 1
  const s1 = store.ensure(k1, { batchSize: 8 })
  assert.equal(s1.batchSize, 13)
  // Attempt 2 starts fresh at default (8), never inheriting attempt 1's state
  const s2 = store.ensure(k2, { batchSize: 8 })
  assert.equal(s2.batchSize, 8)

  store.set(k2, 'batchSize', 11)
  assert.equal(store.get(k1).batchSize, 13)
  assert.equal(store.get(k2).batchSize, 11)
  assert.equal(saved.at(-1)[0], k2)
  assert.equal(saved.at(-1)[1].batchSize, 11)

  // Forbidden state key rejected
  store.set(k1, '__proto__', { hacked: true })
  assert.equal(Object.prototype.hacked, undefined)
})

test('safe action dispatcher allows local state and prompt drafts only, rejecting privileged actions', () => {
  const store = new UIStateStore()
  const key = '1:1:1:plan'
  store.ensure(key, { batchSize: 8 })
  const drafts = []
  const host = { onDraft: (text, mode) => drafts.push({ text, mode }) }

  assert.equal(runUiAction({ type: 'set_state', key: 'batchSize', value: 12 }, { store, scopeKey: key, defaults: { batchSize: 8 }, host }).ok, true)
  assert.equal(store.get(key).batchSize, 12)

  const filled = runUiAction(
    { type: 'fill_prompt', template: '请按每批 {{batchSize}} 份处理，共 {{batches}} 批', vars: { batches: { op: 'ceilDiv', args: [48, '$batchSize'] } } },
    { store, scopeKey: key, defaults: { batchSize: 8 }, host },
  )
  assert.equal(filled.ok, true)
  assert.deepEqual(drafts[0], { text: '请按每批 12 份处理，共 4 批', mode: 'fill' })

  assert.equal(runUiAction({ type: 'reset_state' }, { store, scopeKey: key, defaults: { batchSize: 8 }, host }).ok, true)
  assert.equal(store.get(key).batchSize, 8)

  // Privileged/unknown actions are strictly blocked
  for (const evil of [{ type: 'exec_tool', name: 'bash' }, { type: 'approve' }, { type: 'send_prompt', text: 'rm -rf' }]) {
    const res = runUiAction(evil, { store, scopeKey: key, defaults: { batchSize: 8 }, host })
    assert.equal(res.ok, false)
    assert.equal(res.blocked, true)
  }
  assert.equal(drafts.length, 1)
})

test('incremental renderer preserves mounted slider DOM node, value and focus across 60 streaming updates', () => {
  const env = installMockDom()
  try {
    const root = env.doc.createElement('div')
    env.doc.body.appendChild(root)
    const store = new UIStateStore()
    const registry = createDefaultRegistry()
    const drafts = []
    const renderer = createRichBodyRenderer(root, {
      store,
      registry,
      renderMarkdown(text) {
        const p = env.doc.createElement('p')
        p.textContent = text
        return p
      },
      onDraft: (text, mode) => drafts.push({ text, mode }),
    })
    const scope = { turn: 1, step: 1, attempt: 1 }

    // Phase 1: partial xg-ui fence -> pending placeholder, zero inputs mounted
    renderer.update('准备计划：\n```xg-ui\n{"version":1,"id":"report-plan","children":[{"type":"slider"', scope)
    assert.equal(root.findAll(n => n.localName === 'input').length, 0)
    assert.equal(root.findAll(n => n.classList.contains('xg-ui-pending')).length, 1)

    // Phase 2: fence closes -> slider & metric mount
    const uiBlock = '准备计划：\n```xg-ui\n' + JSON.stringify({
      version: 1,
      id: 'report-plan',
      children: [
        { type: 'slider', id: 'batchSize', label: '每批处理数量', min: 4, max: 16, value: 8 },
        { type: 'metric', label: '总批次数', value: { op: 'ceilDiv', args: [48, '$batchSize'] } },
        { type: 'button', label: '按此方案执行', action: { type: 'fill_prompt', template: '按每批 {{batchSize}} 份执行' } },
      ],
    }) + '\n```\n'
    renderer.update(uiBlock, scope)

    const sliderBefore = root.findAll(n => n.localName === 'input')[0]
    assert.ok(sliderBefore, 'slider input must mount once fence closes')
    assert.equal(sliderBefore.value, '8')
    assert.match(root.textContent, /6/)

    // User focuses slider and adjusts value from 8 -> 13 while answer is STILL streaming
    sliderBefore.focus()
    sliderBefore.value = '13'
    sliderBefore.dispatch('input')
    assert.equal(store.get('1:1:1:report-plan').batchSize, 13)
    assert.match(root.textContent, /4/)

    // Phase 3: simulate 60 trailing streaming text updates
    let tail = ''
    for (let i = 1; i <= 60; i++) {
      tail += `第${i}条补充说明。`
      renderer.update(uiBlock + tail, scope)
    }

    const sliderAfter = root.findAll(n => n.localName === 'input')[0]
    assert.equal(sliderAfter, sliderBefore, 'mounted slider DOM node must NEVER be recreated during streaming')
    assert.equal(sliderAfter.value, '13', 'user-adjusted slider value must survive 60 streaming updates')
    assert.equal(env.doc.activeElement, sliderBefore, 'slider focus must survive 60 streaming updates')
    assert.match(root.textContent, /第60条补充说明/)

    // Clicking button generates draft with current state (13) without auto-sending
    const btn = root.findAll(n => n.localName === 'button' && n.textContent.includes('按此方案执行'))[0]
    assert.ok(btn)
    btn.dispatch('click')
    assert.deepEqual(drafts, [{ text: '按每批 13 份执行', mode: 'fill' }])
  } finally {
    env.restore()
  }
})

test('default registry renders all 23 core components safely with alias normalization and unknown fallback', () => {
  const env = installMockDom()
  try {
    const root = env.doc.createElement('div')
    env.doc.body.appendChild(root)
    const store = new UIStateStore()
    const registry = createDefaultRegistry()
    const renderer = createRichBodyRenderer(root, {
      store,
      registry,
      renderMarkdown(text) { const p = env.doc.createElement('p'); p.textContent = text; return p },
      onDraft() {},
    })

    const kitchenSink = '```xg-ui\n' + JSON.stringify({
      version: 1,
      id: 'all-23',
      title: '全量组件测试',
      children: [
        { type: 'Stack', children: [
          { type: 'Row', children: [
            { type: 'Text', content: '标题文字', variant: 'heading' },
            { type: 'Badge', label: '推荐', tone: 'success' },
          ] },
          { type: 'Grid', columns: 2, children: [
            { type: 'Metric', label: '总收入', value: 128000, unit: '元', trend: 'up', delta: '+12%' },
            { type: 'Progress', label: '完成度', value: 75, max: 100, showPercent: true },
          ] },
          { type: 'Divider', label: '数据与交互' },
          { type: 'Slider', id: 's1', label: '滑块', min: 1, max: 10, value: 5 },
          { type: 'Select', id: 'sel1', label: '模式', options: ['快速', '精准'], value: '快速', variant: 'segmented' },
          { type: 'Checkbox', id: 'chk1', label: '严格校验', value: true },
          { type: 'Input', id: 'inp1', label: '备注', value: '初稿' },
          { type: 'Table', columns: [{ key: 'k', label: '项' }, { key: 'v', label: '值' }], rows: [{ k: 'A', v: 10 }, { k: 'B', v: 20 }], sortable: true },
          { type: 'BarChart', title: '柱状图', data: [{ label: 'Q1', value: 30 }, { label: 'Q2', value: 60 }] },
          { type: 'LineChart', title: '折线图', data: [{ label: 'Mon', value: 10 }, { label: 'Tue', value: 25 }, { label: 'Wed', value: 18 }] },
          { type: 'Tabs', id: 'tab1', tabs: [{ id: 'a', label: '概览', children: [{ type: 'text', content: 'A内容' }] }, { id: 'b', label: '细节', children: [{ type: 'text', content: 'B内容' }] }] },
          { type: 'Accordion', id: 'acc1', items: [{ id: 'i1', title: '展开项', open: true, children: [{ type: 'text', content: '详情' }] }] },
          { type: 'Diff', title: '变更对比', before: 'timeout = 15\nkeep = 1', after: 'timeout = 30\nkeep = 1' },
          { type: 'Compare', title: '方案对比', selectId: 'planPick', options: [{ id: 'optA', title: '方案A', recommended: true, pros: ['低延迟'], cons: ['占内存'] }, { id: 'optB', title: '方案B', pros: ['省内存'] }] },
          { type: 'Checklist', id: 'cl1', title: '核对清单', items: [{ id: 'c1', label: '核对账目', checked: true }, { id: 'c2', label: '复核发票', checked: false }] },
          { type: 'Steps', title: '执行步骤', current: 1, items: [{ title: '读取', status: 'done' }, { title: '分析', status: 'active' }, { title: '输出', status: 'pending' }] },
          { type: 'Suggestion', label: '继续分析差异', prompt: '请展开分析 Q1 与 Q2 差异' },
          { type: 'Button', label: '填入草案', action: { type: 'fill_prompt', template: '模式={{sel1}} 备注={{inp1}}' } },
          { type: 'UnknownWidget', foo: 'bar' },
        ] },
      ],
    }) + '\n```'

    renderer.update(kitchenSink, { turn: 1, step: 1, attempt: 1 })
    const htmlText = root.textContent
    assert.equal(registry.names().length, 23)
    assert.match(htmlText, /总收入/)
    assert.match(htmlText, /128,000|128000/)
    assert.match(htmlText, /75%/)
    assert.match(htmlText, /方案A/)
    assert.match(htmlText, /核对账目/)
    assert.match(htmlText, /执行步骤/)
    assert.match(htmlText, /UnknownWidget/)
    assert.ok(root.findAll(n => n.localName === 'svg').length >= 1, 'LineChart should render SVG')
  } finally {
    env.restore()
  }
})

function renderFixture(t) {
  const env = installMockDom()
  t.after(env.restore)
  const root = env.doc.body
  const store = new UIStateStore()
  const registry = createDefaultRegistry()
  const renderer = createRichBodyRenderer(root, {
    store, registry, renderMarkdown: text => env.doc.createTextNode(text),
  })
  const byClass = name => root.findAll(n => n.className.split(' ').includes(name))
  const source = (children, id = 'fixture') => ['```xg-ui', JSON.stringify({ version: 1, id, children }), '```', ''].join('\n')
  const scope = { turn: 1, step: 1, attempt: 1 }
  return { root, renderer, store, registry, byClass, source, scope, key: scopeKeyOf(scope, 'fixture') }
}

test('an invalid widget does not suppress later cards or text; a final unfinished fence becomes readable', t => {
  const { renderer, root, byClass, source, scope } = renderFixture(t)
  const text = source([{ type: 'select', id: 'bad', options: [null] }]) +
    source([{ type: 'text', content: 'OK' }], 'next') + 'tail\n```xg-ui\n{"version":'
  renderer.update(text, scope, true)
  assert.match(root.textContent, /OKtail/)
  assert.equal(byClass('xg-ui-pending').length, 1)
  renderer.update(text, scope, false)
  assert.equal(byClass('xg-ui-pending').length, 0)
  assert.equal(byClass('xg-ui-fallback').length, 2)
})

test('state update failures affect just one card; replacing an existing spec keeps DOM order', t => {
  const { renderer, root, byClass, source, scope, registry, store, key } = renderFixture(t)
  registry.register('breaker', () => ({
    node: document.createElement('div'),
    update(s) { if (s.fail) throw Error('bad update') },
  }))
  const tail = source([{ type: 'text', content: 'survives' }], 'other')
  renderer.update(source([{ type: 'breaker' }]) + tail, scope)
  store.set(key, 'fail', true)
  assert.equal(byClass('xg-ui-fallback').length, 1)
  assert.match(root.textContent, /survives/)
  renderer.update(source([{ type: 'text', content: 'changed' }]) + tail, scope)
  assert.match(root.textContent, /changed.*survives/)
})

test('unacknowledged field deltas survive reload and do not send unchanged defaults', async () => {
  const { createSyncedStore } = await import('./state.mjs')
  const key = '1:1:1:card'
  const storeData = new Map()
  const cache = {
    getItem: k => storeData.get(k), setItem: (k, v) => storeData.set(k, v), removeItem: k => storeData.delete(k),
  }
  const sent = []
  const save = async p => {
    sent.push(p)
    return { [key]: { ...p.state, note: 'other tab' } }
  }
  const open = () => createSyncedStore('abc', { [key]: {size:8} }, { cache, save, onError: assert.fail })
  const first = open()
  const defaults = { size: 6, note: '' }
  first.ensure(key, defaults)
  first.set(key, 'size', 12)
  first.set(key, 'size', 13)
  first.dispose()
  const restored = open()
  assert.equal(restored.ensure(key, defaults).size, 13)
  await restored.flush()
  assert.deepEqual(sent, [{ scopeKey: key, state: {size:13}, expected:{size:8} }])
  assert.deepEqual(restored.get(key), { size:13, note:'other tab' })
  assert.equal(storeData.size, 0)
  restored.dispose()
})

test('sliders clamp and quantize defaults, restored values, actions and displayed values together', t => {
  const {renderer, scope, store, key, source, byClass, root} = renderFixture(t)
  const spec = source([
    {type:'slider', id:'qty', min:1, max:10, value:25, step:2},
    {type:'metric', value:'$qty'},
    {type:'button', action:{type:'set_state', key:'qty', value:-1}},
  ])
  store.hydrate({ [key]: { qty: 24 } })
  renderer.update(spec, scope)
  const read = () => [store.get(key).qty, byClass('xg-metric-value')[0].textContent, byClass('xg-slider-val')[0].textContent]
  assert.deepEqual(read(), [9, '9', '9'])
  root.findAll(n=>n.localName==='button')[0].dispatch('click')
  assert.deepEqual(read(), [1, '1', '1'])
  store.hydrate({[key]:{qty: 4}})
  assert.deepEqual(read(), [5, '5', '5'])
  store.reset(key, {qty:25})
  assert.deepEqual(read(), [9, '9', '9'])
})

test('charts share a categorical axis, keep gaps and evaluate point and cell bindings', t => {
  const {renderer, scope, store, key, source, byClass, root} = renderFixture(t)
  renderer.update(source([
    {type:'slider',id:'qty',min:1,max:10,value:4},
    {type:'line_chart',series:[
      {name:'A',data:[{label:'Jan',value:1},{label:'Feb',value:'$qty'},{label:'Mar',value:7}]},
      {name:'B',data:[{label:'Jan',value:5},{label:'Mar',value:8}]},
    ]},
    {type:'bar_chart',data:[{value:-8},{value:8}]},
    {type:'table',columns:['count'],rows:[{count:{op:'mul',args:['$qty',2]}}]},
  ]), scope)
  const dots = () => root.findAll(n => n.localName === 'circle')
  assert.equal(dots()[1].textContent, 'A · Feb: 4')
  assert.equal(dots()[4].getAttribute('cx'),dots()[2].getAttribute('cx'))
  assert.equal(root.findAll(n=>n.localName==='polyline').length,1)
  const bars = byClass('xg-bar-fill')
  assert.notEqual(bars[0].style.marginLeft, bars[1].style.marginLeft)
  store.set(key,'qty',6)
  assert.equal(dots()[1].textContent, 'A · Feb: 6')
  assert.equal(root.findAll(n=>n.localName==='td')[0].textContent, '12')
})

test('append-only snapshots reuse parsed blocks, freeze completed paragraphs, and invalidate on rewrite', async t => {
  const {source, renderer, scope, root} = renderFixture(t)
  const {createAnswerParser} = await import('./parser.mjs')
  const parse = createAnswerParser()
  const input = 'first\n\nsecond\n' + source([{type:'text',content:'card'}])
  const original = parse(input).find(seg => seg.kind === 'ui')
  for (let n = 1; n <= 50; n++) {
    const more = input + 'a'.repeat(n)
    assert.equal(parse(more).find(seg=>seg.kind==='ui'), original)
    assert.deepEqual(parse(more), parseAnswerSegments(more))
  }
  const rewrite = input.replace('card','different')
  assert.notEqual(parse(rewrite).find(s=>s.kind==='ui'), original)
  const change = 'first\n\nsecond'
  renderer.update(change, scope)
  const first = root.firstChild.firstChild
  renderer.update(change + ' plus more', scope)
  assert.equal(root.firstChild.firstChild, first)
  const pieces = ['````md\n', source([{type:'text'}]), '````\n', input, 'end']
  let running = ''
  for (const c of pieces.join('')) {
    running += c
    assert.deepEqual(parse(running),parseAnswerSegments(running))
  }
})

test('a change updates only components that read that field, including conditional expressions', t => {
  const {renderer, scope, store, key, source, byClass, root} = renderFixture(t)
  renderer.update(source([
    {type:'slider',id:'a',value:1}, {type:'slider',id:'b',value:2},
    {type:'metric',value:{op:'if',args:['$toggle','$b','$a']}},
    {type:'table',columns:['value'],rows:[{value:'$b'}]},
  ]), scope)
  const td = () => root.findAll(n => n.localName === 'td')[0]
  const original = td()
  store.set(key,'a',3)
  assert.equal(byClass('xg-metric-value')[0].textContent,'3')
  assert.equal(td(),original)
  store.set(key,'toggle',true)
  assert.equal(byClass('xg-metric-value')[0].textContent,'2')
  store.set(key,'b',5)
  assert.equal(td().textContent,'5')
  assert.equal(byClass('xg-metric-value')[0].textContent,'5')
})

test('resource limits cover text, generated table cells, collections and total cards', t => {
  const {renderer, scope, source, byClass} = renderFixture(t)
  const parse = children => parseAnswerSegments(source(children))[0].kind
  assert.equal(parse([{type:'text',content:'x'.repeat(66000)}]),'ui_fallback')
  assert.equal(parse([{type:'select',options:Array(1000).fill('a')}]),'ui_fallback')
  const columns=Array.from({length:20},(_,i)=>'c'+i)
  renderer.update(source([{type:'table', columns, rows:Array(150).fill({})}]),scope)
  assert.equal(byClass('xg-ui-fallback').length,1)
  renderer.update(Array.from({length:12},(_,i)=>source([{type:'text',content:'ok'}],'c'+i)).join(''),scope)
  assert.equal(byClass('xg-ui-card').length,8)
  assert.equal(byClass('xg-ui-fallback').length,4)
})

test('save status follows acknowledgments, retaining unrelated edits when one field conflicts', async () => {
  const { createSyncedStore } = await import('./state.mjs')
  const key = '1:1:1:card'
  const changes = [], errors = [], statuses = []
  const store = createSyncedStore('abc', { [key]: { size:8 } }, {
    onPending: pending => statuses.push(pending),
    onError: err => errors.push(err.status),
    save: async patch => {
      changes.push(structuredClone(patch))
      if (changes.length === 1) throw Object.assign(Error('conflict'), { status:409 })
      return { [key]: { size:13, ...patch.state } }
    },
  })
  store.reload = async () => ({ [key]: { size:13 } })
  store.ensure(key, { size:8, note:'' })
  store.patch(key, { size:10, note:'keep me' })
  assert.equal(statuses.at(-1),true)
  await store.flush()
  assert.deepEqual(errors,[409])
  assert.deepEqual(changes[1], { scopeKey:key, expected:{}, state:{note:'keep me'} })
  assert.deepEqual(store.get(key), { size:13, note:'keep me' })
  assert.equal(statuses.at(-1),false)
  store.dispose()
})

test('data components share a per-card budget and updates replace their old allocation', t => {
  const { renderer, store, scope, source, byClass, key } = renderFixture(t)
  const table = {type:'table', columns:Array.from({length:10},(_,i)=>'c'+i), rows:'$rows'}
  store.hydrate({[key]: { rows:Array(130).fill({}) }})
  renderer.update(source([table,table]),scope)
  for (let i=0;i<4;i++) store.set(key,'rows',Array(150).fill({}))
  assert.equal(byClass('xg-table').length,2)
  renderer.update(source([table,table,table]),scope)
  assert.equal(byClass('xg-ui-fallback').length,1)
})

test('format precision is bounded and expanded templates cannot overwhelm a card or draft', () => {
  assert.equal(evalExpr({op:'formatNumber',args:[12,-2]}),'12')
  const data = { line:'x'.repeat(16000) }
  assert.throws(() => interpolateText('{{line}}'.repeat(5),data), RangeError)
  assert.throws(() => evalExpr({op:'join',args:[[1,2,3,4,5,6],'$line']},data), RangeError)
})

test('a session poll started before a write cannot roll back its acknowledgment', async () => {
  const { createSyncedStore } = await import('./state.mjs')
  const key = '1:1:1:card'
  const store = createSyncedStore('abc', {}, {
    save: async patch => ({[key]:patch.state}), onError: assert.fail,
  })
  store.ensure(key,{size:8})
  const before = store.revision
  store.set(key,'size',9)
  await store.flush()
  store.sync({},before)
  assert.equal(store.get(key).size,9)
  store.sync({[key]:{size:10}},store.revision)
  assert.equal(store.get(key).size,10)
  store.dispose()
})

test('no-op edits and edits reverted before debounce flush do not queue empty PUTs or mark pending', async () => {
  const { createSyncedStore } = await import('./state.mjs')
  const key = '1:1:1:card'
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

  // 1. Clicking an already-selected value or clamping back to the same value is a no-op
  store.set(key, 'mode', 'fast')
  store.set(key, 'size', 8)
  assert.equal(store.pending, false)
  assert.equal(storeData.size, 0)

  // 2. Changing a persisted field and reverting it within the debounce window cancels the batch
  store.set(key, 'size', 10)
  assert.equal(store.pending, true)
  store.set(key, 'size', 8)
  assert.equal(store.pending, false)
  assert.equal(storeData.size, 0)

  // 3. Adding an unsaved field and resetting it before flush drops the empty patch
  store.set(key, 'temp', 'draft')
  assert.equal(store.pending, true)
  store.reset(key, { size: 8, mode: 'fast' })
  assert.equal(store.pending, false)
  assert.equal(storeData.size, 0)

  await store.flush()
  assert.equal(sent.length, 0)
  store.dispose()
})

test('template expressions keep Proxy dependency tracking for initially absent state keys', t => {
  const { renderer, root, store, key, source, scope } = renderFixture(t)
  renderer.update(source([
    { type: 'text', content: { template: '状态={{dynamicKey}} · {{computed}}', values: { computed: { op: 'add', args: ['$count', 1] } } } },
    { type: 'button', label: '激活', action: { type: 'set_state', key: 'dynamicKey', value: '已激活' } },
  ]), scope)
  assert.match(root.textContent, /状态= · 1/)
  // Updating ONLY dynamicKey (without touching $count) must still re-render the template!
  root.findAll(n => n.localName === 'button')[0].dispatch('click')
  assert.equal(store.get(key).dynamicKey, '已激活')
  assert.match(root.textContent, /状态=已激活 · 1/)
  store.set(key, 'count', 4)
  assert.match(root.textContent, /状态=已激活 · 5/)
})

test('remounting a rewritten card on the same scopeKey clears stale slider constraints', t => {
  const { renderer, root, store, key, source, scope } = renderFixture(t)
  renderer.update(source([{ type: 'slider', id: 'x', min: 1, max: 10, value: 5 }]), scope)
  assert.equal(store.get(key).x, 5)

  renderer.update(source([{ type: 'input', id: 'x', label: '备注' }]), scope)
  const input = root.findAll(n => n.localName === 'input')[0]
  input.value = '自定义文本'
  input.dispatch('input')
  assert.equal(store.get(key).x, '自定义文本')
})

test('parser rejects malformed tabs/compare items and collectSpecDefaults safely handles null entries', async () => {
  const { collectSpecDefaults } = await import('./state.mjs')
  const wrap = children => ['```xg-ui', JSON.stringify({ version: 1, id: 'bad', children }), '```'].join('\n')
  assert.equal(parseAnswerSegments(wrap([{ type: 'tabs', id: 't', tabs: [null] }]))[0].kind, 'ui_fallback')
  assert.equal(parseAnswerSegments(wrap([{ type: 'compare', options: [{ id: 'a', metrics: [null] }] }]))[0].kind, 'ui_fallback')
  assert.equal(parseAnswerSegments(wrap([{ type: 'compare', options: [{ id: 'a', metrics: Array(600).fill({ label: 'k', value: 1 }) }] }]))[0].kind, 'ui_fallback')
  assert.doesNotThrow(() => collectSpecDefaults({ version: 1, id: 'x', children: [{ type: 'tabs', id: 't', tabs: [null] }] }))
  assert.doesNotThrow(() => collectSpecDefaults({ version: 1, id: 'x', children: [{ type: 'select', id: 's', options: [null] }] }))
})

test('evalExpr min and max do not stack-overflow on large repeated array references', () => {
  const arr = Array(20000).fill(5)
  arr[12345] = 2
  arr[19999] = 99
  assert.equal(evalExpr({ op: 'min', args: Array(10).fill('$arr') }, { arr }), 2)
  assert.equal(evalExpr({ op: 'max', args: Array(10).fill('$arr') }, { arr }), 99)
})

test('bar_chart ignores non-positive spec.max instead of clamping every bar to 100%', t => {
  const { renderer, scope, source, byClass } = renderFixture(t)
  renderer.update(source([
    { type: 'bar_chart', max: -10, data: [{ label: 'Half', value: 50 }, { label: 'Full', value: 100 }] },
  ]), scope)
  const fills = byClass('xg-bar-fill')
  assert.equal(fills[0].style.width, '50.00%')
  assert.equal(fills[1].style.width, '100.00%')
})

test('markdown renders tables, blockquotes, hr, inline styles, nested lists with intact numbering, and fenced code headers safely', async t => {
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
  assert.match(env.doc.body.textContent, /snake_case_id/)
  // Only https link becomes <a>; javascript: link must stay inert text
  const links = env.doc.body.findAll(n => n.localName === 'a')
  assert.equal(links.length, 1)
  assert.equal(links[0].href, 'https://example.com')
  // Table rendered with 3 th and 6 td (2 rows x 3 cols)
  assert.equal(env.doc.body.findAll(n => n.localName === 'table').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'th').length, 3)
  assert.equal(env.doc.body.findAll(n => n.localName === 'td').length, 6)
  // Blockquote and hr rendered
  assert.equal(env.doc.body.findAll(n => n.localName === 'blockquote').length, 1)
  assert.equal(env.doc.body.findAll(n => n.localName === 'hr').length, 1)
  // Single top-level <ol> with 3 items (not reset to 1. after nested bullet list)
  const ols = env.doc.body.findAll(n => n.localName === 'ol')
  assert.equal(ols.length, 1)
  assert.equal(ols[0].children.filter(c => c.localName === 'li').length, 3)
  assert.equal(ols[0].children[0].findAll(n => n.localName === 'ul').length, 1)
  // 4-backtick code block keeps language badge & inner 3-backticks intact
  assert.match(env.doc.body.findAll(n => n.classList.contains('code-lang'))[0]?.textContent || '', /^rust$/i)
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
  assert.equal(
    formatError('402 {"type":"error","error":{"type":"billing_error","message":"Insufficient Balance (request_id: abc)"}}'),
    'HTTP 402（账户余额不足） · Insufficient Balance (request_id: abc)',
  )
  assert.equal(
    formatError('500: {"message":"upstream timeout"}'),
    'HTTP 500（上游服务内部错误） · upstream timeout',
  )
  assert.equal(formatError('网络连接失败'), '网络连接失败')

  toast('已填入草稿', () => {})
  assert.equal(toastEl.hidden, false)
  dismissToast()
  assert.equal(toastEl.hidden, true)
  assert.equal(toastEl.childNodes.length, 0)
})
