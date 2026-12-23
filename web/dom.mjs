export const $ = selector => document.querySelector(selector)
export function el(tag, cls = '', text = '') {
  const node = document.createElement(tag)
  node.className = cls
  node.textContent = text
  return node
}

const glyphs = {
  panel: 'M3 4h18v16H3zM10 4v16',
  search: 'M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0M15 15l6 6',
  edit: 'M12 4H5q-2 0-2 2v13q0 2 2 2h13q2 0 2-2v-7M10 11l9-9 3 3-9 9-4 1z',
  new: 'M6 19a9 9 0 1 0-2-2l-1 4zM8 12h8m-4-4v8',
  play: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M10 8.5l5.5 3.5-5.5 3.5z',
  list: 'M8 6h13M8 12h13M8 18h13M3 6h.3M3 12h.3M3 18h.3',
  blocks: 'M4 4h6v6H4zM4 14h6v6H4zM14 14h6v6h-6zM14 7h6M17 4v6',
  folder: 'M3 17V6q0-2 2-2h5l2 3h7q2 0 2 2v1M3 19h16l3-9H6z',
  refresh: 'M20 10a8 8 0 0 0-14-3L3 10m0-6v6h6m-5 4a8 8 0 0 0 14 3l3-3m0 6v-6h-6',
  server: 'M3 4h18v6H3zM3 14h18v6H3zM6 7h1m-1 10h1',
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
  key: 'M15 7a4 4 0 1 0-3.5 3.97L4 18.5V21h3v-2h2v-2h2.03A4 4 0 0 0 15 7',
  globe: 'M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20M2 12h20M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10',
  settings: 'M4 7h4m4 0h8M4 17h10m4 0h2M8 7a2 2 0 1 0 4 0 2 2 0 1 0-4 0M14 17a2 2 0 1 0 4 0 2 2 0 1 0-4 0',
  user: 'M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8M4 20a8 8 0 0 1 16 0',
  sliders: 'M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6',
  bolt: 'M13 2 4 14h7l-1 8 9-12h-7z',
  arrowLeft: 'M19 12H5m6-6-6 6 6 6',
  keyboard: 'M3 6h18q1 0 1 1v10q0 1-1 1H3q-1 0-1-1V7q0-1 1-1M6 10h.01M10 10h.01M14 10h.01M18 10h.01M8 14h8',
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
