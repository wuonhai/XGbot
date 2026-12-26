import test from 'node:test'
import assert from 'node:assert/strict'
import { createOpenBlocksPool, blocksSignature } from './openblocks_pool.mjs'

class FakeWorker {
  static instances = []
  constructor(url, opts) {
    this.url = url
    this.opts = opts
    this.posted = []
    this.terminated = false
    this.onmessage = null
    this.onerror = null
    this.onmessageerror = null
    FakeWorker.instances.push(this)
  }
  postMessage(msg) {
    this.posted.push(structuredClone(msg))
    if (msg?.type === 'warmup') {
      queueMicrotask(() => {
        if (!this.terminated) this.onmessage?.({ data: { type: 'warmed' } })
      })
      return
    }
    if (msg?.seq != null) {
      queueMicrotask(() => {
        if (!this.terminated) {
          this.onmessage?.({
            data: { seq: msg.seq, result: { views: [{ id: 'b0', tree: { tag: 'div', key: 'k', attrs: {}, events: {}, children: [] } }] } },
          })
        }
      })
    }
  }
  terminate() {
    this.terminated = true
  }
}

test('blocksSignature distinguishes code, pending, error, and block ordering', () => {
  const a = blocksSignature([{ id: 'b0', code: 'return <Text>1</Text>', pending: false }])
  const b = blocksSignature([{ id: 'b0', code: 'return <Text>1</Text>', pending: false }])
  const c = blocksSignature([{ id: 'b0', code: 'return <Text>1</Text>', pending: true }])
  const d = blocksSignature([{ id: 'b0', code: 'return <Text>2</Text>', pending: false }])
  assert.equal(a, b)
  assert.notEqual(a, c)
  assert.notEqual(a, d)
})

test('pool pre-warms one standby worker, hands it off with zero extra spawn, and strictly terminates on close', async () => {
  FakeWorker.instances = []
  const pool = createOpenBlocksPool({
    workerURL: '/ui/vendor/openblocks/worker.js',
    WorkerCtor: FakeWorker,
    warmupOptions: { locale: 'zh-CN', reducedMotion: false },
    replenishDelayMs: 5,
  })

  pool.warmup()
  assert.equal(FakeWorker.instances.length, 1)
  const standby = FakeWorker.instances[0]
  assert.equal(standby.posted[0]?.type, 'warmup')
  assert.deepEqual(standby.posted[0]?.options, { locale: 'zh-CN', reducedMotion: false })

  // Acquire immediately consumes the pre-warmed standby worker without spawning on the hot path.
  const tr = pool.acquireTransport()
  assert.equal(FakeWorker.instances.length, 1)

  const received = []
  tr.listen(data => received.push(data), assert.fail)
  tr.send({ seq: 1, options: { locale: 'zh-CN' }, command: { type: 'render', blocks: [{ id: 'b0', code: 'x', pending: false }] } })
  await new Promise(r => setTimeout(r, 15))
  assert.equal(received.length, 1)
  assert.equal(received[0].seq, 1)

  // Security isolation: closing transport MUST terminate the used worker (never recycled).
  tr.close()
  assert.equal(standby.terminated, true)

  // Replenished standby worker is a fresh instance.
  assert.equal(FakeWorker.instances.length, 2)
  assert.notEqual(FakeWorker.instances[1], standby)
  assert.equal(FakeWorker.instances[1].terminated, false)

  pool.dispose()
  assert.equal(FakeWorker.instances[1].terminated, true)
})

test('idle expiry releases only the spare worker and the next draft can warm up again', async () => {
  FakeWorker.instances = []
  const pool = createOpenBlocksPool({ WorkerCtor: FakeWorker, standbyIdleMs: 8, replenishDelayMs: 200 })
  pool.warmup()
  const tr = pool.acquireTransport()
  pool.warmup()
  const [active, spare] = FakeWorker.instances
  try {
    await new Promise(r => setTimeout(r, 20))
    assert.equal(active.terminated, false)
    assert.equal(spare.terminated, true)
    pool.warmup()
    assert.equal(FakeWorker.instances.length, 3)
    assert.equal(FakeWorker.instances[2].posted[0].type, 'warmup')
  } finally {
    tr.close()
    pool.dispose()
  }
})

test('optimized transport deduplicates identical render RPCs during trailing prose streaming without blocking inputs', async () => {
  FakeWorker.instances = []
  const pool = createOpenBlocksPool({
    workerURL: '/ui/vendor/openblocks/worker.js',
    WorkerCtor: FakeWorker,
    replenishDelayMs: 500,
  })
  const tr = pool.acquireTransport()
  const worker = FakeWorker.instances[0]
  const replies = []
  tr.listen(data => replies.push(data), assert.fail)

  const closedBlocks = [
    { id: 'b0', code: 'return <Slider value={1} />', pending: false },
    { id: 'b1', code: 'return <Metric value={2} />', pending: false },
  ]

  // Send seq=1 plus 39 identical trailing-prose render snapshots.
  for (let seq = 1; seq <= 40; seq++) {
    tr.send({
      seq,
      ...(seq === 1 ? { options: { locale: 'zh-CN' } } : {}),
      command: { type: 'render', blocks: closedBlocks },
    })
  }
  await new Promise(r => setTimeout(r, 15))

  const forwardedRenders = worker.posted.filter(m => m?.command?.type === 'render')
  assert.equal(forwardedRenders.length, 1, 'only 1 render RPC should cross the Worker boundary')
  assert.equal(replies.length, 40, 'all 40 seq responses must still be acknowledged in order')
  assert.equal(replies[0].result.views.length, 1)
  assert.deepEqual(replies[39].result, { views: [] })

  // A changed block MUST forward immediately.
  tr.send({ seq: 41, command: { type: 'render', blocks: [{ id: 'b0', code: 'return <Slider value={2} />', pending: false }] } })
  // An input event MUST always forward immediately.
  tr.send({ seq: 42, command: { type: 'input', event: { handler: 'h1', payload: {} } } })
  await new Promise(r => setTimeout(r, 15))

  assert.equal(worker.posted.filter(m => m?.command?.type === 'render').length, 2)
  assert.equal(worker.posted.filter(m => m?.command?.type === 'input').length, 1)
  assert.equal(replies.length, 42)

  tr.close()
  pool.dispose()
})

test('pool discards failed standby worker and spawns a healthy worker on acquire', async () => {
  FakeWorker.instances = []
  const pool = createOpenBlocksPool({
    workerURL: '/ui/vendor/openblocks/worker.js',
    WorkerCtor: FakeWorker,
    replenishDelayMs: 500,
  })
  pool.warmup()
  const broken = FakeWorker.instances[0]
  // Simulate standby worker crash before checkout.
  broken.onerror?.(new Error('boot failed'))
  assert.equal(broken.terminated, true)

  const tr = pool.acquireTransport()
  assert.equal(FakeWorker.instances.length, 2)
  assert.equal(FakeWorker.instances[1].terminated, false)

  tr.close()
  pool.dispose()
})
