// Attempt-scoped local UI state store with durable host persistence hook.
// Scope format: "<turn>:<step>:<attempt>:<componentId>"
const FORBIDDEN = new Set(['__proto__', 'constructor', 'prototype'])

export function scopeKeyOf(scope, componentId) {
  const turn = Number.isInteger(scope?.turn) && scope.turn >= 0 ? scope.turn : 0
  const step = Number.isInteger(scope?.step) && scope.step >= 0 ? scope.step : 0
  const attempt = Number.isInteger(scope?.attempt) && scope.attempt >= 0 ? scope.attempt : 1
  const cleanId = typeof componentId === 'string' && componentId.trim() ? componentId.trim() : 'ui'
  return `${turn}:${step}:${attempt}:${cleanId}`
}

/**
 * Extracts initial default state values declared by interactive nodes inside a spec tree.
 */
export function collectSpecDefaults(spec) {
  const defaults = Object.create(null)
  if (spec?.state && typeof spec.state === 'object' && !Array.isArray(spec.state)) {
    for (const [k, v] of Object.entries(spec.state)) {
      if (!FORBIDDEN.has(k)) defaults[k] = v
    }
  }
  function walk(list) {
    if (!Array.isArray(list)) return
    for (const node of list) {
      if (!node || typeof node !== 'object') continue
      const type = String(node.type || '').toLowerCase().replace(/[_-]/g, '')
      const id = typeof node.id === 'string' && !FORBIDDEN.has(node.id) ? node.id : ''
      if (id) {
        if (type === 'slider') defaults[id] ??= Number(node.value ?? node.min ?? 0)
        else if (type === 'checkbox') defaults[id] ??= Boolean(node.checked ?? node.value ?? false)
        else if (type === 'select') {
          const first = Array.isArray(node.options) && node.options.length
            ? (node.options[0] && typeof node.options[0] === 'object' ? node.options[0].value : node.options[0])
            : ''
          defaults[id] ??= node.value ?? first
        } else if (type === 'input') {
          defaults[id] ??= node.value ?? ''
        } else if (type === 'tabs') {
          const first = Array.isArray(node.tabs) && node.tabs.length ? (node.tabs[0]?.id ?? '') : ''
          defaults[id] ??= node.value ?? node.defaultTab ?? first
        } else if (type === 'checklist') {
          const checked = Array.isArray(node.items)
            ? node.items.filter(it => it?.checked).map(it => it.id)
            : []
          defaults[id] ??= checked
        }
      }
      if (type === 'compare' && typeof node.selectId === 'string' && !FORBIDDEN.has(node.selectId)) {
        const rec = Array.isArray(node.options)
          ? (node.options.find(o => o?.recommended) || node.options[0])?.id ?? ''
          : ''
        defaults[node.selectId] ??= node.value ?? rec
      }
      if (type === 'table' && typeof node.selectId === 'string' && !FORBIDDEN.has(node.selectId)) {
        defaults[node.selectId] ??= node.value ?? null
      }
      walk(node.children)
      if (Array.isArray(node.tabs)) node.tabs.forEach(t => walk(t?.children))
      if (Array.isArray(node.items)) node.items.forEach(it => walk(it?.children))
      if (Array.isArray(node.options)) node.options.forEach(opt => walk(opt?.children))
    }
  }
  walk(spec?.children)
  return { ...defaults }
}

export class UIStateStore {
  constructor({ initial = {}, onPersist = null } = {}) {
    this.scopes = new Map()
    this.persisted = new Map()
    this.listeners = new Map()
    this.defaults = new Map()
    this.rules = new Map()
    this.onPersist = onPersist
    this.hydrate(initial)
  }

  hydrate(snapshot) {
    if (!snapshot || typeof snapshot !== 'object') return
    for (const [key, val] of Object.entries(snapshot)) {
      if (FORBIDDEN.has(key) || !val || typeof val !== 'object' || Array.isArray(val)) continue
      const clean = {}
      for (const [k, v] of Object.entries(val)) {
        if (!FORBIDDEN.has(k)) clean[k] = v
      }
      this.persisted.set(key, clean)
      if (this.scopes.has(key)) {
        this.scopes.set(key, this.normalize(key, { ...this.scopes.get(key), ...clean }))
        this.notify(key)
      }
    }
  }

