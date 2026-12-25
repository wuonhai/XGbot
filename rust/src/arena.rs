//! Data-oriented Generational `Vec<Slot<T>>` Arena & Intrusive Index List.
//!
//! Idiomatic Rust alternative to `Arc<Mutex<Node>>` pointer-chasing linked lists:
//! - Contiguous `Vec` storage maximizes CPU L1/L2 cache locality and eliminates per-node heap allocations.
//! - Compact 8-byte `Copy` handles (`SlotId { index: u32, generation: u32 }`) eliminate reference-counting atomic
//!   traffic and prevent ABA use-after-free bugs when slots are recycled via the O(1) free list.
//! - Zero `unsafe`, zero locks, zero `Arc` per node — owned directly by the single-owner `BunnyActor`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Compact 8-byte generational handle referencing an entry inside an `Arena<T>`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SlotId {
    pub index: u32,
    pub generation: u32,
}

impl SlotId {
    #[inline]
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// Encodes as compact `u64` (`(generation << 32) | index`) for external wire IDs or hash keys.
    #[inline]
    pub const fn to_u64(self) -> u64 {
        ((self.generation as u64) << 32) | (self.index as u64)
    }

    #[inline]
    pub const fn from_u64(raw: u64) -> Self {
        Self {
            index: (raw & 0xFFFF_FFFF) as u32,
            generation: (raw >> 32) as u32,
        }
    }
}

impl fmt::Debug for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Slot({}@{})", self.index, self.generation)
    }
}

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.index, self.generation)
    }
}

#[derive(Debug, Clone)]
enum SlotEntry<T> {
    Occupied { generation: u32, value: T },
    Vacant { generation: u32, next_free: Option<u32> },
}

/// Flat contiguous generational slab arena backed by a single `Vec<SlotEntry<T>>`.
#[derive(Debug, Clone)]
pub struct Arena<T> {
    slots: Vec<SlotEntry<T>>,
    free_head: Option<u32>,
    len: usize,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Arena<T> {
    #[inline]
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_head: None,
            len: 0,
        }
    }

    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            slots: Vec::with_capacity(cap),
            free_head: None,
            len: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    /// Inserts a value into either a recycled free slot or the end of the `Vec`, returning its `SlotId`.
    #[inline]
    pub fn insert(&mut self, value: T) -> SlotId {
        self.len += 1;
        if let Some(free_idx) = self.free_head {
            let slot = &mut self.slots[free_idx as usize];
            let (generation, next_free) = match *slot {
                SlotEntry::Vacant { generation, next_free } => (generation, next_free),
                SlotEntry::Occupied { .. } => unreachable!("corrupt arena free list"),
            };
            self.free_head = next_free;
            *slot = SlotEntry::Occupied { generation, value };
            SlotId::new(free_idx, generation)
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(SlotEntry::Occupied { generation: 1, value });
            SlotId::new(idx, 1)
        }
    }

    /// O(1), zero-allocation generational lookup. Returns `None` if stale or out-of-bounds.
    #[inline]
    pub fn get(&self, id: SlotId) -> Option<&T> {
        match self.slots.get(id.index as usize)? {
            SlotEntry::Occupied { generation, value } if *generation == id.generation => Some(value),
            _ => None,
        }
    }

    /// O(1), zero-allocation mutable generational lookup.
    #[inline]
    pub fn get_mut(&mut self, id: SlotId) -> Option<&mut T> {
        match self.slots.get_mut(id.index as usize)? {
            SlotEntry::Occupied { generation, value } if *generation == id.generation => Some(value),
            _ => None,
        }
    }

    #[inline]
    pub fn contains(&self, id: SlotId) -> bool {
        self.get(id).is_some()
    }

    /// Removes the entry at `id`, increments its generationeration (preventing ABA reuse bugs),
    /// and pushes the slot index onto the O(1) free list.
    #[inline]
    pub fn remove(&mut self, id: SlotId) -> Option<T> {
        let slot = self.slots.get_mut(id.index as usize)?;
        match slot {
            SlotEntry::Occupied { generation, .. } if *generation == id.generation => {
                let next_generation = generation.wrapping_add(1).max(1);
                let prev = std::mem::replace(
                    slot,
                    SlotEntry::Vacant {
                        generation: next_generation,
                        next_free: self.free_head,
                    },
                );
                self.free_head = Some(id.index);
                self.len -= 1;
                match prev {
                    SlotEntry::Occupied { value, .. } => Some(value),
                    SlotEntry::Vacant { .. } => unreachable!(),
                }
            }
            _ => None,
        }
    }

    /// Contiguous cache-friendly iterator over all live `(SlotId, &T)` pairs.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (SlotId, &T)> {
        self.slots.iter().enumerate().filter_map(|(i, slot)| match slot {
            SlotEntry::Occupied { generation, value } => Some((SlotId::new(i as u32, *generation), value)),
            SlotEntry::Vacant { .. } => None,
        })
    }

    /// Contiguous cache-friendly mutable iterator over all live `(SlotId, &mut T)` pairs.
    #[inline]
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SlotId, &mut T)> {
        self.slots.iter_mut().enumerate().filter_map(|(i, slot)| match slot {
            SlotEntry::Occupied { generation, value } => Some((SlotId::new(i as u32, *generation), value)),
            SlotEntry::Vacant { .. } => None,
        })
    }
}

/// Intrusive doubly-linked node embedded inside an `Arena<T>` item using `SlotId` indices
/// instead of heap-allocated `Arc<Mutex<Node>>` pointers!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkNode {
    pub prev: Option<SlotId>,
    pub next: Option<SlotId>,
}

