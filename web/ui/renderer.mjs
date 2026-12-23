// Incremental keyed DOM renderer for hybrid Markdown + declarative `xg-ui` answers.
// Key invariant: once a `xg-ui` block closes and mounts, trailing streaming text updates
// NEVER unmount or recreate the mounted interactive component DOM, preserving focus and state.
import { createAnswerParser } from './parser.mjs'
import { evalExpr, overlayState } from './eval.mjs'
import { collectSpecDefaults, scopeKeyOf } from './state.mjs'
import { runUiAction } from './actions.mjs'

function makeEl(tag, cls = '', text = '') {
  const node = document.createElement(tag)
  if (cls) node.className = cls
  if (text) node.textContent = text
  return node
}

function mountFallback(raw, error) {
  const wrap = makeEl('div', 'xg-ui-fallback')
  const head = makeEl('div', 'xg-ui-fallback-head', `交互组件降级显示（${error || '格式无效'}）`)
  const pre = makeEl('pre', 'source')
  pre.append(makeEl('code', '', raw))
  wrap.append(head, pre)
  return wrap
}

function mountPending() {
  const box = makeEl('div', 'xg-ui-pending')
  box.setAttribute('role', 'status')
  box.append(makeEl('span', 'xg-ui-dot'), makeEl('span', '', '正在生成交互组件…'))
  return box
}

function mountUnknown(node) {
  const box = makeEl('div', 'xg-ui-unknown', `未注册组件：${node.type}`)
  return box
}

function mountUiCard(spec, { scopeKey, store, registry, onDraft }) {
  const defaults = collectSpecDefaults(spec)
  store.ensure(scopeKey, defaults)

  const card = makeEl('section', 'xg-ui-card')
  card.setAttribute('data-ui-id', spec.id)
  card.setAttribute('data-ui-scope', scopeKey)

  const header = makeEl('div', 'xg-ui-card-head')
  if (spec.title) header.append(makeEl('strong', 'xg-ui-card-title', String(spec.title)))
  header.append(makeEl('span', 'xg-ui-card-tag', '交互组件'))
  card.append(header)

  const body = makeEl('div', 'xg-ui-card-body')
  card.append(body)

  const updaters = []
  const cleanups = []
  const host = { onDraft }
  let reading, dataItems = 0, unsubscribe = null
  function cleanupAll() {
    unsubscribe?.()
    unsubscribe = null
    while (cleanups.length) cleanups.pop()()
  }
  function fail() {
    cleanupAll()
    card.replaceChildren(mountFallback(JSON.stringify(spec), '更新失败'))
  }
  const stateNow = () => reading || store.get(scopeKey)
  // Track actual reads including a conditional expression's active branch.
  function observe(fn) {
    let previous, keys
    updaters.push(state => {
      if (previous && [...keys].every(key => Object.is(state[key], previous[key]))) return
      keys = new Set()
      reading = new Proxy(state, {
        get(target, key) { keys.add(key); return target[key] },
        getOwnPropertyDescriptor(target, key) {
          keys.add(key)
          return Reflect.getOwnPropertyDescriptor(target, key)
        },
      })
      try { fn(reading); previous = state } finally { reading = null }
    })
  }

  function renderNode(nodeSpec) {
    const factory = registry.get(nodeSpec.type)
    if (!factory) return mountUnknown(nodeSpec)
    let allocated = 0
    const ctx = {
      scopeKey,
      reserve(count) {
        dataItems += count - allocated
        allocated = count
        if (dataItems > 4000) throw RangeError('Too many data items in one card')
      },
      store,
      constrain: (key, rule) => cleanups.push(store.constrain(scopeKey, key, rule)),
      defaults,
      eval: (expr, extraState) => evalExpr(expr, extraState ? overlayState(stateNow(), extraState) : stateNow()),
      getState: stateNow,
      setState: (key, value) => store.set(scopeKey, key, value),
      patchState: values => store.patch(scopeKey, values),
      dispatch(action) {
        try { return runUiAction(action, { store, scopeKey, defaults, host }) }
        catch { fail() }
      },
      renderChild: childSpec => renderNode(childSpec),
      renderChildren: (list, container) => {
        if (!Array.isArray(list)) return
        for (const child of list) container.append(renderNode(child))
      },
      onStateChange: observe,
    }
    const mounted = factory(nodeSpec, ctx)
    if (mounted && typeof mounted === 'object' && mounted.node) {
      if (typeof mounted.update === 'function') observe(mounted.update)
      return mounted.node
    }
    return mounted
  }

  const syncAll = state => {
    for (const fn of updaters) fn(state)
  }
  try {
    for (const child of spec.children) {
      body.append(renderNode(child))
    }
    syncAll(store.get(scopeKey))
  } catch (err) {
    cleanupAll()
    throw err
  }
  unsubscribe = store.subscribe(scopeKey, state => {
    try { syncAll(state) } catch { fail() }
  })

  return {
    node: card,
    destroy() { cleanupAll() },
  }
}