  ensure(scopeKey, defaults = {}) {
    this.defaults.set(scopeKey, defaults)
    if (!this.scopes.has(scopeKey)) {
      const saved = this.persisted.get(scopeKey) || {}
      this.scopes.set(scopeKey, { ...defaults, ...saved })
    } else {
      // Merge newly arrived defaults without overwriting user overrides.
      const current = this.scopes.get(scopeKey)
      let changed = false
      for (const [k, v] of Object.entries(defaults)) {
        if (!FORBIDDEN.has(k) && !(k in current)) {
          current[k] = v
          changed = true
        }
      }
      if (changed) this.scopes.set(scopeKey, { ...current })
    }
    return this.scopes.get(scopeKey)
  }

  get(scopeKey) {
    return this.scopes.get(scopeKey) || this.persisted.get(scopeKey) || {}
  }

  constrain(scopeKey, key, rule) {
    if (FORBIDDEN.has(key)) return () => {}
    if (!this.rules.has(scopeKey)) this.rules.set(scopeKey, new Map())
    const scopeRules = this.rules.get(scopeKey)
    scopeRules.set(key, rule)
    const current = this.get(scopeKey)
    current[key] = rule(current[key])
    return () => {
      if (scopeRules.get(key) === rule) {
        scopeRules.delete(key)
        if (!scopeRules.size) this.rules.delete(scopeKey)
      }
    }
  }

  normalize(scopeKey, state) {
    for (const [key, rule] of this.rules.get(scopeKey) || []) state[key] = rule(state[key])
    return state
  }

  set(scopeKey, key, value) {
    if (!key || FORBIDDEN.has(key)) return
    this.patch(scopeKey, { [key]: value })
  }

  patch(scopeKey, values) {
    if (!values || typeof values !== 'object') return
    const next = { ...this.get(scopeKey) }
    let changed = false
    for (const [k, v] of Object.entries(values)) {
      if (!FORBIDDEN.has(k)) {
        next[k] = v
        changed = true
      }
    }
    if (!changed) return
    this.commit(scopeKey, next)
  }

  commit(scopeKey, next) {
    const old = this.get(scopeKey)
    this.normalize(scopeKey, next)
    const keys = new Set([...Object.keys(old), ...Object.keys(next)])
    if ([...keys].every(k => Object.hasOwn(old, k) === Object.hasOwn(next, k) && Object.is(old[k], next[k]))) {
      return
    }
    this.scopes.set(scopeKey, next)
    this.persisted.set(scopeKey, next)
    this.notify(scopeKey)
    this.onPersist?.(scopeKey, next, old)
  }

  reset(scopeKey, defaults = {}, keys = null) {
    const next = keys && Array.isArray(keys)
      ? { ...this.get(scopeKey) }
      : { ...defaults }
    if (keys && Array.isArray(keys)) {
      for (const k of keys) {
        if (!FORBIDDEN.has(k) && k in defaults) next[k] = defaults[k]
      }
    }
    this.commit(scopeKey, next)
  }

  subscribe(scopeKey, fn) {
    if (!this.listeners.has(scopeKey)) this.listeners.set(scopeKey, new Set())
    this.listeners.get(scopeKey).add(fn)
    return () => this.listeners.get(scopeKey)?.delete(fn)
  }

  notify(scopeKey) {
    const state = this.get(scopeKey)
    for (const fn of this.listeners.get(scopeKey) || []) fn(state)
  }
}

