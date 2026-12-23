// User input components: slider, select, checkbox, input
// Every control updates state locally without remounting its own input element so focus stays intact.
function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

export function registerInputComponents(registry) {
  registry.register('slider', (spec, ctx) => {
    const key = spec.id || 'slider'
    const min = Number(spec.min ?? 0)
    const max = Number(spec.max ?? 100)
    const step = Number(spec.step ?? 1)
    if (![min, max, step].every(Number.isFinite) || step <= 0 || min > max) throw Error('Invalid slider range')
    // Apply the browser's nearest allowed step before metrics or actions see the value.
    const last = Math.floor((max - min) / step + 1e-9)
    const rule = value => {
      const n = Number(value)
      const offset = Number.isFinite(n) ? Math.round((n - min) / step + 1e-9) : 0
      return Number((min + Math.min(last, Math.max(0, offset)) * step).toPrecision(15))
    }
    if (ctx.constrain) ctx.constrain(key, rule)
    else ctx.store.constrain(ctx.scopeKey, key, rule)
    const unit = spec.unit ? String(spec.unit) : ''

    const node = el('div', 'xg-field xg-slider')
    const head = el('div', 'xg-field-head')
    const label = el('label', 'xg-field-label', String(spec.label ?? key))
    const readout = el('strong', 'xg-slider-val')
    head.append(label, readout)

    const input = document.createElement('input')
    input.type = 'range'
    input.min = String(min)
    input.max = String(max)
    input.step = String(step)
    input.setAttribute('aria-label', String(spec.label ?? key))
    input.oninput = () => {
      const next = Number(input.value)
      if (Number.isFinite(next)) ctx.setState(key, next)
    }

    const bounds = el('div', 'xg-slider-bounds')
    bounds.append(el('span', '', `${min}${unit}`), el('span', '', `${max}${unit}`))
    node.append(head, input, bounds)

    return {
      node,
      update(state) {
        const val = Number(state[key] ?? spec.value ?? min)
        if (input.value !== String(val)) input.value = String(val)
        readout.textContent = spec.showValue === false ? '' : `${val}${unit}`
      },
    }
  })

  registry.register('select', (spec, ctx) => {
    const key = spec.id || 'select'
    const options = (Array.isArray(spec.options) ? spec.options : []).map(o =>
      typeof o === 'object' && o !== null ? { value: o.value, label: String(o.label ?? o.value) } : { value: o, label: String(o) },
    )
    const node = el('div', 'xg-field xg-select')
    if (spec.label) node.append(el('label', 'xg-field-label', String(spec.label)))

    if (spec.variant === 'segmented' || (spec.variant !== 'dropdown' && options.length <= 4)) {
      const group = el('div', 'xg-segmented')
      group.setAttribute('role', 'radiogroup')
      const buttons = options.map(opt => {
        const btn = el('button', 'xg-seg-btn', opt.label)
        btn.type = 'button'
        btn.onclick = () => ctx.setState(key, opt.value)
        group.append(btn)
        return { btn, value: opt.value }
      })
      node.append(group)
      return {
        node,
        update(state) {
          const cur = state[key]
          for (const item of buttons) {
            const on = item.value === cur
            item.btn.classList.toggle('active', on)
            item.btn.setAttribute('aria-pressed', String(on))
          }
        },
      }
    }

    const select = document.createElement('select')
    select.className = 'xg-select-native'
    select.setAttribute('aria-label', String(spec.label ?? key))
    for (const opt of options) {
      const o = document.createElement('option')
      o.value = String(opt.value)
      o.textContent = opt.label
      select.append(o)
    }
    select.onchange = () => {
      const matched = options.find(o => String(o.value) === select.value)
      ctx.setState(key, matched ? matched.value : select.value)
    }
    node.append(select)
    return {
      node,
      update(state) {
        const cur = String(state[key] ?? '')
        if (select.value !== cur) select.value = cur
      },
    }
  })

  registry.register('checkbox', (spec, ctx) => {
    const key = spec.id || 'checkbox'
    const node = el('label', 'xg-checkbox')
    const box = document.createElement('input')
    box.type = 'checkbox'
    box.onchange = () => ctx.setState(key, Boolean(box.checked))
    const copy = el('span', 'xg-checkbox-copy')
    copy.append(el('span', 'xg-checkbox-label', String(spec.label ?? key)))
    if (spec.description) copy.append(el('small', 'xg-checkbox-desc', String(spec.description)))
    node.append(box, copy)
    return {
      node,
      update(state) {
        const checked = Boolean(state[key])
        if (box.checked !== checked) box.checked = checked
      },
    }
  })

  registry.register('input', (spec, ctx) => {
    const key = spec.id || 'input'
    const isNumber = spec.inputType === 'number'
    const node = el('div', 'xg-field xg-input-field')
    if (spec.label) node.append(el('label', 'xg-field-label', String(spec.label)))
    const field = document.createElement('input')
    field.className = 'xg-input'
    field.type = isNumber ? 'number' : 'text'
    if (spec.placeholder) field.placeholder = String(spec.placeholder)
    field.setAttribute('aria-label', String(spec.label ?? key))
    field.oninput = () => {
      const val = isNumber ? (field.value === '' ? '' : Number(field.value)) : field.value
      ctx.setState(key, val)
    }
    node.append(field)
    return {
      node,
      update(state) {
        const val = state[key] ?? ''
        const str = String(val)
        if (field.value !== str) field.value = str
      },
    }
  })
}
