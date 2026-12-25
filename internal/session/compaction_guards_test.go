package session

import (
	"context"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestCompactionAntiThrashAndCacheStableClear(t *testing.T) {
	at := NewCompactionAntiThrash()
	if !at.ShouldCompact(130_000, 200_000, 0.60) {
		t.Fatal("expected armed compaction above 60% soft threshold")
	}
	// User cancel MUST NOT poison circuit breaker (PM-469).
	at.RecordCompactionOutcome(context.Canceled)
	if at.Phase != AntiThrashArmed {
		t.Fatalf("expected context.Canceled to keep Armed phase, got %s", at.Phase)
	}
	// Successful compaction moves to Verify -> still >= softLine suspends!
	at.RecordCompactionOutcome(nil)
	if at.ShouldCompact(125_000, 200_000, 0.60) {
		t.Fatal("expected Verify failure to suspend below hard ceiling")
	}
	if at.Phase != AntiThrashSuspended {
		t.Fatalf("expected Suspended phase, got %s", at.Phase)
	}
	// Growth re-arms!
	if !at.ShouldCompact(150_000, 200_000, 0.60) {
		t.Fatal("expected significant growth to re-arm compaction")
	}

	// Cache-stable tool output clearing moves boundary only when >= 8,000 tokens saved.
	big := strings.Repeat("log line with verbose payload data 1234567890\n", 1200)
	msgs := []ai.Message{
		{Role: "toolResult", ToolCallID: "c1", Content: []ai.ContentBlock{ai.TextBlock(big)}},
		{Role: "toolResult", ToolCallID: "c2", Content: []ai.ContentBlock{ai.TextBlock("recent 1")}},
		{Role: "toolResult", ToolCallID: "c3", Content: []ai.ContentBlock{ai.TextBlock("recent 2")}},
		{Role: "toolResult", ToolCallID: "c4", Content: []ai.ContentBlock{ai.TextBlock("recent 3")}},
	}
	out, clearedThrough, cnt, saved := ClearOldToolOutputsCacheStable(msgs, "", 20_000)
	if cnt != 1 || clearedThrough != "c1" || saved < CacheStableMinSavedTokens {
		t.Fatalf("expected c1 cleared saving >=8k tokens, got cnt=%d through=%q saved=%d", cnt, clearedThrough, saved)
	}
	if !strings.Contains(out[0].Content[0].Text, "tool output cleared") {
		t.Fatalf("unexpected cleared text: %s", out[0].Content[0].Text)
	}

	// Verbatim identifier backstop preserves dropped paths/handles/URLs.
	idents := ExtractIdentifiersFromMessages([]ai.Message{
		{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("Check internal/server/router.go and https://api.example.com/v2 with `ORDER_ID_9981`.")}},
	})
	sum, missing := BackstopDroppedIdentifiers("We discussed the issue.", idents)
	if len(missing) < 3 || !strings.Contains(sum, "internal/server/router.go") || !strings.Contains(sum, "ORDER_ID_9981") {
		t.Fatalf("expected dropped identifiers backstopped, missing=%v sum=%s", missing, sum)
	}
}
