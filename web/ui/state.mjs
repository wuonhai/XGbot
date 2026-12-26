// Per-session OpenBlocks controls. An edit compares only the field the user
// touched, so a drag cannot overwrite a change to a different control.
export function createUIStateStore(initial, save, onError, sessionId, cache) {
  const saved = new Map(Object.entries(initial || {}))
  const pending = new Map()
  const name = 'xgbot:pending-openblocks:' + sessionId
  let timer

  function get(scopeKey) {
    const values = { ...saved.get(scopeKey) }
    for (const edit of pending.values()) {
      if (edit.scopeKey === scopeKey) values[edit.key] = edit.value
    }
    return values
  }

  function set(scopeKey, key, value) {
    const id = scopeKey + ':' + key
    const edit = pending.get(id) || { scopeKey, key, base: saved.get(scopeKey)?.[key] }
    edit.value = value
    pending.set(id, edit)
    clearTimeout(timer)
    timer = setTimeout(flush, 140)
  }

  // Only unacknowledged changes survive a reload of this tab. The server
  // remains authoritative if a different tab has already changed a field.
  function remember() {
    if (!cache) return
    try {
      if (!pending.size) cache.removeItem(name)
      else cache.setItem(name, JSON.stringify([...pending.values()], ['scopeKey', 'key', 'base', 'sent', 'value']))
    } catch { /* Storage may be disabled or full. */ }
  }

  async function drain(id, edit) {
    const { scopeKey, key } = edit
    while (edit.base !== edit.value) {
      const expected = edit.base === undefined ? {} : { [key]: edit.base }
      const value = edit.sent = edit.value
      try {
        await save({ scopeKey, expected, state: { [key]: value } })
      } catch (err) {
        if ([400, 404, 409].includes(err.status)) pending.delete(id)
        onError(err)
        return
      }
      edit.base = value
      saved.set(scopeKey, { ...saved.get(scopeKey), [key]: value })
    }
    pending.delete(id)
  }

  // Start independent keepalive writes immediately on pagehide. Changes to
  // one field wait for its own previous acknowledgement, never another field.
  function flush() {
    clearTimeout(timer)
    const writes = []
    for (const [id, edit] of pending) {
      edit.active ??= drain(id, edit).finally(() => {
        edit.active = null
        remember()
      })
      writes.push(edit.active)
    }
    remember()
    return Promise.all(writes)
  }

  if (sessionId) {
    try {
      cache ??= globalThis.sessionStorage
      const edits = JSON.parse(cache?.getItem(name) || '[]')
      for (const { scopeKey, key, base, sent, value } of edits) {
        const current = saved.get(scopeKey)?.[key]
        if (current === value) continue
        if (current === base || (sent !== undefined && current === sent)) set(scopeKey, key, value)
        else onError(Object.assign(Error('UI field changed in another view'), { status: 409 }))
      }
      if (edits.length) remember()
    } catch { /* A missing or unreadable cache must not block the transcript. */ }
  }

  return { get, set, flush }
}
