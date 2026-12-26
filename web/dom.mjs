export const $ = selector => document.querySelector(selector)
export function setText(node, text) {
  if (node.textContent !== text) node.textContent = text
}

export function el(tag, cls = '', text = '') {
  const node = document.createElement(tag)
  node.className = cls
  node.textContent = text
  return node
}

const glyphs = {
  link: 'M10 13a4 4 0 0 0 6 .4l3.6-3.6a4.1 4.1 0 0 0-5.8-5.9l-2.1 2M14 11a4 4 0 0 0-6-.4l-3.6 3.6a4.1 4.1 0 0 0 5.8 5.9l2.1-2',
  bank: 'M3 9h18v-2L12 3 3 7ZM6 12v5m6-5v5m6-5v5M3 20h18',
  cloud: 'M7 18a5 5 0 0 1-.9-9.9A6.5 6.5 0 0 1 18.5 10a4 4 0 0 1-.5 8Z',
  bookmark: 'M5 20V5q0-2 2-2h10q2 0 2 2v15l-7-4-7 4Z',
  monitor: 'M4 4h16q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V6q0-2 2-2ZM9 21h6m-3-4v4',
  sun: 'M16 12a4 4 0 1 1-8 0 4 4 0 1 1 8 0ZM12 2v2m7-1-2 3m5 6h-2m-1 7-2-2m-5 5v-2m-7-1 2-2m-5-5h2m1-7 2 2',
  moon: 'M21 14A9.1 9.1 0 0 1 10 3a9.1 9.1 0 1 0 11 11Z',
  chat: 'M6 18.5C-1 13.5 3 3.8 12 3.8c5.5 0 9.5 3.5 9.5 8.2 0 5.6-6.6 9.6-13.2 7.5L3.6 21 5 17.6',
  notes: 'M7 7H5q-2 0-2 2v10q0 2 2 2h13q3 0 3-3V5q0-2-2-2H9Q7 3 7 5v14q0 2-2 2m6-14h6m-6 4h3',
  task: 'M7 4h10q3 0 3 3v10q0 3-3 3H7q-3 0-3-3V7q0-3 3-3m1 9 3 3 5-7',
  agent: 'M7 11q0-8 6.1-8 6 0 6 8c3 3 3 7 .1 7q-1 4-4 2-2 2-4 0-3 2-4-2-3 0-.2-7ZM6 4q-3 2-3 7-4 6 0 7',
  apps: 'm6 3 4 4-4 4-4-4zM17 3a4 4 0 1 1 0 8 4 4 0 0 1 0-8M3 17a4 4 0 1 0 8 0 4 4 0 1 0-8 0m12-3h6v7h-6z',
  download: 'M8 7H6q-2 0-2 2v9q0 2 2 2h12q2 0 2-2V9q0-2-2-2h-2M12 2v13m-4-4 4 4 4-4',
  pencil: 'M3 21l1-5L17 3a3 3 0 0 1 4 4L8 20zM15 5l4 4',
  mail: 'M5 4h14q3 0 3 3v10q0 3-3 3H5q-3 0-3-3V7q0-3 3-3M3 6l9 8 9-8M3 18l6-6m6 0 6 6',
  fingerprint: 'M4 8q7-10 16-2M4 17C1 6 16 2 19 12l1 3M8 21C1 7 16 6 16 13q0 3 3 5M12 22c-5-10 0-12 0-8q0 4 4 7',
  calendar: 'M5 4h14q2 0 2 2v13q0 2-2 2H5q-2 0-2-2V6q0-2 2-2M3 9h18M8 2v4m8-4v4M8 13h.2m3.8 0h.2m3.8 0h.2M8 17h.2m3.8 0h.2',
  panel: 'M5 4h14q2 0 2 2v12q0 2-2 2H5q-2 0-2-2V6q0-2 2-2M9 4v16',
  more: 'M5 12h.1m6.9 0h.1m6.9 0h.1',
  diagonal: 'M6 18 18 6M7 6h11v11',
  search: 'M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0M15 15l6 6',
  edit: 'M12 4H5q-2 0-2 2v13q0 2 2 2h13q2 0 2-2v-7M10 11l9-9 3 3-9 9-4 1z',
  play: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M10 8.5l5.5 3.5-5.5 3.5z',
  list: 'M8 6h13M8 12h13M8 18h13M3 6h.3M3 12h.3M3 18h.3',
  blocks: 'M4 4h6v6H4zM4 14h6v6H4zM14 14h6v6h-6zM14 7h6M17 4v6',
  folder: 'M3 17V6q0-2 2-2h5l2 3h7q2 0 2 2v1M3 19h16l3-9H6z',
  refresh: 'M20 10a8 8 0 0 0-14-3L3 10m0-6v6h6m-5 4a8 8 0 0 0 14 3l3-3m0 6v-6h-6',
  chevron: 'm6 9 6 6 6-6',
  down: 'M12 4v16m-7-7 7 7 7-7',
  up: 'M12 20V4m-7 7 7-7 7 7',
  plus: 'M12 4v16M4 12h16',
  x: 'm6 6 12 12M6 18 18 6',
  stop: 'M6 6h12v12H6z',
  shield: 'm12 2 8 3v6c0 6-8 11-8 11s-8-5-8-11V5zM8.5 11.5l2.5 2.5 5-5',
  meter: 'M4 18a9 9 0 1 1 16 0M12 13l4-5M13 13a1 1 0 1 1-2 0 1 1 0 1 1 2 0',
  copy: 'M8 10q0-2 2-2h9q2 0 2 2v9q0 2-2 2h-9q-2 0-2-2zM3 16V5q0-2 2-2h11',
  atom: 'M16 12c0 13-8 13-8 0s8-13 8 0zM12 8c13 0 13 8 0 8S-1 8 12 8z',
  file: 'M5 3h9l5 5v13H5zM13 3v6h6m-10 4h6m-6 4h4',
  terminal: 'M3 4h18v16H3zM7 9l3 3-3 3m6 0h4',
  check: 'm5 12 4.5 4.5L19 7',
  alert: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 7v6m0 3v.5',
  wrench: 'M21 6l-4 4-3-3 4-4a6 6 0 0 0-8 7l-7 7a3 3 0 0 0 4 4l7-7a6 6 0 0 0 7-8',
  trash: 'M4 7h16M9 7V4h6v3M7 7l1 13h8l1-13M10 11v6M14 11v6',
  memory: 'M6 4h12q2 0 2 2v14l-8-4-8 4V6q0-2 2-2z',
  globe: 'M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20M2 12h20M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10',
  settings: 'M4 7h4m4 0h8M4 17h10m4 0h2M8 7a2 2 0 1 0 4 0 2 2 0 1 0-4 0M14 17a2 2 0 1 0 4 0 2 2 0 1 0-4 0',
  arrowLeft: 'M19 12H5m6-6-6 6 6 6',
}
export function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('viewBox', '0 0 24 24')
  svg.setAttribute('aria-hidden', 'true')
  svg.classList.add(name)
  const path = document.createElementNS(svg.namespaceURI, 'path')
  path.setAttribute('d', glyphs[name])
  svg.append(path)
  return svg
}

