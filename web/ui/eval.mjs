// Strictly allowlisted, pure, side-effect-free expression engine.
// ZERO eval(), ZERO new Function(), prototype-pollution immune, depth & op bounded.
const FORBIDDEN_PROPS = new Set(['__proto__', 'constructor', 'prototype', '__defineGetter__', '__defineSetter__'])
const MAX_EVAL_DEPTH = 16
const MAX_EVAL_OPS = 256
const MAX_TEXT_LENGTH = 65536

function joinText(values, separator) {
  let length = Math.max(0, values.length - 1) * separator.length
  return values.map(v => {
    const text = String(v ?? '')
    length += text.length
    if (length > MAX_TEXT_LENGTH) throw RangeError('UI text too long')
    return text
  }).join(separator)
}

function isSafeKey(k) {
  return typeof k === 'string' && k.length > 0 && !FORBIDDEN_PROPS.has(k)
}

function readPath(root, path) {
  if (typeof path !== 'string' || !path) return undefined
  const parts = path.split('.')
  let cur = root
  for (const part of parts) {
    if (!isSafeKey(part) || cur == null || typeof cur !== 'object') return undefined
    if (!Object.prototype.hasOwnProperty.call(cur, part) && !Array.isArray(cur)) return undefined
    if (Array.isArray(cur) && part === 'length') { cur = cur.length; continue }
    cur = cur[part]
  }
  return cur
}

function toNum(v, fallback = 0) {
  const n = Number(v)
  return Number.isFinite(n) ? n : fallback
}

function safeDiv(a, b) {
  const num = toNum(a, 0)
  const den = toNum(b, 0)
  return den === 0 ? 0 : num / den
}