/// Trait implemented by arena-stored domain entities that participate in an intrusive index list.
pub trait IntrusiveLinked {
    fn link(&self) -> &LinkNode;
    fn link_mut(&mut self) -> &mut LinkNode;
}

/// O(1) doubly-linked list over `Arena<T>` slots with ZERO heap allocations per push/remove.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexList {
    pub head: Option<SlotId>,
    pub tail: Option<SlotId>,
    pub len: u32,
}

impl IndexList {
    #[inline]
    pub const fn new() -> Self {
        Self {
            head: None,
            tail: None,
            len: 0,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Appends `id` (already inserted into `arena`) to the tail of this list in O(1) with 0 allocs.
    pub fn push_back<T: IntrusiveLinked>(&mut self, arena: &mut Arena<T>, id: SlotId) -> bool {
        if !arena.contains(id) {
            return false;
        }
        let old_tail = self.tail;
        if let Some(node) = arena.get_mut(id) {
            node.link_mut().prev = old_tail;
            node.link_mut().next = None;
        }
        if let Some(prev_id) = old_tail {
            if let Some(prev_node) = arena.get_mut(prev_id) {
                prev_node.link_mut().next = Some(id);
            }
        } else {
            self.head = Some(id);
        }
        self.tail = Some(id);
        self.len += 1;
        true
    }

    /// Unlinks `id` from this list in O(1) without freeing it from `arena`.
    pub fn unlink<T: IntrusiveLinked>(&mut self, arena: &mut Arena<T>, id: SlotId) -> bool {
        let Some(node) = arena.get(id) else {
            return false;
        };
        let prev = node.link().prev;
        let next = node.link().next;
        if prev.is_none() && next.is_none() && self.head != Some(id) {
            return false;
        }
        if let Some(p) = prev {
            if let Some(pn) = arena.get_mut(p) {
                pn.link_mut().next = next;
            }
        } else if self.head == Some(id) {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(nn) = arena.get_mut(n) {
                nn.link_mut().prev = prev;
            }
        } else if self.tail == Some(id) {
            self.tail = prev;
        }
        if let Some(node_mut) = arena.get_mut(id) {
            node_mut.link_mut().prev = None;
            node_mut.link_mut().next = None;
        }
        self.len = self.len.saturating_sub(1);
        true
    }

    /// Zero-allocation forward traversal yielding `(SlotId, &T)`.
    #[inline]
    pub fn iter<'a, T: IntrusiveLinked>(&self, arena: &'a Arena<T>) -> IndexListIter<'a, T> {
        IndexListIter {
            arena,
            cur: self.head,
        }
    }
}

pub struct IndexListIter<'a, T: IntrusiveLinked> {
    arena: &'a Arena<T>,
    cur: Option<SlotId>,
}

impl<'a, T: IntrusiveLinked> Iterator for IndexListIter<'a, T> {
    type Item = (SlotId, &'a T);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.cur?;
        let item = self.arena.get(id)?;
        self.cur = item.link().next;
        Some((id, item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct DummyTask {
        name: &'static str,
        link: LinkNode,
    }

    impl IntrusiveLinked for DummyTask {
        fn link(&self) -> &LinkNode {
            &self.link
        }
        fn link_mut(&mut self) -> &mut LinkNode {
            &mut self.link
        }
    }

    #[test]
    fn generational_arena_prevents_aba_and_recycles_slots() {
        let mut arena = Arena::with_capacity(4);
        let a = arena.insert("alpha");
        let b = arena.insert("beta");
        assert_eq!(arena.len(), 2);
        assert_eq!(arena.get(a), Some(&"alpha"));

        assert_eq!(arena.remove(a), Some("alpha"));
        assert_eq!(arena.get(a), None); // Stale handle rejected!
        assert_eq!(arena.len(), 1);

        let c = arena.insert("gamma");
        assert_eq!(c.index, a.index); // Slot recycled!
        assert_ne!(c.generation, a.generation); // Generation bumped!
        assert_eq!(arena.get(a), None); // Old handle STILL rejected!
        assert_eq!(arena.get(c), Some(&"gamma"));
        assert_eq!(arena.get(b), Some(&"beta"));
    }

    #[test]
    fn intrusive_index_list_o1_push_unlink_and_iterate() {
        let mut arena = Arena::with_capacity(8);
        let mut list = IndexList::new();
        let id1 = arena.insert(DummyTask { name: "t1", link: LinkNode::default() });
        let id2 = arena.insert(DummyTask { name: "t2", link: LinkNode::default() });
        let id3 = arena.insert(DummyTask { name: "t3", link: LinkNode::default() });

        assert!(list.push_back(&mut arena, id1));
        assert!(list.push_back(&mut arena, id2));
        assert!(list.push_back(&mut arena, id3));
        assert_eq!(list.len, 3);

        let names: Vec<&str> = list.iter(&arena).map(|(_, t)| t.name).collect();
        assert_eq!(names, vec!["t1", "t2", "t3"]);

        assert!(list.unlink(&mut arena, id2));
        assert_eq!(list.len, 2);
        let names2: Vec<&str> = list.iter(&arena).map(|(_, t)| t.name).collect();
        assert_eq!(names2, vec!["t1", "t3"]);

        assert!(list.unlink(&mut arena, id1));
        assert!(list.unlink(&mut arena, id3));
        assert!(list.is_empty());
        assert_eq!(list.head, None);
        assert_eq!(list.tail, None);
    }
}