export function button(label, action, cls = '', glyph) {
  const node = el('button', cls, label)
  node.onclick = action
  if (glyph) node.prepend(icon(glyph))
  return node
}

// Reuse unchanged rows, including focus, disclosure state and pending actions.
// Each call supplies the visible fields that determine the contents of a row.
export function keyedList(root) {
  let previous = new Map()
  return draw => {
    const next = new Map()
    let cursor = root.firstChild
    draw((key, fields, create) => {
      const old = previous.get(key)
      const same = old?.node.parentNode === root && fields.length === old.fields.length &&
        fields.every((v, i) => old.fields[i] === v)
      const node = same ? old.node : create()
      next.set(key, { node, fields })
      if (node === cursor) cursor = cursor.nextSibling
      else root.insertBefore(node, cursor)
    })
    while (cursor) {
      const stale = cursor
      cursor = cursor.nextSibling
      stale.remove()
    }
    previous = next
  }
}

const reduced = globalThis.matchMedia?.('(prefers-reduced-motion: reduce)')
export const motionAllowed = () => !document.hidden && !reduced?.matches

function move(node, dx, dy = 0, duration = 300) {
  if ((!dx && !dy) || !node.animate) return
  node.animate([{ transform: `translate(${dx}px,${dy}px)` }, { transform: 'none' }],
    { id: 'move', composite: 'add', duration, easing: 'cubic-bezier(.22,1,.36,1)' })
}

