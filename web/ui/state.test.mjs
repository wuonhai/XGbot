import test from 'node:test'
import assert from 'node:assert/strict'
import { createUIStateStore } from './state.mjs'

const scope = '1:1:1:openblocks'

test('coalesces slider writes and uses the acknowledged value for a mid-flight edit', async () => {
  const sent = []
  const store = createUIStateStore({ [scope]: { price: 160 } }, async patch => {
    sent.push(patch)
    if (sent.length === 1) store.set(scope, 'price', 260)
  }, assert.fail)
  store.set(scope, 'price', 180)
  store.set(scope, 'price', 190)
  assert.deepEqual(store.get(scope), { price: 190 })
  assert.deepEqual(store.get('1:1:2:openblocks'), {})
  await store.flush()
  assert.deepEqual(sent, [
    { scopeKey: scope, expected: { price: 160 }, state: { price: 190 } },
    { scopeKey: scope, expected: { price: 190 }, state: { price: 260 } },
  ])
  assert.deepEqual(store.get(scope), { price: 260 })
})

test('stale writes do not overwrite a concurrent change or discard unrelated edits', async () => {
  const errors = []
  const store = createUIStateStore({ [scope]: { price: 160 } }, async patch => {
    if ('price' in patch.state) throw Object.assign(Error('conflict'), { status: 409 })
  }, err => errors.push(err.status))
  store.set(scope, 'price', 200)
  store.set(scope, 'promo', false)
  await store.flush()
  assert.deepEqual(errors, [409])
  assert.deepEqual(store.get(scope), { price: 160, promo: false })
})

test('a pagehide flush starts other fields immediately while a slider write is in flight', async () => {
  const sent = []
  let release
  const gate = new Promise(resolve => { release = resolve })
  const store = createUIStateStore({}, async patch => {
    sent.push(patch.state)
    if ('price' in patch.state) await gate
  }, assert.fail)
  store.set(scope, 'price', 180)
  const first = store.flush()
  store.set(scope, 'promo', false)
  store.set(scope, 'seats', 12)
  const leaving = store.flush()
  const beforeAck = [...sent]
  release()
  await Promise.all([first, leaving])
  assert.deepEqual(Object.assign({}, ...beforeAck), { price: 180, promo: false, seats: 12 })
  assert.deepEqual(store.get(scope), { price: 180, promo: false, seats: 12 })
})

test('a reload retries unacknowledged edits against the original field values only', async () => {
  const data = new Map()
  const cache = {
    getItem: key => data.get(key), setItem: (key, value) => data.set(key, value),
    removeItem: key => data.delete(key),
  }
  const initial = { [scope]: { price: 160, seats: 12 } }
  const offline = createUIStateStore(initial, async () => { throw Error('offline') }, () => {}, 'one', cache)
  offline.set(scope, 'price', 210)
  offline.set(scope, 'seats', 9)
  await offline.flush()
  const other = createUIStateStore({}, assert.fail, assert.fail, 'two', cache)
  assert.deepEqual(other.get(scope), {})
  const sent = []
  const errors = []
  const actual = { [scope]: { price: 160, seats: 25 } }
  const restored = createUIStateStore(actual, async patch => sent.push(patch), e => errors.push(e.status), 'one', cache)
  await restored.flush()
  assert.deepEqual(sent, [{ scopeKey: scope, expected: { price: 160 }, state: { price: 210 } }])
  assert.deepEqual(errors, [409])
  assert.deepEqual(restored.get(scope), { price: 210, seats: 25 })
  assert.equal(data.size, 0)
})
