//! Rust verified zero-heap-allocation budget tests (equivalent to Blood's `@budget(max_heap_allocs: 0)`).
//! Uses a custom `#[global_allocator]` counting wrapper to assert EXACTLY 0 heap allocations on 7 hot paths:
//! 1. Clean secret scan (`has_any_secret`)
//! 2. Workspace path jail validation (`validate_workspace_path`)
//! 3. Fast SSE JSON delta parse (`parse_llm_sse_fast`)
//! 4. Generational `Vec` Arena lookup + stale-handle rejection (`Arena::get`)
//! 5. Intrusive `IndexList` traversal over `Arena` (`IndexList::iter`)
//! 6. Backwards anti-injection fenced-JSON scan (`find_last_fenced_json_slice`)
//! 7. First-paragraph 300-token report slice extractor (`first_paragraph_slice`)

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use xgbot_rust::arena::{Arena, IndexList, IntrusiveLinked, LinkNode};
use xgbot_rust::bunny::acceptance::{find_last_fenced_json_slice, first_paragraph_slice};
use xgbot_rust::security::{has_any_secret, validate_workspace_path};
use xgbot_rust::sse::parse_llm_sse_fast;

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

struct ZeroAllocNode {
    weight: u32,
    link: LinkNode,
}

impl IntrusiveLinked for ZeroAllocNode {
    fn link(&self) -> &LinkNode {
        &self.link
    }
    fn link_mut(&mut self) -> &mut LinkNode {
        &mut self.link
    }
}

#[test]
fn budget_zero_heap_allocs_on_all_7_hot_paths() {
    let clean_log = "2026-12-25 INFO workspace build succeeded in 18ms, 0 warnings, status=ok";
    let secrets = ["my-configured-provider-secret-9876"];
    let sse_chunk = r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Platform fee updated to 6%","reasoning_content":"compute"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":240}}"#;
    let verifier_text = "Quoted:\n```json\n{\"decision\":\"PASS\"}\n```\nReal:\n```json\n{\"decision\":\"FAIL\",\"reason\":\"TODO\"}\n```";
    let long_report = "结论：完成 Tokio + Vec 竞技场升级并压测通过。\n\n第二段详细数据：吞吐提升 4.5 倍。";

    // Pre-allocate Arena + IntrusiveList outside measured hot section
    let mut arena = Arena::with_capacity(8);
    let mut list = IndexList::new();
    let s1 = arena.insert(ZeroAllocNode { weight: 10, link: LinkNode::default() });
    let s2 = arena.insert(ZeroAllocNode { weight: 20, link: LinkNode::default() });
    let s3 = arena.insert(ZeroAllocNode { weight: 30, link: LinkNode::default() });
    list.push_back(&mut arena, s1);
    list.push_back(&mut arena, s2);
    list.push_back(&mut arena, s3);
    let stale = arena.insert(ZeroAllocNode { weight: 99, link: LinkNode::default() });
    let _ = arena.remove(stale);

    // 1. Clean secret scan -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let found = has_any_secret(clean_log, &secrets);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert!(!found);
    assert_eq!(after - before, 0, "has_any_secret clean path allocated on heap!");

    // 2. Workspace path jail validation -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let ok = validate_workspace_path("internal/server/router.go");
    let bad = validate_workspace_path("../.env");
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert!(ok.is_ok());
    assert!(bad.is_err());
    assert_eq!(after - before, 0, "validate_workspace_path allocated on heap!");

    // 3. Fast SSE JSON delta parse -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let delta = parse_llm_sse_fast(sse_chunk);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(delta.text, "Platform fee updated to 6%");
    assert_eq!(delta.output_tokens, 240);
    assert_eq!(after - before, 0, "parse_llm_sse_fast allocated on heap!");

    // 4. Generational Arena lookup & stale rejection -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let live_w = arena.get(s2).map(|n| n.weight);
    let stale_w = arena.get(stale);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(live_w, Some(20));
    assert!(stale_w.is_none());
    assert_eq!(after - before, 0, "Arena::get allocated on heap!");

    // 5. Intrusive IndexList traversal over Arena -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let sum: u32 = list.iter(&arena).map(|(_, n)| n.weight).sum();
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(sum, 60);
    assert_eq!(after - before, 0, "IndexList::iter allocated on heap!");

    // 6. Anti-injection backwards fenced-JSON scan -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let slice = find_last_fenced_json_slice(verifier_text);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(slice, Some(r#"{"decision":"FAIL","reason":"TODO"}"#));
    assert_eq!(after - before, 0, "find_last_fenced_json_slice allocated on heap!");

    // 7. First-paragraph 300-token report slice extractor -> MUST perform 0 heap allocations
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let first = first_paragraph_slice(long_report, 300);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    assert!(first.starts_with("结论："));
    assert!(!first.contains("第二段"));
    assert_eq!(after - before, 0, "first_paragraph_slice allocated on heap!");
}
