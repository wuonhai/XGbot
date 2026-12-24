//! Rust verified zero-heap-allocation budget tests (equivalent to Blood's `@budget(max_heap_allocs: 0)`).
//! Uses a custom `#[global_allocator]` counting wrapper to assert EXACTLY 0 heap allocations
//! on hot clean-text secret scanning, workspace path jail validation, and fast SSE delta parsing!

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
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

#[test]
fn budget_zero_heap_allocs_on_hot_paths() {
    let clean_log = "2026-12-24 INFO workspace build succeeded in 18ms, 0 warnings, status=ok";
    let secrets = ["my-configured-provider-secret-9876"];
    let sse_chunk = r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Platform fee updated to 6%","reasoning_content":"compute"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":240}}"#;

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
}
