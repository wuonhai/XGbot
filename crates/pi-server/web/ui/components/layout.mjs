// Layout components: stack, row, grid, divider
function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

export function registerLayoutComponents(registry) {
  registry.register('stack', (spec, ctx) => {
    const node = el('div', 'xg-stack')
    if (spec.gap != null) node.style.gap = `${Math.max(0, Math.min(48, Number(spec.gap) || 10))}px`
    if (spec.align) node.style.alignItems = String(spec.align)
    ctx.renderChildren(spec.children, node)
    return node
  })

  registry.register('row', (spec, ctx) => {
    const node = el('div', 'xg-row')
    if (spec.gap != null) node.style.gap = `${Math.max(0, Math.min(48, Number(spec.gap) || 10))}px`
    if (spec.wrap === false) node.style.flexWrap = 'nowrap'
    if (spec.align) node.style.alignItems = String(spec.align)
    if (spec.justify) node.style.justifyContent = String(spec.justify)
    ctx.renderChildren(spec.children, node)
    return node
  })

  registry.register('grid', (spec, ctx) => {
    const node = el('div', 'xg-grid')
    const cols = Math.max(1, Math.min(4, Math.trunc(Number(spec.columns) || 2)))
    node.setAttribute('data-cols', String(cols))
    if (spec.gap != null) node.style.gap = `${Math.max(0, Math.min(48, Number(spec.gap) || 12))}px`
    ctx.renderChildren(spec.children, node)
    return node
  })

  registry.register('divider', (spec, ctx) => {
    const node = el('div', 'xg-divider')
    const label = el('span', 'xg-divider-label')
    const sync = () => {
      const text = spec.label != null ? String(ctx.eval(spec.label) ?? '') : ''
      label.textContent = text
      label.hidden = !text
    }
    node.append(label)
    return { node, update: sync }
  })
}
