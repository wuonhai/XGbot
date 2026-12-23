// Extensible declarative UI component registry with canonical alias normalization.
import { registerLayoutComponents } from './components/layout.mjs'
import { registerDisplayComponents } from './components/display.mjs'
import { registerDataComponents } from './components/data.mjs'
import { registerInputComponents } from './components/inputs.mjs'
import { registerOrganizeComponents } from './components/organize.mjs'
import { registerActionComponents } from './components/actions.mjs'

export function normalizeType(type) {
  return String(type || '')
    .trim()
    .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
    .replace(/[\s-]+/g, '_')
    .toLowerCase()
}

export class ComponentRegistry {
  constructor() {
    this.map = new Map()
  }

  register(name, factory) {
    this.map.set(normalizeType(name), factory)
    return this
  }

  get(name) {
    return this.map.get(normalizeType(name)) || null
  }

  has(name) {
    return this.map.has(normalizeType(name))
  }

  names() {
    return [...this.map.keys()]
  }
}

export function createDefaultRegistry() {
  const registry = new ComponentRegistry()
  registerLayoutComponents(registry)
  registerDisplayComponents(registry)
  registerDataComponents(registry)
  registerInputComponents(registry)
  registerOrganizeComponents(registry)
  registerActionComponents(registry)
  return registry
}