/**
 * Creates a keyed incremental renderer bound to a message body container.
 * Reuses existing DOM nodes across streaming updates so active controls retain
 * both their DOM identity and user focus.
 */
export function createRichBodyRenderer(root, { store, registry, renderMarkdown, onDraft }) {
  const parse = createAnswerParser()
  const mounted = new Map()

  return {
    update(text, scope = null, live = true) {
      const segments = parse(text)
      const tail = segments.at(-1)
      if (!live && tail?.kind === 'ui_pending') {
        segments[segments.length - 1] = { ...tail, kind: 'ui_fallback', error: '回答已结束，组件未闭合' }
      }
      const nextKeys = new Set(segments.map(s => s.key))

      for (const [key, entry] of mounted) {
        if (!nextKeys.has(key)) {
          entry.destroy?.()
          entry.node.remove()
          mounted.delete(key)
        }
      }

      let cursor = root.firstChild
      for (const seg of segments) {
        let entry = mounted.get(seg.key)
        const scopeKey = seg.kind === 'ui' ? scopeKeyOf(scope, seg.id) : null
        const needsRemount = !entry
          || entry.kind !== seg.kind
          || (seg.kind === 'ui' && (entry.raw !== seg.raw || entry.scopeKey !== scopeKey))
          || (seg.kind === 'ui_fallback' && entry.raw !== seg.raw)

        if (needsRemount) {
          if (entry) {
            if (cursor === entry.node) cursor = cursor.nextSibling
            entry.destroy?.()
            entry.node.remove()
          }
          if (seg.kind === 'markdown') {
            const box = makeEl('div', 'xg-md-seg')
            box.append(renderMarkdown(seg.text))
            entry = { kind: 'markdown', node: box, text: seg.text }
          } else if (seg.kind === 'ui_pending') {
            entry = { kind: 'ui_pending', node: mountPending() }
          } else if (seg.kind === 'ui_fallback') {
            entry = { kind: 'ui_fallback', node: mountFallback(seg.raw, seg.error), raw: seg.raw }
          } else {
            try {
              const built = mountUiCard(seg.spec, { scopeKey, store, registry, onDraft })
              entry = { kind: 'ui', node: built.node, raw: seg.raw, scopeKey, destroy: built.destroy }
            } catch {
              entry = { kind: 'ui', node: mountFallback(seg.raw, '组件数据无效'), raw: seg.raw, scopeKey }
            }
          }
          mounted.set(seg.key, entry)
        } else if (seg.kind === 'markdown' && entry.text !== seg.text) {
          entry.text = seg.text
          entry.node.replaceChildren(renderMarkdown(seg.text))
        }

        if (entry.node !== cursor) root.insertBefore(entry.node, cursor)
        else cursor = cursor.nextSibling
      }
    },

    destroy() {
      for (const entry of mounted.values()) {
        entry.destroy?.()
        entry.node.remove()
      }
      mounted.clear()
    },
  }
}
