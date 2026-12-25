package arena

import "testing"

type item struct {
	id   int
	link LinkNode
}

func TestArenaABASafetyAndRecycling(t *testing.T) {
	a := New[item](8)
	id1 := a.Insert(item{id: 100})
	id2 := a.Insert(item{id: 200})

	if v, ok := a.Get(id1); !ok || v.id != 100 {
		t.Fatalf("expected id1=100, got ok=%v v=%+v", ok, v)
	}
	if _, ok := a.Remove(id1); !ok {
		t.Fatal("remove id1 failed")
	}
	if _, ok := a.Get(id1); ok {
		t.Fatal("stale id1 must not resolve after Remove")
	}

	// Re-insert must recycle slot 0 with generation 2 (ABA protection).
	id3 := a.Insert(item{id: 300})
	if id3.Index != id1.Index || id3.Generation == id1.Generation {
		t.Fatalf("expected recycled index %d with bumped gen, got %+v vs %+v", id1.Index, id3, id1)
	}
	if _, ok := a.Get(id1); ok {
		t.Fatal("ABA violation: old SlotID resolved to recycled slot")
	}
	if v, ok := a.Get(id3); !ok || v.id != 300 {
		t.Fatalf("expected id3=300, got ok=%v v=%+v", ok, v)
	}
	if v, ok := a.Get(id2); !ok || v.id != 200 {
		t.Fatalf("expected id2=200, got ok=%v v=%+v", ok, v)
	}
	if a.Len() != 2 || a.Cap() != 2 {
		t.Fatalf("unexpected Len=%d Cap=%d", a.Len(), a.Cap())
	}
}

func TestIntrusiveIndexListFIFOAndUnlink(t *testing.T) {
	nodes := make([]item, 4)
	for i := range nodes {
		nodes[i] = item{id: i + 1, link: LinkNode{Prev: NullIndex, Next: NullIndex}}
	}
	nodeOf := func(i uint32) *LinkNode { return &nodes[i].link }

	list := NewIndexList()
	list.PushBack(0, nodeOf)
	list.PushBack(1, nodeOf)
	list.PushBack(2, nodeOf)
	list.Unlink(1, nodeOf) // middle unlink

	if list.Count != 2 {
		t.Fatalf("expected count=2, got %d", list.Count)
	}
	if idx, ok := list.PopFront(nodeOf); !ok || idx != 0 {
		t.Fatalf("expected 0, got %d ok=%v", idx, ok)
	}
	if idx, ok := list.PopFront(nodeOf); !ok || idx != 2 {
		t.Fatalf("expected 2, got %d ok=%v", idx, ok)
	}
	if _, ok := list.PopFront(nodeOf); ok {
		t.Fatal("expected empty list")
	}
}

func TestArenaSteadyStateZeroAlloc(t *testing.T) {
	a := New[item](64)
	// Warm up one slot so slice backing array is established.
	seed := a.Insert(item{id: 1})
	a.Remove(seed)

	allocs := testing.AllocsPerRun(500, func() {
		id := a.Insert(item{id: 42})
		v, ok := a.Get(id)
		if !ok || v.id != 42 {
			t.Fatal("lookup failed")
		}
		if _, ok := a.Remove(id); !ok {
			t.Fatal("remove failed")
		}
	})
	if allocs != 0 {
		t.Fatalf("steady-state Arena Insert+Get+Remove allocated %.1f times, want 0", allocs)
	}

	nodes := make([]item, 8)
	nodeOf := func(i uint32) *LinkNode { return &nodes[i].link }
	list := NewIndexList()
	listAllocs := testing.AllocsPerRun(500, func() {
		list.PushBack(0, nodeOf)
		list.PushBack(1, nodeOf)
		list.Unlink(0, nodeOf)
		_, _ = list.PopFront(nodeOf)
	})
	if listAllocs != 0 {
		t.Fatalf("IndexList operations allocated %.1f times, want 0", listAllocs)
	}
}
