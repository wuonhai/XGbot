import test from 'node:test'
import assert from 'node:assert/strict'
import {
  isAdvancedWidgetLang,
  assembleStandaloneWidgetHtml,
  validateWidgetMessage,
} from './advanced_widget.mjs'
import { OPENBLOCKS_DARK_PALETTE } from './openblocks_adapter.mjs'

test('isAdvancedWidgetLang matches html-widget and xg-widget only', () => {
  assert.equal(isAdvancedWidgetLang('html-widget'), true)
  assert.equal(isAdvancedWidgetLang('XG-WIDGET'), true)
  assert.equal(isAdvancedWidgetLang('html'), false)
  assert.equal(isAdvancedWidgetLang('openblocks'), false)
  assert.equal(isAdvancedWidgetLang('jsx'), false)
})

test('validateWidgetMessage enforces source identity, nonce, height bounds, and prompt sanitization', () => {
  const win = {}
  const otherWin = {}
  const nonce = 'nonce-123'

  // Wrong source or nonce rejected
  assert.equal(validateWidgetMessage({ source: otherWin, data: { type: 'xg-widget:resize', nonce, height: 300 } }, win, nonce), null)
  assert.equal(validateWidgetMessage({ source: win, data: { type: 'xg-widget:resize', nonce: 'wrong', height: 300 } }, win, nonce), null)

  // Height clamped cleanly to [80, 1400]
  assert.deepEqual(
    validateWidgetMessage({ source: win, data: { type: 'xg-widget:resize', nonce, height: 24 } }, win, nonce),
    { type: 'resize', height: 80 },
  )
  assert.deepEqual(
    validateWidgetMessage({ source: win, data: { type: 'xg-widget:resize', nonce, height: 9999 } }, win, nonce),
    { type: 'resize', height: 1400 },
  )

  // Prompt text trimmed and bounded; blank prompts rejected
  assert.equal(validateWidgetMessage({ source: win, data: { type: 'xg-widget:prompt', nonce, text: '   ' } }, win, nonce), null)
  assert.deepEqual(
    validateWidgetMessage({ source: win, data: { type: 'xg-widget:prompt', nonce, text: '  按高增长情景重算  ' } }, win, nonce),
    { type: 'prompt', text: '按高增长情景重算' },
  )
})

test('assembleStandaloneWidgetHtml builds offline shareable HTML with theme tokens and safe xgbot stub', () => {
  const html = assembleStandaloneWidgetHtml('<div class="c-blue">Pie Chart</div><script>console.log(1)</script>', {
    title: '营收占比饼图',
    theme: 'dark',
    palette: OPENBLOCKS_DARK_PALETTE,
  })
  assert.match(html, /<!doctype html>/i)
  assert.match(html, /<title>营收占比饼图<\/title>/)
  assert.match(html, /data-theme="dark"/)
  assert.match(html, /--accent:\s*#67a7e6/)
  assert.match(html, /\.c-blue\b/)
  assert.match(html, /window\.xgbot\s*=/)
  assert.match(html, /Pie Chart/)
})
