// Action & task management components: button, suggestion, checklist, steps
function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

export function registerActionComponents(registry) {
  registry.register('button', (spec, ctx) => {
    const variant = ['primary', 'secondary', 'ghost'].includes(spec.variant) ? spec.variant : 'primary'
    const btn = el('button', `xg-btn xg-btn-${variant}`)
    btn.type = 'button'
    btn.onclick = () => ctx.dispatch(spec.action)
    return {
      node: btn,
      update() {
        btn.textContent = String(ctx.eval(spec.label) ?? '操作')
        btn.disabled = Boolean(spec.disabled && ctx.eval(spec.disabled))
      },
    }
  })

  registry.register('suggestion', (spec, ctx) => {
    const btn = el('button', 'xg-suggestion')
    btn.type = 'button'
    btn.onclick = () => ctx.dispatch({
      type: 'fill_prompt',
      template: spec.prompt ?? spec.draft ?? spec.label ?? '',
      vars: spec.vars,
    })
    return {
      node: btn,
      update() {
        btn.textContent = String(ctx.eval(spec.label ?? spec.prompt) ?? '')
      },
    }
  })

  registry.register('checklist', (spec, ctx) => {
    const key = spec.id || 'checklist'
    const items = Array.isArray(spec.items) ? spec.items : []
    const node = el('div', 'xg-checklist')
    const head = el('div', 'xg-checklist-head')
    const title = el('strong', '', String(spec.title ?? '核对清单'))
    const badge = el('span', 'xg-badge xg-tone-info')
    head.append(title, badge)
    const list = el('div', 'xg-checklist-items')

    const rows = items.map((item, idx) => {
      const id = String(item?.id ?? `item-${idx}`)
      const row = el('label', 'xg-check-row')
      const box = document.createElement('input')
      box.type = 'checkbox'
      box.onchange = () => {
        const cur = Array.isArray(ctx.getState()[key]) ? [...ctx.getState()[key]] : []
        const next = box.checked
          ? (cur.includes(id) ? cur : [...cur, id])
          : cur.filter(v => v !== id)
        ctx.setState(key, next)
      }
      const textWrap = el('span', 'xg-check-copy')
      textWrap.append(el('span', 'xg-check-label', String(item?.label ?? id)))
      if (item?.note) textWrap.append(el('small', 'xg-check-note', String(item.note)))
      row.append(box, textWrap)
      list.append(row)
      return { id, box, row }
    })
    node.append(head, list)

    return {
      node,
      update(state) {
        const checked = Array.isArray(state[key]) ? state[key] : []
        const set = new Set(checked)
        for (const r of rows) {
          const on = set.has(r.id)
          if (r.box.checked !== on) r.box.checked = on
          r.row.classList.toggle('done', on)
        }
        badge.textContent = `${set.size} / ${rows.length}`
      },
    }
  })

  registry.register('steps', (spec, ctx) => {
    const node = el('div', 'xg-steps')
    if (spec.title) node.append(el('div', 'xg-chart-title', String(spec.title)))
    const list = el('ol', 'xg-steps-list')
    const items = Array.isArray(spec.items) ? spec.items : []
    const rendered = items.map((item, idx) => {
      const li = el('li', 'xg-step-item')
      const marker = el('span', 'xg-step-num', String(idx + 1))
      const body = el('div', 'xg-step-body')
      body.append(el('strong', '', String(item?.title ?? `步骤 ${idx + 1}`)))
      if (item?.description) body.append(el('small', '', String(item.description)))
      li.append(marker, body)
      list.append(li)
      return { li, item, idx }
    })
    node.append(list)

    return {
      node,
      update() {
        const currentIdx = spec.current != null ? Number(ctx.eval(spec.current)) : null
        for (const { li, item, idx } of rendered) {
          const status = item?.status || (currentIdx == null ? 'pending'
            : idx < currentIdx ? 'done' : idx === currentIdx ? 'active' : 'pending')
          li.className = `xg-step-item xg-step-${status}`
        }
      },
    }
  })
}
