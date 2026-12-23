// Information display components: text, metric, badge, progress
function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

function formatDisplayValue(val) {
  if (val == null) return '—'
  if (typeof val === 'number' && Number.isFinite(val)) return val.toLocaleString('zh-CN')
  return String(val)
}

export function registerDisplayComponents(registry) {
  registry.register('text', (spec, ctx) => {
    const variant = ['heading', 'muted', 'caption', 'code', 'body'].includes(spec.variant)
      ? spec.variant : 'body'
    const tag = variant === 'heading' ? 'h4' : variant === 'code' ? 'code' : 'p'
    const node = el(tag, `xg-text xg-text-${variant}`)
    const expr = spec.content ?? spec.text ?? ''
    return {
      node,
      update() {
        const val = ctx.eval(expr)
        node.textContent = val == null ? '' : String(val)
      },
    }
  })

  registry.register('metric', (spec, ctx) => {
    const node = el('div', 'xg-metric')
    const labelNode = el('div', 'xg-metric-label')
    const valRow = el('div', 'xg-metric-value-row')
    const valNode = el('strong', 'xg-metric-value')
    const unitNode = el('span', 'xg-metric-unit')
    valRow.append(valNode, unitNode)
    const metaNode = el('div', 'xg-metric-meta')
    node.append(labelNode, valRow, metaNode)
    return {
      node,
      update() {
        labelNode.textContent = String(ctx.eval(spec.label) ?? '')
        valNode.textContent = formatDisplayValue(ctx.eval(spec.value))
        const unit = spec.unit != null ? String(ctx.eval(spec.unit) ?? '') : ''
        unitNode.textContent = unit
        unitNode.hidden = !unit
        const delta = spec.delta != null ? String(ctx.eval(spec.delta) ?? '') : ''
        const caption = spec.caption != null ? String(ctx.eval(spec.caption) ?? '') : ''
        const trend = ['up', 'down', 'neutral'].includes(spec.trend) ? spec.trend : ''
        metaNode.className = 'xg-metric-meta' + (trend ? ` xg-trend-${trend}` : '')
        metaNode.textContent = [delta, caption].filter(Boolean).join(' · ')
        metaNode.hidden = !metaNode.textContent
      },
    }
  })

  registry.register('badge', (spec, ctx) => {
    const node = el('span', 'xg-badge')
    return {
      node,
      update() {
        const tone = String(ctx.eval(spec.tone) ?? 'neutral')
        const safeTone = ['neutral', 'info', 'success', 'warning', 'danger'].includes(tone) ? tone : 'neutral'
        node.className = `xg-badge xg-tone-${safeTone}`
        node.textContent = String(ctx.eval(spec.label ?? spec.text) ?? '')
      },
    }
  })

  registry.register('progress', (spec, ctx) => {
    const node = el('div', 'xg-progress')
    const head = el('div', 'xg-progress-head')
    const labelNode = el('span', 'xg-progress-label')
    const pctNode = el('span', 'xg-progress-pct')
    head.append(labelNode, pctNode)
    const track = el('div', 'xg-progress-track')
    const fill = el('div', 'xg-progress-fill')
    track.append(fill)
    node.append(head, track)
    return {
      node,
      update() {
        const val = Number(ctx.eval(spec.value)) || 0
        const max = Math.max(0.0001, Number(ctx.eval(spec.max ?? 100)) || 100)
        const pct = Math.max(0, Math.min(100, (val / max) * 100))
        const label = spec.label != null ? String(ctx.eval(spec.label) ?? '') : ''
        labelNode.textContent = label
        pctNode.textContent = spec.showPercent === false ? `${formatDisplayValue(val)} / ${formatDisplayValue(max)}` : `${Math.round(pct)}%`
        head.hidden = !label && spec.showPercent === false
        const tone = ['info', 'success', 'warning', 'danger'].includes(spec.tone) ? spec.tone : 'info'
        fill.className = `xg-progress-fill xg-tone-${tone}`
        fill.style.width = `${pct.toFixed(1)}%`
      },
    }
  })
}
