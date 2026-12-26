import test from 'node:test'
import assert from 'node:assert/strict'
import {
  slugifyTitle,
  resolveSvgVars,
  rowsToCsv,
  extractChoicesCsv,
  buildStandaloneHtml,
} from './openblocks_export.mjs'
import { OPENBLOCKS_PALETTE, OPENBLOCKS_DARK_PALETTE } from './openblocks_adapter.mjs'

test('slugifyTitle keeps CJK and ASCII characters while stripping unsafe path characters', () => {
  assert.equal(slugifyTitle('平台结算净额试算: 2026/Q4?'), '平台结算净额试算-2026-Q4')
  assert.equal(slugifyTitle('   '), 'xgbot-visual')
})

test('resolveSvgVars resolves theme CSS variables to concrete palette colors for standalone SVG/PNG export', () => {
  const raw = '<svg viewBox="0 0 200 100"><path stroke="var(--accent)" fill="none"/><text fill="var(--ink)">¥3200</text><line stroke="var(--line, #ccc)"/></svg>'
  const light = resolveSvgVars(raw, OPENBLOCKS_PALETTE)
  assert.match(light, /stroke="#266a5c"/)
  assert.match(light, /fill="#242420"/)
  assert.match(light, /stroke="#e5e4df"/)
  assert.ok(!light.includes('var(--'))

  const dark = resolveSvgVars(raw, OPENBLOCKS_DARK_PALETTE)
  assert.match(dark, /stroke="#91d6bf"/)
  assert.match(dark, /fill="#f4f4f6"/)
})

test('rowsToCsv and extractChoicesCsv produce Excel-ready UTF-8 BOM CSV with RFC 4180 escaping', () => {
  const csv = rowsToCsv([['项目', '金额', '说明'], ['北店', '20000', '含"租金",月结']])
  assert.ok(csv.startsWith('\uFEFF'))
  assert.equal(csv, '\uFEFF项目,金额,说明\r\n北店,20000,"含""租金"",月结"')

  const paramCsv = extractChoicesCsv(
    { gross: 3200, rate: 6, vip: true },
    { gross: { label: '在途毛额', unit: '元' }, rate: { label: '抽佣率', unit: '%' } },
  )
  assert.ok(paramCsv.startsWith('\uFEFF参数,数值,单位'))
  assert.match(paramCsv, /在途毛额,3200,元/)
  assert.match(paramCsv, /抽佣率,6,%/)
  assert.match(paramCsv, /vip,是,/)
})

test('buildStandaloneHtml produces offline self-contained HTML without scripts and escapes closing style tags', () => {
  const html = buildStandaloneHtml({
    title: '税负试算 <2026>',
    bodyHtml: '<div class="card">¥18.80万</div><script>alert(1)</script>',
    styleCss: '.card { color: var(--ink); }</style><script>bad()</script>',
    theme: 'dark',
    palette: OPENBLOCKS_DARK_PALETTE,
  })
  assert.match(html, /<!doctype html>/i)
  assert.match(html, /<title>税负试算 &lt;2026&gt;<\/title>/)
  assert.match(html, /data-theme="dark"/)
  assert.match(html, /--ink:\s*#f4f4f6/)
  assert.ok(!/<script\b/i.test(html), 'standalone OpenBlocks snapshot must strip scripts')
})
