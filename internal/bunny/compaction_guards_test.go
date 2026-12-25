package bunny

import (
	"context"
	"fmt"
	"strings"
	"testing"
)

func TestCompactionAntiThrashCacheStableClearAndIdentifierBackstop(t *testing.T) {
	// 1. Usage-anchored Anti-Thrash state machine + PM-469 context.Canceled exemption.
	at := NewCompactionAntiThrash()
	if !at.ShouldCompact(65_000, 100_000) {
		t.Fatal("expected armed state to trigger at 65% (>=60%)")
	}
	// User cancel MUST NOT move out of Armed or suspend!
	at.RecordCompactionOutcome(context.Canceled)
	if at.Phase != AntiThrashArmed {
		t.Fatalf("PM-469 violation: context.Canceled changed phase to %s", at.Phase)
	}
	// Successful compaction enters Verify.
	at.RecordCompactionOutcome(nil)
	if at.Phase != AntiThrashVerify {
		t.Fatalf("expected Verify phase, got %s", at.Phase)
	}
	// If next real usage is STILL 65% (didn't shrink), suspend instead of thrashing!
	if at.ShouldCompact(65_000, 100_000) {
		t.Fatal("expected anti-thrash to suppress immediate re-compaction in Verify")
	}
	if at.Phase != AntiThrashSuspended {
		t.Fatalf("expected Suspended phase, got %s", at.Phase)
	}
	// Small growth (+2k) stays suspended.
	if at.ShouldCompact(67_000, 100_000) {
		t.Fatal("expected small growth to remain suspended")
	}
	// Significant growth (+10% window = +10k -> 75k) re-arms and compacts!
	if !at.ShouldCompact(76_000, 100_000) {
		t.Fatal("expected +10% growth to re-arm and trigger compaction")
	}
	// Cross-model-family switch resets wire ratio and re-arms.
	at.CalibrateWireRatio("deepseek", 12_000, 10_000)
	at.CalibrateWireRatio("anthropic", 0, 0)
	if at.WireToEstRatio != 1.0 || at.Phase != AntiThrashArmed {
		t.Fatalf("expected model-family switch to reset ratio=1.0 and re-arm, got %+v", at)
	}

	// 2. Cache-stable tool output clearing: skips moving boundary when savings < 8k tokens,
	// advances boundary cleanly when savings >= 8k tokens, and replays deterministically!
	smallToolMsgs := []CompactionMessage{
		{ID: "t1", Role: "tool", Content: strings.Repeat("x", 1000)},
		{ID: "t2", Role: "tool", Content: strings.Repeat("y", 1000)},
		{ID: "t3", Role: "tool", Content: strings.Repeat("z", 1000)},
		{ID: "t4", Role: "tool", Content: strings.Repeat("w", 1000)},
	}
	rSmall := ClearOldToolOutputsCacheStable(smallToolMsgs, "", 100_000)
	if rSmall.BoundaryMoved || rSmall.ClearedCount != 0 {
		t.Fatalf("expected <8k savings to preserve cache boundary, got %+v", rSmall)
	}

	bigToolMsgs := []CompactionMessage{
		{ID: "t1", Role: "tool", Content: strings.Repeat("alpha beta gamma delta ", 1600)}, // ~9.2k tokens
		{ID: "t2", Role: "tool", Content: strings.Repeat("recent1 ", 40)},
		{ID: "t3", Role: "tool", Content: strings.Repeat("recent2 ", 40)},
		{ID: "t4", Role: "tool", Content: strings.Repeat("recent3 ", 40)},
	}
	rBig := ClearOldToolOutputsCacheStable(bigToolMsgs, "", 20_000)
	if !rBig.BoundaryMoved || rBig.ClearedThrough != "t1" || rBig.ClearedCount != 1 || rBig.SavedTokens < CacheStableMinSavedTokens {
		t.Fatalf("expected >=8k savings to advance boundary to t1, got %+v", rBig)
	}

	// 3. PM-357 Identifier extraction & deterministic verbatim backstop in Compact6Share.
	var msgs []CompactionMessage
	msgs = append(msgs, CompactionMessage{
		ID:      "m0",
		Role:    "user",
		Content: "Preserve `internal/server/originguard.go`, https://api.example.internal/v2/health, and CRITICAL_POLICY_9988 verbatim.",
	})
	for i := 1; i <= 8; i++ {
		msgs = append(msgs, CompactionMessage{
			ID:      fmt.Sprintf("m%d", i),
			Role:    "user",
			Content: strings.Repeat("padding conversation turn text to trigger soft compaction ", 6),
		})
	}
	res := Compact6Share(msgs, nil, 1000)
	if res.Mode != "soft_60" {
		t.Fatalf("expected soft_60 compaction, got %+v", res)
	}
	checkpoint := res.RetainedMessages[0].Content
	for _, mustKeep := range []string{"internal/server/originguard.go", "https://api.example.internal/v2/health", "CRITICAL_POLICY_9988"} {
		if !strings.Contains(checkpoint, mustKeep) {
			t.Fatalf("PM-357 identifier amnesia: missing %q in checkpoint:\n%s", mustKeep, checkpoint)
		}
	}
}