const OPS = {
  // Arithmetic
  add: args => args.reduce((acc, v) => acc + toNum(v, 0), 0),
  sub: ([a, b]) => toNum(a, 0) - toNum(b, 0),
  mul: args => args.reduce((acc, v) => acc * toNum(v, 1), args.length ? 1 : 0),
  div: ([a, b]) => safeDiv(a, b),
  ceilDiv: ([a, b]) => {
    const den = toNum(b, 0)
    return den === 0 ? 0 : Math.ceil(toNum(a, 0) / den)
  },
  floorDiv: ([a, b]) => {
    const den = toNum(b, 0)
    return den === 0 ? 0 : Math.floor(toNum(a, 0) / den)
  },
  mod: ([a, b]) => {
    const den = toNum(b, 0)
    return den === 0 ? 0 : toNum(a, 0) % den
  },
  round: ([a, digits = 0]) => {
    const f = 10 ** Math.max(0, Math.min(8, Math.trunc(toNum(digits, 0))))
    return Math.round(toNum(a, 0) * f) / f
  },
  ceil: ([a]) => Math.ceil(toNum(a, 0)),
  floor: ([a]) => Math.floor(toNum(a, 0)),
  abs: ([a]) => Math.abs(toNum(a, 0)),
  min: args => {
    let best = Infinity
    for (const arg of args) {
      const list = Array.isArray(arg) ? arg : [arg]
      for (const v of list) {
        const n = toNum(v, NaN)
        if (Number.isFinite(n) && n < best) best = n
      }
    }
    return best === Infinity ? 0 : best
  },
  max: args => {
    let best = -Infinity
    for (const arg of args) {
      const list = Array.isArray(arg) ? arg : [arg]
      for (const v of list) {
        const n = toNum(v, NaN)
        if (Number.isFinite(n) && n > best) best = n
      }
    }
    return best === -Infinity ? 0 : best
  },
  clamp: ([v, lo, hi]) => Math.min(toNum(hi, 0), Math.max(toNum(lo, 0), toNum(v, 0))),
  sum: args => args.flat().reduce((acc, v) => acc + toNum(v, 0), 0),
  avg: args => {
    const flat = args.flat().map(v => toNum(v, NaN)).filter(Number.isFinite)
    return flat.length ? flat.reduce((a, b) => a + b, 0) / flat.length : 0
  },
  pct: ([part, total, digits = 1]) => {
    const ratio = safeDiv(part, total) * 100
    const f = 10 ** Math.max(0, Math.min(4, Math.trunc(toNum(digits, 1))))
    return Math.round(ratio * f) / f
  },

  // Formatting & strings
  formatNumber: ([v, digits]) => {
    const n = toNum(v, NaN)
    if (!Number.isFinite(n)) return String(v ?? '')
    const d = Math.max(0, Math.min(8, Math.trunc(toNum(digits))))
    return digits == null
      ? n.toLocaleString('zh-CN')
      : n.toLocaleString('zh-CN', { minimumFractionDigits: d, maximumFractionDigits: d })
  },
  formatCurrency: ([v, symbol = '¥', digits = 2]) => {
    const n = toNum(v, NaN)
    if (!Number.isFinite(n)) return String(v ?? '')
    const d = Math.max(0, Math.min(4, Math.trunc(toNum(digits, 2))))
    return `${symbol}${n.toLocaleString('zh-CN', { minimumFractionDigits: d, maximumFractionDigits: d })}`
  },
  formatPercent: ([v, digits = 1]) => {
    const n = toNum(v, NaN)
    if (!Number.isFinite(n)) return String(v ?? '')
    const d = Math.max(0, Math.min(4, Math.trunc(toNum(digits, 1))))
    return `${n.toFixed(d)}%`
  },
  concat: args => joinText(args, ''),
  join: ([arr, sep = ', ']) => Array.isArray(arr) ? joinText(arr, String(sep)) : '',
  upper: ([v]) => String(v ?? '').toUpperCase(),
  lower: ([v]) => String(v ?? '').toLowerCase(),
  len: ([v]) => (Array.isArray(v) || typeof v === 'string' ? v.length : v && typeof v === 'object' ? Object.keys(v).length : 0),

  // Logic & comparison
  eq: ([a, b]) => a === b,
  neq: ([a, b]) => a !== b,
  gt: ([a, b]) => toNum(a, 0) > toNum(b, 0),
  gte: ([a, b]) => toNum(a, 0) >= toNum(b, 0),
  lt: ([a, b]) => toNum(a, 0) < toNum(b, 0),
  lte: ([a, b]) => toNum(a, 0) <= toNum(b, 0),
  and: args => args.every(Boolean),
  or: args => args.some(Boolean),
  not: ([a]) => !a,
  if: ([cond, yes, no]) => (cond ? yes : no),
  coalesce: args => args.find(v => v !== null && v !== undefined && v !== ''),
  includes: ([col, item]) => (Array.isArray(col) ? col.includes(item) : typeof col === 'string' ? col.includes(String(item ?? '')) : false),
  match: ([val, map, fallback = null]) => {
    const key = String(val ?? '')
    if (!map || typeof map !== 'object' || Array.isArray(map) || !isSafeKey(key)) return fallback
    return Object.prototype.hasOwnProperty.call(map, key) ? map[key] : fallback
  },

  // Collections
  count: ([arr]) => (Array.isArray(arr) ? arr.length : 0),
  countWhere: ([arr, field, expected]) => {
    if (!Array.isArray(arr) || !isSafeKey(field)) return 0
    return arr.filter(item => item && typeof item === 'object' && readPath(item, field) === expected).length
  },
  filter: ([arr, field, expected]) => {
    if (!Array.isArray(arr) || !isSafeKey(field)) return []
    if (expected === undefined || expected === '' || expected === 'all') return arr
    return arr.filter(item => item && typeof item === 'object' && readPath(item, field) === expected)
  },
  sortBy: ([arr, field, dir = 'asc']) => {
    if (!Array.isArray(arr) || !isSafeKey(field)) return Array.isArray(arr) ? arr : []
    const mul = dir === 'desc' ? -1 : 1
    return [...arr].sort((a, b) => {
      const av = readPath(a, field)
      const bv = readPath(b, field)
      if (typeof av === 'number' && typeof bv === 'number') return (av - bv) * mul
      return String(av ?? '').localeCompare(String(bv ?? ''), 'zh-CN', { numeric: true }) * mul
    })
  },
  slice: ([arr, start = 0, end]) => (Array.isArray(arr) ? arr.slice(toNum(start, 0), end == null ? undefined : toNum(end, 0)) : []),
  pluck: ([arr, field]) => {
    if (!Array.isArray(arr) || !isSafeKey(field)) return []
    return arr.map(item => readPath(item, field))
  },
  mapScale: ([arr, valueKey = 'value', factor = 1]) => {
    if (!Array.isArray(arr) || !isSafeKey(valueKey)) return []
    const f = toNum(factor, 1)
    return arr.map(item => (item && typeof item === 'object'
      ? { ...item, [valueKey]: Math.round(toNum(readPath(item, valueKey), 0) * f * 100) / 100 }
      : item))
  },
}

