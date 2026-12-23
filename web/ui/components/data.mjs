// Data display components: table, bar_chart, line_chart (pure DOM + inline SVG, zero external deps)
const SVG_NS = 'http://www.w3.org/2000/svg'
const PALETTE = ['#336af5', '#208164', '#d97706', '#7c3aed', '#dc2626', '#0891b2']

function el(tag, cls = '', text = '') {
  const n = document.createElement(tag)
  if (cls) n.className = cls
  if (text) n.textContent = text
  return n
}

function svgEl(tag, attrs = {}) {
  const n = document.createElementNS(SVG_NS, tag)
  for (const [k, v] of Object.entries(attrs)) n.setAttribute(k, String(v))
  return n
}

const color = (value, i) => typeof value === 'string' && /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.test(value)
  ? value : PALETTE[i % PALETTE.length]

function numeric(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}

function fmtNum(v, unit = '') {
  const n = Number(v)
  const base = Number.isFinite(n) ? n.toLocaleString('zh-CN', { maximumFractionDigits: 2 }) : String(v ?? '')
  return unit ? `${base}${unit}` : base
}

export function registerDataComponents(registry) {
  registry.register('table', (spec, ctx) => {
    const wrap = el('div', 'xg-table-wrap')
    const caption = el('div', 'xg-table-caption')
    const table = el('table', 'xg-table')
    const thead = el('thead')
    const tbody = el('tbody')
    table.append(thead, tbody)
    wrap.append(caption, table)

    const columns = Array.isArray(spec.columns)
      ? spec.columns.map(c => (typeof c === 'string' ? { key: c, label: c } : c))
      : []
    let sortKey = null
    let sortDir = 'asc'

    const sync = () => {
      const cap = spec.caption != null ? String(ctx.eval(spec.caption) ?? '') : ''
      caption.textContent = cap
      caption.hidden = !cap

      const rawRows = ctx.eval(spec.rows)
      if (Array.isArray(rawRows) && (rawRows.length > 500 || columns.length > 32 || rawRows.length * columns.length > 2000)) {
        throw Error('Table exceeds cell limit')
      }
      ctx.reserve(Array.isArray(rawRows) ? rawRows.length * Math.max(1, columns.length) : 0)
      let rows = Array.isArray(rawRows) ? rawRows.map(raw => {
        const row = { ...raw }
        for (const col of columns) row[col.key] = ctx.eval(raw?.[col.key])
        return row
      }) : []
      if (spec.filterBy && typeof spec.filterBy === 'object') {
        const needle = String(ctx.eval(spec.filterBy.value) ?? '').trim().toLowerCase()
        const field = spec.filterBy.key
        if (needle && needle !== 'all') {
          rows = rows.filter(r => {
            if (field) return String(r?.[field] ?? '').toLowerCase().includes(needle)
            return columns.some(col => String(r?.[col.key] ?? '').toLowerCase().includes(needle))
          })
        }
      }
      if (sortKey) {
        const mul = sortDir === 'desc' ? -1 : 1
        rows.sort((a, b) => {
          const av = a?.[sortKey]
          const bv = b?.[sortKey]
          if (typeof av === 'number' && typeof bv === 'number') return (av - bv) * mul
          return String(av ?? '').localeCompare(String(bv ?? ''), 'zh-CN', { numeric: true }) * mul
        })
      }

      thead.replaceChildren()
      const headRow = el('tr')
      for (const col of columns) {
        const th = el('th')
        if (col.align) th.style.textAlign = col.align
        if (spec.sortable) {
          const b = el('button', 'xg-sort-btn', col.label + (sortKey === col.key ? (sortDir === 'asc' ? ' ↑' : ' ↓') : ''))
          b.type = 'button'
          b.onclick = () => {
            if (sortKey === col.key) sortDir = sortDir === 'asc' ? 'desc' : 'asc'
            else { sortKey = col.key; sortDir = 'asc' }
            sync()
          }
          th.append(b)
        } else {
          th.textContent = col.label ?? col.key
        }
        headRow.append(th)
      }
      thead.append(headRow)

      tbody.replaceChildren()
      if (!rows.length) {
        const tr = el('tr')
        const td = el('td', 'xg-empty-cell', spec.emptyText || '暂无数据')
        td.setAttribute('colspan', String(Math.max(1, columns.length)))
        tr.append(td)
        tbody.append(tr)
        return
      }
      const selectedVal = spec.selectId ? ctx.getState()[spec.selectId] : null
      for (const [idx, row] of rows.entries()) {
        const tr = el('tr')
        const rowId = row?.id ?? row?.[columns[0]?.key] ?? idx
        if (spec.selectId) {
          tr.classList.add('xg-selectable')
          if (selectedVal != null && selectedVal === rowId) tr.classList.add('selected')
          tr.onclick = () => ctx.setState(spec.selectId, rowId)
        }
        for (const col of columns) {
          const td = el('td')
          if (col.align) td.style.textAlign = col.align
          const v = row?.[col.key]
          td.textContent = typeof v === 'number' ? v.toLocaleString('zh-CN') : String(v ?? '')
          tr.append(td)
        }
        tbody.append(tr)
      }
    }
    return { node: wrap, update: sync }
  })

  registry.register('bar_chart', (spec, ctx) => {
    const wrap = el('div', 'xg-chart xg-bar-chart')
    const title = el('div', 'xg-chart-title')
    const bars = el('div', 'xg-bars')
    wrap.append(title, bars)

    return {
      node: wrap,
      update() {
        const t = spec.title != null ? String(ctx.eval(spec.title) ?? '') : ''
        title.textContent = t
        title.hidden = !t
        const raw = ctx.eval(spec.data)
        const items = Array.isArray(raw) ? raw : []
        const unit = spec.unit != null ? String(ctx.eval(spec.unit) ?? '') : ''
        if (items.length > 200) throw Error('Too many bars')
        ctx.reserve(items.length)
        const vals = items.map(it => numeric(ctx.eval(it?.value)))
        const signed = vals.some(v => v < 0)
        const explicitMax = numeric(ctx.eval(spec.max))
        const maxVal = Math.max(0.0001, explicitMax != null && explicitMax > 0 ? explicitMax : Math.max(...vals.map(v => Math.abs(v ?? 0)), 1))
        bars.replaceChildren()
        for (const [i, item] of items.entries()) {
          const val = vals[i]
          const pct = Math.max(0, Math.min(100, (Math.abs(val) / maxVal) * 100))
          const row = el('div', 'xg-bar-row')
          const lbl = el('span', 'xg-bar-label', String(ctx.eval(item?.label) ?? `#${i + 1}`))
          const track = el('div', 'xg-bar-track')
          const fill = el('div', 'xg-bar-fill')
          track.classList.toggle('signed', signed)
          fill.style.width = `${(signed ? pct / 2 : pct).toFixed(2)}%`
          fill.style.marginLeft = signed ? (val < 0 ? 50 - pct / 2 : 50) + '%' : '0%'
          fill.style.backgroundColor = color(item?.color, i)
          track.append(fill)
          const num = el('span', 'xg-bar-val', val == null ? '—' : fmtNum(val, unit))
          row.append(lbl, track, num)
          bars.append(row)
        }
        if (!items.length) bars.append(el('div', 'xg-empty-cell', '暂无图表数据'))
      },
    }
  })

  registry.register('line_chart', (spec, ctx) => {
    const wrap = el('div', 'xg-chart xg-line-chart')
    const title = el('div', 'xg-chart-title')
    const stage = el('div', 'xg-line-stage')
    const legend = el('div', 'xg-line-legend')
    wrap.append(title, stage, legend)

    return {
      node: wrap,
      update() {
        const t = spec.title != null ? String(ctx.eval(spec.title) ?? '') : ''
        title.textContent = t
        title.hidden = !t
        const unit = spec.unit != null ? String(ctx.eval(spec.unit) ?? '') : ''

        let seriesList = []
        if (spec.series != null) {
          const evaluated = ctx.eval(spec.series)
          if (Array.isArray(evaluated)) {
            if (evaluated.length > 12) throw Error('Too many series')
            seriesList = evaluated.map((s, idx) => ({
              name: String(ctx.eval(s?.name) ?? `系列 ${idx + 1}`),
              color: color(s?.color, idx),
              data: ctx.eval(s?.data) ?? [],
            }))
          }
        } else {
          const evaluated = ctx.eval(spec.data)
          if (Array.isArray(evaluated)) {
            seriesList = [{ name: t || '趋势', color: PALETTE[0], data: evaluated }]
          }
        }

        // All series use the same categorical axis. Missing values break a line.
        const labels = []
        const xKey = spec.xKey || 'label'
        const yKey = spec.yKey || 'value'
        const known = new Set()
        const count = seriesList.reduce((n, s) => n + s.data.length, 0)
        if (!Number.isFinite(count) || count > 500) throw Error('Too many points')
        ctx.reserve(count)
        const allVals = []
        for (const s of seriesList) {
          s.points = new Map()
          for (const [i, p] of s.data.entries()) {
            const label = String(ctx.eval(p?.[xKey] ?? p?.x ?? i + 1))
            if (!known.has(label)) {
              known.add(label)
              labels.push(label)
            }
            if (s.points.has(label)) throw Error('Duplicate label')
            const v = numeric(ctx.eval(p?.[yKey] ?? p?.y))
            s.points.set(label, v)
            if (v != null) allVals.push(v)
          }
        }
        stage.replaceChildren()
        legend.replaceChildren()
        if (!allVals.length) {
          stage.append(el('div', 'xg-empty-cell', '暂无折线数据'))
          legend.hidden = true
          return
        }

        const W = 440
        const H = Math.max(120, Math.min(280, Number(spec.height) || 170))
        const padL = 44, padR = 16, padT = 16, padB = 28
        const plotW = W - padL - padR
        const plotH = H - padT - padB
        const xAt = i => padL + plotW * (labels.length === 1 ? .5 : i / (labels.length - 1))
        const minY = Math.min(...allVals, 0)
        const maxY = Math.max(...allVals, minY + 1)
        const spanY = maxY - minY || 1

        const svg = svgEl('svg', { viewBox: `0 0 ${W} ${H}`, class: 'xg-line-svg', role: 'img', 'aria-label': t || '折线图' })

        // Horizontal gridlines & Y ticks
        for (let g = 0; g <= 3; g++) {
          const y = padT + (plotH * g) / 3
          const tickVal = maxY - (spanY * g) / 3
          svg.append(svgEl('line', { x1: padL, y1: y.toFixed(1), x2: W - padR, y2: y.toFixed(1), class: 'xg-grid-line' }))
          const lbl = svgEl('text', { x: padL - 6, y: (y + 3).toFixed(1), 'text-anchor': 'end', class: 'xg-axis-text' })
          lbl.textContent = fmtNum(Math.round(tickVal * 10) / 10)
          svg.append(lbl)
        }

        // X axis labels (bounded to <= 6 labels to prevent overlap)
        const step = Math.max(1, Math.ceil(labels.length / 6))
        for (let i = 0; i < labels.length; i += step) {
          const x = xAt(i)
          const lbl = svgEl('text', { x: x.toFixed(1), y: H - 6, 'text-anchor': 'middle', class: 'xg-axis-text' })
          lbl.textContent = labels[i].slice(0, 10)
          svg.append(lbl)
        }

        for (const s of seriesList) {
          const pts = []
          let line = []
          const flush = () => {
            if (line.length > 1) svg.append(svgEl('polyline', { fill: 'none', stroke: s.color, 'stroke-width': 2.2, points: line.join(' ') }))
            line = []
          }
          for (const [i, label] of labels.entries()) {
            const v = s.points.get(label)
            if (v == null) { flush(); continue }
            const x = xAt(i)
            const y = padT + plotH - ((v - minY) / spanY) * plotH
            line.push(`${x.toFixed(1)},${y.toFixed(1)}`)
            pts.push({ x, y, v, label })
          }
          flush()
          for (const p of pts) {
            const dot = svgEl('circle', { cx: p.x.toFixed(1), cy: p.y.toFixed(1), r: 3.3, fill: s.color, class: 'xg-line-dot' })
            const tip = svgEl('title')
            tip.textContent = `${s.name} · ${p.label}: ${fmtNum(p.v, unit)}`
            dot.append(tip)
            svg.append(dot)
          }
          if (seriesList.length > 1) {
            const item = el('span', 'xg-legend-item')
            const swatch = el('i')
            swatch.style.background = s.color
            item.append(swatch, s.name)
            legend.append(item)
          }
        }
        legend.hidden = seriesList.length <= 1
        stage.append(svg)
      },
    }
  })
}