// Keep only unacknowledged edits in this tab. On reload, a repeated PUT
// compares the same old and new values, so a lost response is safe to retry.
export function createSyncedStore(sessionId, initial, { cache, save, onError, onPending }) {
  const name = 'xgbot:pending-ui:' + sessionId
  let queue = [], timer, active, disposed = false
  let snapshot = { ...initial }
  try {
    const saved = JSON.parse(cache?.getItem(name) || '[]')
    if (Array.isArray(saved)) queue = saved.filter(p => typeof p?.scopeKey === 'string' && p.expected && p.state)
  } catch { /* Storage can be disabled by the browser. */ }
  function remember() {
    onPending?.(queue.length > 0)
    try {
      if (queue.length) cache?.setItem(name, JSON.stringify(queue))
      else cache?.removeItem(name)
    } catch { onError(Error('无法暂存尚未保存的修改')) }
  }
  function projected() {
    const data = { ...snapshot }
    for (const { scopeKey, state, expected } of queue) {
      const value = { ...data[scopeKey], ...state }
      for (const k of Object.keys(expected)) if (!Object.hasOwn(state, k)) delete value[k]
      data[scopeKey] = value
    }
    return data
  }
  function schedule() {
    clearTimeout(timer)
    timer = setTimeout(flush, 140)
  }
  const store = new UIStateStore({
    initial: projected(),
    onPersist(scopeKey, next, previous) {
      if (disposed) return
      const prior = projected()[scopeKey] || {}
      let patch = queue.at(-1)
      let appended = false
      if (!patch || patch.scopeKey !== scopeKey || (active && queue.length === 1)) {
        patch = { scopeKey, state: {}, expected: {} }
        appended = true
      }
      for (const k of new Set([...Object.keys(previous), ...Object.keys(next)])) {
        if (Object.hasOwn(previous, k) === Object.hasOwn(next, k) && Object.is(previous[k], next[k])) continue
        if (!Object.hasOwn(patch.state, k) && !Object.hasOwn(patch.expected, k) && Object.hasOwn(prior, k)) {
          patch.expected[k] = prior[k]
        }
        if (Object.hasOwn(next, k)) patch.state[k] = next[k]
        else delete patch.state[k]
        if (Object.hasOwn(patch.expected, k) === Object.hasOwn(patch.state, k)
          && Object.is(patch.expected[k], patch.state[k])) {
          delete patch.expected[k]
          delete patch.state[k]
        }
      }
      const hasChanges = Object.keys(patch.expected).length > 0 || Object.keys(patch.state).length > 0
      if (appended && hasChanges) queue.push(patch)
      else if (!appended && !hasChanges) queue.pop()
      remember()
      if (queue.length) schedule()
      else clearTimeout(timer)
    },
  })
  function reconcile(data) {
    store.revision++
    snapshot = data
    const values = projected()
    for (const key of new Set([...store.persisted.keys(), ...Object.keys(values)])) {
      const value = values[key] || {}
      store.persisted.set(key, value)
      if (!store.scopes.has(key)) continue
      const merged = store.normalize(key, { ...store.defaults.get(key), ...value })
      if (JSON.stringify(merged) !== JSON.stringify(store.get(key))) {
        store.scopes.set(key, merged)
        store.notify(key)
      }
    }
  }
  async function drain() {
    while (!disposed && queue.length) {
      const patch = queue[0]
      try {
        const data = await save(patch)
        if (disposed) return
        queue.shift()
        remember()
        reconcile(data)
      } catch (err) {
        if (disposed) return
        if (err.status !== 409 && err.status !== 400) throw err
        onError(err)
        const fresh = err.status === 409 && store.reload ? await store.reload() : snapshot
        if (disposed) return
        const remote = fresh[patch.scopeKey] || {}
        const fields = new Set([...Object.keys(patch.expected), ...Object.keys(patch.state)])
        // Drop conflicting fields only. Other edits in the same batch still need saving.
        let dropped = false
        for (const k of fields) {
          if (err.status === 409 && (JSON.stringify(remote[k]) === JSON.stringify(patch.expected[k])
            || JSON.stringify(remote[k]) === JSON.stringify(patch.state[k]))) continue
          dropped = true
          for (const p of queue) {
            if (p.scopeKey !== patch.scopeKey) continue
            delete p.expected[k]
            delete p.state[k]
          }
        }
        if (!dropped) queue.shift()
        queue = queue.filter(p => Object.keys(p.expected).length || Object.keys(p.state).length)
        remember()
        reconcile(fresh)
      }
    }
  }
  function flush() {
    clearTimeout(timer)
    if (!active && queue.length) {
      active = drain().catch(onError).finally(() => { active = null })
    }
    return active
  }
  Object.defineProperty(store, 'pending', { get: () => queue.length > 0 })
  store.flush = flush
  store.sessionId = sessionId
  store.dispose = () => { disposed = true; clearTimeout(timer) }
  store.revision = 0
  store.sync = (data, revision) => {
    if (!active && !disposed && revision === store.revision) reconcile(data)
  }
  if (queue.length) schedule()
  return store
}