export function overlayState(base, overrides) {
  if (!overrides || typeof overrides !== 'object') return base
  return new Proxy(overrides, {
    get(target, key) {
      return Object.prototype.hasOwnProperty.call(target, key) ? target[key] : base?.[key]
    },
    getOwnPropertyDescriptor(target, key) {
      if (Object.prototype.hasOwnProperty.call(target, key)) {
        return Reflect.getOwnPropertyDescriptor(target, key)
      }
      if (base && typeof base === 'object') {
        const desc = Reflect.getOwnPropertyDescriptor(base, key)
        return desc ? { ...desc, configurable: true } : undefined
      }
      return undefined
    },
  })
}

export function evalExpr(expr, state = {}, budget = { ops: 0 }, depth = 0) {
  if (depth > MAX_EVAL_DEPTH || budget.ops > MAX_EVAL_OPS) return null
  if (expr == null || typeof expr === 'number' || typeof expr === 'boolean') return expr
  if (typeof expr === 'string') {
    if (expr.startsWith('$') && expr.length > 1 && !expr.includes(' ')) {
      return readPath(state, expr.slice(1))
    }
    if (expr.includes('{{')) return interpolateText(expr, state)
    return expr
  }
  if (Array.isArray(expr)) {
    return expr.map(item => evalExpr(item, state, budget, depth + 1))
  }
  if (typeof expr === 'object') {
    if (typeof expr.ref === 'string') {
      return readPath(state, expr.ref)
    }
    if (typeof expr.op === 'string') {
      budget.ops++
      if (budget.ops > MAX_EVAL_OPS) return null
      if (!isSafeKey(expr.op) || !Object.prototype.hasOwnProperty.call(OPS, expr.op)) {
        return null
      }
      const rawArgs = Array.isArray(expr.args) ? expr.args : []
      // Short-circuit `if` so inactive branches don't burn budget.
      if (expr.op === 'if') {
        const cond = evalExpr(rawArgs[0], state, budget, depth + 1)
        return evalExpr(cond ? rawArgs[1] : rawArgs[2], state, budget, depth + 1)
      }
      const evaluated = rawArgs.map(arg => evalExpr(arg, state, budget, depth + 1))
      return OPS[expr.op](evaluated)
    }
    if (typeof expr.template === 'string') {
      const overrides = Object.create(null)
      let hasOverrides = false
      if (expr.values && typeof expr.values === 'object') {
        for (const [k, v] of Object.entries(expr.values)) {
          if (isSafeKey(k)) {
            overrides[k] = evalExpr(v, state, budget, depth + 1)
            hasOverrides = true
          }
        }
      }
      return interpolateText(expr.template, hasOverrides ? overlayState(state, overrides) : state)
    }
  }
  return expr
}

export function interpolateText(template, state = {}) {
  const source = String(template ?? '')
  let length = source.length
  return source.replace(/\{\{\s*([a-zA-Z0-9_.-]+)\s*\}\}/g, (match, path) => {
    const text = String(readPath(state, path) ?? '')
    length += text.length - match.length
    if (length > MAX_TEXT_LENGTH) throw RangeError('UI template too long')
    return text
  })
}
