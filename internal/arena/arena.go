package arena

// NullIndex is the sentinel index used for empty intrusive list links.
const NullIndex uint32 = ^uint32(0)

// SlotID is a compact 8-byte generational handle (zero GC pointers) protecting against ABA reuse.
type SlotID struct {
	Index      uint32
	Generation uint32
}

// Valid reports whether the handle has a non-zero generation.
func (id SlotID) Valid() bool {
	return id.Generation != 0
}

type slotEntry[T any] struct {
	gen  uint32
	next uint32 // Next free-list index when occupied == false.
	used bool
	val  T
}

// Arena is a cache-contiguous generational slice arena with O(1) free-list recycling.
// Owned by a single Goroutine Actor (BunnyActor), requiring zero mutex contention.
type Arena[T any] struct {
	slots    []slotEntry[T]
	freeHead uint32
	count    int
}

// New creates an Arena pre-allocated with capacity capHint.
func New[T any](capHint int) *Arena[T] {
	if capHint < 0 {
		capHint = 0
	}
	return &Arena[T]{
		slots:    make([]slotEntry[T], 0, capHint),
		freeHead: NullIndex,
	}
}

// Len returns the number of live occupied slots.
func (a *Arena[T]) Len() int { return a.count }

// Cap returns the underlying contiguous slice length (high-water mark).
func (a *Arena[T]) Cap() int { return len(a.slots) }

// Insert stores v in a recycled or newly appended slot and returns its generational SlotID.
func (a *Arena[T]) Insert(v T) SlotID {
	if a.freeHead != NullIndex {
		idx := a.freeHead
		e := &a.slots[idx]
		a.freeHead = e.next
		e.used = true
		e.val = v
		a.count++
		return SlotID{Index: idx, Generation: e.gen}
	}
	idx := uint32(len(a.slots))
	a.slots = append(a.slots, slotEntry[T]{
		gen:  1,
		next: NullIndex,
		used: true,
		val:  v,
	})
	a.count++
	return SlotID{Index: idx, Generation: 1}
}

// Get returns a pointer to the stored value if id is live and matches the slot generation.
// The returned pointer is valid until the next Insert that grows the underlying slice.
func (a *Arena[T]) Get(id SlotID) (*T, bool) {
	if id.Generation == 0 || int(id.Index) >= len(a.slots) {
		return nil, false
	}
	e := &a.slots[id.Index]
	if !e.used || e.gen != id.Generation {
		return nil, false
	}
	return &e.val, true
}

// Remove deletes the live entry for id, increments its generation (ABA protection),
// zeroes the slot payload so GC can collect any referenced strings, and pushes the index
// onto the O(1) free list.
func (a *Arena[T]) Remove(id SlotID) (T, bool) {
	var zero T
	if id.Generation == 0 || int(id.Index) >= len(a.slots) {
		return zero, false
	}
	e := &a.slots[id.Index]
	if !e.used || e.gen != id.Generation {
		return zero, false
	}
	val := e.val
	e.val = zero
	e.used = false
	e.gen++
	if e.gen == 0 {
		e.gen = 1
	}
	e.next = a.freeHead
	a.freeHead = id.Index
	a.count--
	return val, true
}

// ForEach iterates all live entries in contiguous cache-friendly slice order.
// Return false from fn to stop early.
func (a *Arena[T]) ForEach(fn func(id SlotID, v *T) bool) {
	for i := range a.slots {
		e := &a.slots[i]
		if !e.used {
			continue
		}
		if !fn(SlotID{Index: uint32(i), Generation: e.gen}, &e.val) {
			return
		}
	}
}

// LinkNode embeds doubly-linked intrusive indices (8 bytes, zero pointers).
type LinkNode struct {
	Prev uint32
	Next uint32
}

// IndexList is an intrusive doubly-linked list over contiguous slice indices (FIFO/LRU queue)
// with O(1) push/pop/unlink and 0 heap allocations.
type IndexList struct {
	Head  uint32
	Tail  uint32
	Count int
}

// NewIndexList returns an empty IndexList.
func NewIndexList() IndexList {
	return IndexList{Head: NullIndex, Tail: NullIndex}
}

// Empty reports whether the list has zero elements.
func (l *IndexList) Empty() bool { return l.Count == 0 }

// PushBack appends idx to the tail in O(1) with 0 allocations.
func (l *IndexList) PushBack(idx uint32, nodeOf func(uint32) *LinkNode) {
	n := nodeOf(idx)
	n.Prev = l.Tail
	n.Next = NullIndex
	if l.Tail != NullIndex {
		nodeOf(l.Tail).Next = idx
	} else {
		l.Head = idx
	}
	l.Tail = idx
	l.Count++
}

// PushFront prepends idx to the head in O(1) with 0 allocations.
func (l *IndexList) PushFront(idx uint32, nodeOf func(uint32) *LinkNode) {
	n := nodeOf(idx)
	n.Prev = NullIndex
	n.Next = l.Head
	if l.Head != NullIndex {
		nodeOf(l.Head).Prev = idx
	} else {
		l.Tail = idx
	}
	l.Head = idx
	l.Count++
}

// Unlink detaches idx from anywhere in the list in O(1) with 0 allocations.
func (l *IndexList) Unlink(idx uint32, nodeOf func(uint32) *LinkNode) {
	n := nodeOf(idx)
	if n.Prev != NullIndex {
		nodeOf(n.Prev).Next = n.Next
	} else {
		l.Head = n.Next
	}
	if n.Next != NullIndex {
		nodeOf(n.Next).Prev = n.Prev
	} else {
		l.Tail = n.Prev
	}
	n.Prev = NullIndex
	n.Next = NullIndex
	if l.Count > 0 {
		l.Count--
	}
}

// PopFront removes and returns the head index in O(1), or (NullIndex, false) if empty.
func (l *IndexList) PopFront(nodeOf func(uint32) *LinkNode) (uint32, bool) {
	if l.Head == NullIndex {
		return NullIndex, false
	}
	idx := l.Head
	l.Unlink(idx, nodeOf)
	return idx, true
}