// Reflow the chat once. Moving the visible panes avoids laying out every
// message and resizing embedded widgets on each frame of a drawer transition.
export function toggleDrawer(name, open) {
  const classes = document.body.classList
  if (classes.contains(name) === open) return
  const stage = $('main')
  const from = motionAllowed() && stage.animate && stage.getBoundingClientRect()
  classes.toggle(name, open)
  if (!from) return
  const to = stage.getBoundingClientRect()
  const left = from.left - to.left, right = from.right - to.right
  if (!left && !right) return
  for (const sel of ['#scroll', 'footer', '#portrait']) move($(sel), (left + right) / 2)
  move($('#chatToggle'), left)
  move($('.headerRight'), right)
}

// Only animate a deliberate navigation or selection. The control is live from frame one.
export function reveal(node, from = 'perspective(640px) rotateX(-4deg) translateY(6px)', duration = 220) {
  if (!motionAllowed() || !node.animate) return
  node.getAnimations().find(a => a.id === 'reveal')?.cancel()
  node.animate([{ opacity: .6, transform: from }, { opacity: 1, transform: 'none' }],
    { id: 'reveal', duration, easing: 'cubic-bezier(.2,.8,.2,1)' })
}

export function dissolve(target, spread = false) {
  if (!target || !motionAllowed()) return
  const r = target.getBoundingClientRect()
  if (!r.width) return
  $('.particles')?.remove()
  const burst = el('div', spread ? 'particles dust' : 'particles')
  burst.setAttribute('aria-hidden', 'true')
  burst.style.left = (r.x + r.width / 2) + 'px'
  burst.style.top = (r.y + Math.min(r.height / 2, 52)) + 'px'
  for (let i = 0; i < 10; i++) {
    const dot = el('i')
    if (spread) {
      dot.style.left = (4.5 - i) * r.width / 12 + 'px'
      dot.style.animationDelay = i * 15 + 'ms'
    }
    const angle = i * Math.PI / 5, distance = 22 + (i * 13) % 29
    dot.style.setProperty('--x', Math.round(Math.cos(angle) * distance) + 'px')
    dot.style.setProperty('--y', Math.round(Math.sin(angle) * distance * .7 - 12) + 'px')
    burst.append(dot)
  }
  // A modal is above body regardless of z-index.
  const host = target.closest('dialog[open]') || document.body
  host.append(burst)
  Promise.allSettled(burst.getAnimations({ subtree: true }).map(a => a.finished)).then(() => burst.remove())
}

// Only retire a persisted row after acknowledgement. A closed sheet, cancelled
// animation or a change to reduced motion must never block the actual removal.
export async function erase(node) {
  if (!node?.isConnected) return
  const height = node.offsetHeight
  if (!motionAllowed() || !height || node.closest('[inert]')) return node.remove()
  const viewport = node.closest('.settingsContent, #sessions, #profileContent')
  const scrollable = viewport && viewport.scrollHeight - viewport.clientHeight > height + 16
  dissolve(node, true)
  node.inert = true
  node.classList.add('erasing')
  // Short sheets shrink with their contents. In a long list move just the
  // visible neighbours, keeping all layout reads together before animating.
  if (scrollable) node.style.animationName = 'erase'
  else node.style.setProperty('--row-height', height + 'px')
  const animation = node.getAnimations().find(a => a.animationName === (scrollable ? 'erase' : 'collapse-row'))
  await animation?.finished.catch(() => {})
  if (!scrollable || !node.isConnected || !motionAllowed()) return node.remove()
  const nearby = []
  for (const direction of ['previousElementSibling', 'nextElementSibling']) {
    for (let row = node[direction]; row; row = row[direction]) {
      const r = row.getBoundingClientRect()
      if (r.bottom < -height || r.top > innerHeight + height) break
      nearby.push([row, r.top])
    }
  }
  node.remove()
  const offsets = nearby.map(([row, y]) => y - row.getBoundingClientRect().top)
  nearby.forEach(([row], i) => move(row, 0, offsets[i], 180))
}

reduced?.addEventListener('change', () => {
  if (reduced.matches) {
    for (const a of document.getAnimations()) if (a.id === 'reveal' || a.id === 'move') a.cancel()
    document.activeViewTransition?.skipTransition()
  }
})
