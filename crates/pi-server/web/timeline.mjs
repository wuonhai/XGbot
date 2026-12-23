import { canGroup } from './tools.mjs'

// A display item references the original rows. Calls are never merged in the
// transcript or in the journal. Only index newly appended rows during a stream.
export const pageSize = 100
export class Timeline {
  items = []
  seen = 0
  start = 0
  end = 0

  sync(rows, follow) {
    const wasLatest = this.end === this.items.length
    // A restored snapshot may reuse the final answer while replacing earlier tools.
    if (this.seen && (this.rows !== rows || this.last !== rows[this.seen - 1] || this.lastName !== this.last.name)) {
      this.items = []
      this.seen = 0
    }
    for (; this.seen < rows.length; this.seen++) {
      const row = rows[this.seen]
      if (canGroup(rows[this.seen - 1], row)) this.items.at(-1).push(row)
      else this.items.push([row])
    }
    this.rows = rows
    this.last = rows.at(-1)
    this.lastName = this.last?.name
    if (follow || !this.end || this.end > this.items.length) this.latest()
    // Appending below a reader must not evict the row they're inspecting.
    else if (wasLatest) this.end = Math.min(this.items.length, this.start + 2 * pageSize)
  }

  latest() {
    this.end = this.items.length
    this.start = Math.max(0, this.end - pageSize)
  }

  earlier() {
    this.start = Math.max(0, this.start - pageSize)
    this.end = Math.min(this.end, this.start + 2 * pageSize)
  }

  later() {
    this.end = Math.min(this.items.length, this.end + pageSize)
    this.start = Math.max(this.start, this.end - 2 * pageSize)
  }

  jump(index) {
    this.start = Math.max(0, index - Math.floor(pageSize / 2))
    this.end = Math.min(this.items.length, this.start + pageSize)
  }
}
