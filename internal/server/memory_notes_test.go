package server

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"
)

func TestMemoryNoteStoreSingleWriterInboxUsageAndTombstones(t *testing.T) {
	store, err := OpenMemoryNoteStore(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}

	// 1. Secret rejection on both inbox and topics.
	if _, err := store.AddObservation(MemoryObservation{
		Kind:      "user_note",
		Action:    "remember",
		Statement: "deepseek api_key = sk-1234567890abcdef",
	}); err == nil {
		t.Fatal("expected secret observation to be rejected")
	}
	if _, _, err := store.CommitTopic(MemoryNote{
		Slug:    "keys",
		Title:   "API Keys",
		Content: "api_key = sk-1234567890abcdef",
	}, true); err == nil {
		t.Fatal("expected secret topic to be rejected")
	}

	// 2. Append-only remember tool writes to inbox/, never directly to topics/.
	remTool := CreateMemoryRememberTool(store, "sess-1")
	if _, err := remTool.Execute(context.Background(), "tc-rem", map[string]any{
		"action":     "remember",
		"statement":  "北店美团抽佣为 9%，每月 5 日结清",
		"topic_hint": "北店分账规则",
	}, nil); err != nil {
		t.Fatalf("memory_remember failed: %v", err)
	}
	if len(store.ListTopics()) != 0 {
		t.Fatalf("expected topics/ to stay untouched before Stage 2, got %d", len(store.ListTopics()))
	}
	if len(store.ListInbox()) != 1 {
		t.Fatalf("expected 1 inbox observation, got %d", len(store.ListInbox()))
	}
	if elig := store.Eligibility(nowMillis()); !elig.Eligible || elig.Reason != "user_note" {
		t.Fatalf("expected explicit user_note to make consolidation eligible, got %+v", elig)
	}
	// Frozen session block immediately surfaces pending user_note even before consolidation.
	if blk := store.FormatSessionMemoryBlock(); !strings.Contains(blk, "北店美团抽佣为 9%") {
		t.Fatalf("expected FormatSessionMemoryBlock to include pending user_note, got:\n%s", blk)
	}

	// 3. Stage 2 topic commit + usage tracking via memory_read.
	if _, _, err := store.CommitTopic(MemoryNote{
		Slug:    "store-north",
		Title:   "北店分账规则",
		Summary: "美团抽佣 9%，每月 5 日结算",
		Content: "经合同核实：北店美团抽佣率 9%，每月 5 日统一结算。",
	}, true); err != nil {
		t.Fatal(err)
	}
	readTool := CreateMemoryReadTool(store)
	res, err := readTool.Execute(context.Background(), "tc-read", map[string]any{"action": "read", "slug": "store-north"}, nil)
	if err != nil || !strings.Contains(res.Content[0].Text, "9%") {
		t.Fatalf("memory_read failed: res=%#v err=%v", res, err)
	}
	got, err := store.GetTopic("store-north")
	if err != nil || got.UsageCount != 1 || got.LastUsedAt == 0 {
		t.Fatalf("expected usage_count=1 after memory_read, got %+v err=%v", got, err)
	}

	// 4. 14-day tombstone blocks automated Stage 2 resurrection.
	deleted, err := store.DeleteTopic("store-north", true)
	if err != nil || !deleted {
		t.Fatalf("DeleteTopic failed: deleted=%v err=%v", deleted, err)
	}
	if _, _, err := store.CommitTopic(MemoryNote{
		Slug:    "store-north",
		Title:   "北店分账规则",
		Content: "自动整理尝试复活",
	}, true); !errors.Is(err, ErrMemoryTombstoned) {
		t.Fatalf("expected ErrMemoryTombstoned, got %v", err)
	}

	// 5. Bounded MEMORY.md line/byte ceiling even with 150 topics.
	for i := 0; i < 140; i++ {
		if _, _, err := store.CommitTopic(MemoryNote{
			Slug:    fmt.Sprintf("topic-%03d", i),
			Title:   fmt.Sprintf("规则 %03d", i),
			Summary: "规则摘要",
			Content: "正文内容",
		}, true); err != nil {
			t.Fatal(err)
		}
	}
	idx := store.ReadMemoryIndex()
	if len(strings.Split(strings.TrimSpace(idx), "\n")) > MemoryIndexMaxLines || len(idx) > MemoryIndexMaxBytes+128 {
		t.Fatalf("MEMORY.md exceeded bounds: lines=%d bytes=%d", len(strings.Split(strings.TrimSpace(idx), "\n")), len(idx))
	}

	// 6. Threshold gating for pure capture observations (<10 and <24h -> not eligible; >=10 -> eligible).
	store2, err := OpenMemoryNoteStore(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	baseNow := time.Now().UnixMilli()
	for i := 0; i < 9; i++ {
		if _, err := store2.AddObservation(MemoryObservation{
			Kind:      "capture",
			Action:    "remember",
			Statement: fmt.Sprintf("观察事实 %d", i),
			CreatedAt: baseNow,
		}); err != nil {
			t.Fatal(err)
		}
	}
	if elig := store2.Eligibility(baseNow + 1000); elig.Eligible {
		t.Fatalf("expected 9 fresh captures to stay below threshold, got %+v", elig)
	}
	if elig := store2.Eligibility(baseNow + MemoryConsolidateMaxPendingAgeMs + 1000); !elig.Eligible || elig.Reason != "age_threshold" {
		t.Fatalf("expected 24h age threshold to trigger consolidation, got %+v", elig)
	}
	if _, err := store2.AddObservation(MemoryObservation{
		Kind:      "capture",
		Action:    "remember",
		Statement: "观察事实 10",
		CreatedAt: baseNow,
	}); err != nil {
		t.Fatal(err)
	}
	if elig := store2.Eligibility(baseNow + 1000); !elig.Eligible || elig.Reason != "pending_threshold" {
		t.Fatalf("expected 10 pending captures to trigger consolidation, got %+v", elig)
	}
}
