// Strictly allowlisted host action boundary for declarative `xg-ui` components.
// Model-generated buttons can ONLY mutate local UI state or populate a user prompt draft.
// They can NEVER execute tools, approve calls, mutate memories, or auto-send prompts.
import { evalExpr, interpolateText } from './eval.mjs'

const ALLOWED_ACTIONS = new Set(['set_state', 'reset_state', 'fill_prompt', 'queue_draft'])

function buildTemplateScope(action, state) {
  const scope = { ...state }
  if (action?.vars && typeof action.vars === 'object') {
    for (const [k, expr] of Object.entries(action.vars)) {
      if (k !== '__proto__' && k !== 'constructor' && k !== 'prototype') {
        scope[k] = evalExpr(expr, state)
      }
    }
  }
  return scope
}

export function runUiAction(action, { store, scopeKey, defaults, host }) {
  if (!action || typeof action !== 'object' || !ALLOWED_ACTIONS.has(action.type)) {
    return { ok: false, blocked: true }
  }
  const current = store.get(scopeKey)
  switch (action.type) {
    case 'set_state': {
      if (action.values && typeof action.values === 'object') {
        const evaluated = {}
        for (const [k, v] of Object.entries(action.values)) {
          evaluated[k] = evalExpr(v, current)
        }
        store.patch(scopeKey, evaluated)
        return { ok: true }
      }
      if (typeof action.key === 'string' && action.key) {
        store.set(scopeKey, action.key, evalExpr(action.value, current))
        return { ok: true }
      }
      return { ok: false, blocked: false }
    }
    case 'reset_state':
      store.reset(scopeKey, defaults || {}, action.keys)
      return { ok: true }
    case 'fill_prompt':
    case 'queue_draft': {
      const scope = buildTemplateScope(action, current)
      const raw = action.template ?? action.prompt ?? action.text ?? ''
      const text = interpolateText(raw, scope).trim()
      if (!text) return { ok: false, blocked: false }
      host?.onDraft?.(text, action.type === 'queue_draft' ? 'queue' : 'fill')
      return { ok: true, text }
    }
    default:
      return { ok: false, blocked: true }
  }
}
