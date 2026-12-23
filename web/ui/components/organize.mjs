// Organization & comparison components: tabs, accordion, diff, compare
function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

// Simple bounded LCS line diff (zero dependencies, safe on large inputs).
function computeLineDiff(beforeText, afterText) {
  const a = String(beforeText ?? '').split('\n').slice(0, 200)
  const b = String(afterText ?? '').split('\n').slice(0, 200)
  const m = a.length, n = b.length
  const dp = Array.from({ length: m + 1 }, () => new Uint16Array(n + 1))
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1])
    }
  }
  const out = []
  let i = 0, j = 0
  while (i < m && j < n) {
    if (a[i] === b[j]) { out.push({ kind: 'same', line: a[i] }); i++; j++ }
    else if (dp[i + 1][j] >= dp[i][j + 1]) { out.push({ kind: 'del', line: a[i] }); i++ }
    else { out.push({ kind: 'add', line: b[j] }); j++ }
  }
  while (i < m) out.push({ kind: 'del', line: a[i++] })
  while (j < n) out.push({ kind: 'add', line: b[j++] })
  return out
}

export function registerOrganizeComponents(registry) {
  registry.register('tabs', (spec, ctx) => {
    const key = spec.id || 'tabs'
    const tabs = Array.isArray(spec.tabs) ? spec.tabs : []
    const node = el('div', 'xg-tabs')
    const bar = el('div', 'xg-tab-bar')
    bar.setAttribute('role', 'tablist')
    const panels = el('div', 'xg-tab-panels')

    const entries = tabs.map((tab, idx) => {
      const id = String(tab?.id ?? `tab-${idx}`)
      const btn = el('button', 'xg-tab-btn', String(tab?.label ?? id))
      btn.type = 'button'
      btn.setAttribute('role', 'tab')
      btn.onclick = () => ctx.setState(key, id)
      bar.append(btn)

      const panel = el('div', 'xg-tab-panel')
      panel.setAttribute('role', 'tabpanel')
      ctx.renderChildren(tab?.children, panel)
      panels.append(panel)
      return { id, btn, panel }
    })
    node.append(bar, panels)

    return {
      node,
      update(state) {
        const activeId = state[key] ?? entries[0]?.id
        for (const e of entries) {
          const on = e.id === activeId
          e.btn.classList.toggle('active', on)
          e.btn.setAttribute('aria-selected', String(on))
          e.panel.hidden = !on
        }
      },
    }
  })

  registry.register('accordion', (spec, ctx) => {
    const node = el('div', 'xg-accordion')
    const items = Array.isArray(spec.items) ? spec.items : []
    for (const [idx, item] of items.entries()) {
      const det = document.createElement('details')
      det.className = 'xg-acc-item'
      det.open = Boolean(item?.open)
      const sum = el('summary', 'xg-acc-head')
      sum.append(el('span', 'xg-acc-title', String(item?.title ?? `第 ${idx + 1} 项`)))
      if (item?.summary) sum.append(el('small', 'xg-acc-summary', String(item.summary)))
      const body = el('div', 'xg-acc-body')
      ctx.renderChildren(item?.children, body)
      det.append(sum, body)
      node.append(det)
    }
    return node
  })

  registry.register('diff', (spec, ctx) => {
    const node = el('div', 'xg-diff')
    const head = el('div', 'xg-diff-head')
    const body = el('pre', 'xg-diff-body')
    node.append(head, body)
    return {
      node,
      update() {
        const title = spec.title != null ? String(ctx.eval(spec.title) ?? '') : '变更对比'
        const beforeLbl = spec.beforeLabel || '修改前'
        const afterLbl = spec.afterLabel || '修改后'
        head.replaceChildren(
          el('strong', '', title),
          el('small', '', `${beforeLbl} → ${afterLbl}`),
        )
        const lines = computeLineDiff(ctx.eval(spec.before), ctx.eval(spec.after))
        ctx.reserve(lines.length)
        body.replaceChildren()
        for (const row of lines) {
          const prefix = row.kind === 'add' ? '+ ' : row.kind === 'del' ? '- ' : '  '
          body.append(el('div', `xg-diff-line xg-diff-${row.kind}`, prefix + row.line))
        }
      },
    }
  })

  registry.register('compare', (spec, ctx) => {
    const node = el('div', 'xg-compare')
    if (spec.title) node.append(el('div', 'xg-chart-title', String(spec.title)))
    const grid = el('div', 'xg-compare-grid')
    const options = Array.isArray(spec.options) ? spec.options : []
    const cards = options.map((opt, idx) => {
      const id = String(opt?.id ?? `opt-${idx}`)
      const card = el('div', 'xg-compare-card')
      const head = el('div', 'xg-compare-head')
      head.append(el('strong', '', String(opt?.title ?? id)))
      if (opt?.recommended) head.append(el('span', 'xg-badge xg-tone-success', opt.badge || '推荐'))
      else if (opt?.badge) head.append(el('span', 'xg-badge xg-tone-info', String(opt.badge)))
      card.append(head)
      if (opt?.summary) card.append(el('p', 'xg-text xg-text-muted', String(opt.summary)))
      if (Array.isArray(opt?.metrics) && opt.metrics.length) {
        const ml = el('div', 'xg-compare-metrics')
        for (const m of opt.metrics) {
          if (!m || typeof m !== 'object') continue
          ml.append(el('span', '', `${m.label ?? ''}: ${m.value ?? ''}`))
        }
        card.append(ml)
      }
      if (Array.isArray(opt?.pros) && opt.pros.length) {
        const ul = el('ul', 'xg-pros')
        for (const p of opt.pros) ul.append(el('li', '', `+ ${p}`))
        card.append(ul)
      }
      if (Array.isArray(opt?.cons) && opt.cons.length) {
        const ul = el('ul', 'xg-cons')
        for (const c of opt.cons) ul.append(el('li', '', `- ${c}`))
        card.append(ul)
      }
      ctx.renderChildren(opt?.children, card)
      if (spec.selectId) {
        const pick = el('button', 'xg-btn xg-btn-secondary', '选择此方案')
        pick.type = 'button'
        pick.onclick = () => ctx.setState(spec.selectId, id)
        card.append(pick)
        return { id, card, pick }
      }
      grid.append(card)
      return { id, card, pick: null }
    })
    for (const c of cards) if (!c.card.parentNode) grid.append(c.card)
    node.append(grid)

    return {
      node,
      update(state) {
        if (!spec.selectId) return
        const chosen = state[spec.selectId]
        for (const c of cards) {
          const on = c.id === chosen
          c.card.classList.toggle('selected', on)
          if (c.pick) {
            c.pick.textContent = on ? '已选择' : '选择此方案'
            c.pick.className = on ? 'xg-btn xg-btn-primary' : 'xg-btn xg-btn-secondary'
          }
        }
      },
    }
  })
}
