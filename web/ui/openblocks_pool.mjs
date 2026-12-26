export const DEFAULT_WORKER_URL = '/ui/vendor/openblocks/worker.js'

/**
 * Compute a fast, deterministic signature for a list of parsed OpenBlocks inputs
 * so unchanged render snapshots (e.g. during trailing prose streaming) never
 * trigger redundant Worker IPC or QuickJS/Lezer/Sucrase work.
 */
export function blocksSignature(blocks) {
  if (!Array.isArray(blocks) || !blocks.length) return ''
  let out = ''
  for (let i = 0; i < blocks.length; i++) {
    const b = blocks[i]
    out += `${b.id}\x1e${b.pending ? '1' : '0'}\x1e${b.error || ''}\x1e${b.code}\x1f`
  }
  return out
}

/**
 * Maintains at most one pre-warmed standby OpenBlocks QuickJS Worker so the
 * first interactive answer renders without cold WASM compilation on the hot path.
 *
 * Security invariant: used Workers are ALWAYS terminated on transport.close()
 * and NEVER recycled across messages.
 */
export function createOpenBlocksPool({
  workerURL = DEFAULT_WORKER_URL,
  WorkerCtor = typeof Worker !== 'undefined' ? Worker : null,
  warmupOptions = {
    locale: 'zh-CN',
    reducedMotion: typeof matchMedia === 'function'
      ? matchMedia('(prefers-reduced-motion: reduce)').matches
      : false,
  },
  replenishDelayMs = 120,
  standbyIdleMs = 30_000,
} = {}) {
  let standby = null
  let expiry = null
  let replenishTimer = null
  let disposed = false

  function releaseStandby() {
    clearTimeout(expiry)
    if (!standby) return
    standby.terminate()
    standby = null
  }

  function spawnStandby() {
    if (disposed || standby || !WorkerCtor) return
    clearTimeout(replenishTimer)
    replenishTimer = null
    let worker
    try {
      worker = new WorkerCtor(workerURL, { name: 'OpenBlocks' })
    } catch {
      return
    }
    const dropBroken = () => {
      if (standby === worker) releaseStandby()
    }
    worker.onerror = dropBroken
    worker.onmessageerror = dropBroken
    worker.onmessage = () => {}
    standby = worker
    expiry = setTimeout(releaseStandby, standbyIdleMs)
    try {
      worker.postMessage({ type: 'warmup', options: warmupOptions })
    } catch {
      dropBroken()
    }
  }

  function scheduleReplenish() {
    if (disposed || replenishTimer || standby || !WorkerCtor) return
    replenishTimer = setTimeout(() => {
      replenishTimer = null
      spawnStandby()
    }, replenishDelayMs)
  }

  function acquireTransport() {
    if (!WorkerCtor) throw Error('Web Worker is unavailable')
    const worker = standby || new WorkerCtor(workerURL, { name: 'OpenBlocks' })
    clearTimeout(expiry)
    standby = null
    scheduleReplenish()

    let onReceive = null
    let lastRenderSig = null
    let closed = false

    return {
      send(req) {
        if (closed) return
        const cmd = req?.command
        if (cmd?.type === 'render') {
          const sig = blocksSignature(cmd.blocks)
          // Always forward seq === 1 so session options reach the worker; dedupe subsequent identical snapshots.
          if (req.seq > 1 && sig === lastRenderSig) {
            queueMicrotask(() => {
              if (!closed) onReceive?.({ seq: req.seq, result: { views: [] } })
            })
            return
          }
          lastRenderSig = sig
        }
        worker.postMessage(req)
      },
      listen(receive, fail) {
        onReceive = receive
        worker.onmessage = e => {
          const data = e?.data
          if (!data || data.type === 'warmed') return
          receive(data)
        }
        worker.onerror = fail
        worker.onmessageerror = fail
      },
      close() {
        if (closed) return
        closed = true
        onReceive = null
        worker.onmessage = null
        worker.onerror = null
        worker.onmessageerror = null
        worker.terminate()
      },
    }
  }

  function dispose() {
    disposed = true
    if (replenishTimer) {
      clearTimeout(replenishTimer)
      replenishTimer = null
    }
    releaseStandby()
  }

  return { warmup: spawnStandby, acquireTransport, dispose }
}

let sharedPool = null

export function getSharedOpenBlocksPool() {
  if (!sharedPool) sharedPool = createOpenBlocksPool()
  return sharedPool
}

export function warmupOpenBlocksPool() {
  getSharedOpenBlocksPool().warmup()
}
