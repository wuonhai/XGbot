package session

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

func TestCompactionCutReadsWithoutCopyingMessages(t *testing.T) {
	sm := InMemory(t.TempDir())
	for range 96 {
		if _, err := sm.AppendMessage(userMsg("a short paragraph")); err != nil {
			t.Fatal(err)
		}
	}
	entries := sm.GetBranch()
	if got := testing.AllocsPerRun(20, func() {
		FindCutPoint(entries, 0, len(entries), 8192)
	}); got > 16 {
		t.Fatalf("read-only cut point selection took %.0f allocations", got)
	}
	prep := PrepareCompactionWithKeepRecent(entries, DefaultCompactionSettings(), 3)
	if prep == nil || len(prep.MessagesToSummarize) == 0 {
		t.Fatal("missing summary input")
	}
	prep.MessagesToSummarize[0].Content[0].Text = "changed"
	if entries[0].Message.PlainText() != "a short paragraph" {
		t.Fatal("summary input changed the caller's history")
	}
}

func BenchmarkPrepareCompaction(b *testing.B) {
	sm := InMemory(b.TempDir())
	for range 256 {
		if _, err := sm.AppendMessage(userMsg("a short paragraph")); err != nil {
			b.Fatal(err)
		}
	}
	entries := sm.GetBranch()
	settings := DefaultCompactionSettings()
	b.ReportAllocs()
	for b.Loop() {
		if PrepareCompactionWithKeepRecent(entries, settings, 128) == nil {
			b.Fatal("missing summary input")
		}
	}
}

func TestCompactionSettings_EffectiveBudget(t *testing.T) {
	s := DefaultCompactionSettings()

	// DeepSeek Harness 400K context / 128K output
	// ratioCap = floor(400000 * 0.80) = 320000
	// pressureBudget = 400000 - 128000 - 65536 = 206464
	// threshold = min(320000, 206464) = 206464
	// retain = floor((400000 - 128000) * 0.16) = 43520
	b := s.EffectiveBudget(400_000, 128_000)
	if b.ThresholdTokens != 206_464 {
		t.Fatalf("expected threshold 206464, got %d", b.ThresholdTokens)
	}
	if b.RetainTokens != 43_520 {
		t.Fatalf("expected retain 43520, got %d", b.RetainTokens)
	}
	if b.HeadroomTokens != DefaultHeadroomTokens {
		t.Fatalf("expected headroom %d, got %d", DefaultHeadroomTokens, b.HeadroomTokens)
	}
	if !ShouldCompactForBudget(206_464, 400_000, 128_000, s) {
		t.Fatalf("expected compaction at exact threshold for large window")
	}
	if ShouldCompactForBudget(206_463, 400_000, 128_000, s) {
		t.Fatalf("did not expect compaction below threshold")
	}

	// Small-window fallback: 32K window, 4K output (32K <= 4K + 65536)
	sb := s.EffectiveBudget(32_000, 4_000)
	if sb.ThresholdTokens != 32_000-DefaultReserveTokens {
		t.Fatalf("expected fallback threshold %d, got %d", 32_000-DefaultReserveTokens, sb.ThresholdTokens)
	}
	if sb.RetainTokens != DefaultKeepRecentTokens {
		t.Fatalf("expected fallback retain %d, got %d", DefaultKeepRecentTokens, sb.RetainTokens)
	}
}

func TestSpillPolicy_SpillsOversizedUTF8SafeAndNeverCwd(t *testing.T) {
	spillDir := t.TempDir()
	policy := NewSpillPolicy(spillDir).WithMaxInlineTokens(100) // ~400 bytes inline budget

	// 1. Skips `read` tool by default
	big := strings.Repeat("你好世界🌍", 200) // ~2800 bytes multi-byte UTF-8
	readOut := policy.ApplySpill("read", big)
	if readOut.Spilled || readOut.Text != big {
		t.Fatalf("expected read tool to be skipped")
	}

	// 2. Spills oversized bash output with UTF-8 safety
	bashOut := policy.ApplySpill("bash", big)
	if !bashOut.Spilled || bashOut.SpillPath == "" {
		t.Fatalf("expected bash output to spill: %+v", bashOut)
	}
	if !strings.HasPrefix(bashOut.SpillPath, spillDir) {
		t.Fatalf("expected spill path under spillDir %s, got %s", spillDir, bashOut.SpillPath)
	}
	if !utf8.ValidString(bashOut.Text) {
		t.Fatalf("spilled preview broke UTF-8 validity")
	}
	if !strings.Contains(bashOut.Text, SpillGap) || !strings.Contains(bashOut.Text, bashOut.SpillPath) {
		t.Fatalf("preview missing gap or file pointer: %s", bashOut.Text)
	}
	// Verify full raw text on disk matches byte-for-byte
	diskBytes, err := os.ReadFile(bashOut.SpillPath)
	if err != nil {
		t.Fatalf("ReadFile spill: %v", err)
	}
	if string(diskBytes) != big {
		t.Fatalf("spilled file content mismatch")
	}

	// 3. AfterToolCallHook preserves non-text blocks and records spillSha256
	hook := policy.AfterToolCallHook()
	imgBlock := ai.ContentBlock{Type: "image", Data: "AAAA", MimeType: "image/png"}
	res, err := hook(context.Background(), "tc1", "bash", nil, agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(big), imgBlock},
		Details: map[string]any{"exitCode": 0},
	}, 10)
	if err != nil {
		t.Fatalf("AfterToolCallHook error: %v", err)
	}
	if len(res.Content) != 2 || res.Content[1].Type != "image" {
		t.Fatalf("expected image block preserved, got %+v", res.Content)
	}
	dm, ok := res.Details.(map[string]any)
	if !ok || dm["spillSha256"] == "" || dm["exitCode"] != 0 {
		t.Fatalf("expected spillSha256 and existing details preserved, got %+v", res.Details)
	}
	_ = filepath.Clean(spillDir)
}

func TestPruneOversizedToolResults_UTF8SafeAndPreservesPairing(t *testing.T) {
	huge := strings.Repeat("中", 2000) + strings.Repeat("文", 2000) // 4000 runes
	msgs := []ai.Message{
		userMsg("analyze logs"),
		{
			Role: "assistant",
			Content: []ai.ContentBlock{
				ai.ToolCallBlock("call_1", "bash", map[string]any{"cmd": "cat log"}),
			},
			Timestamp: 1,
		},
		{
			Role:       "toolResult",
			ToolCallID: "call_1",
			ToolName:   "bash",
			Content: []ai.ContentBlock{
				ai.TextBlock(huge),
				{Type: "image", Data: "xyz", MimeType: "image/png"},
			},
			Timestamp: 2,
		},
		{
			Role:       "toolResult",
			ToolCallID: "call_2",
			ToolName:   "bash",
			Content:    []ai.ContentBlock{ai.TextBlock("small output")},
			Timestamp:  3,
		},
	}

	out := PruneOversizedToolResults(msgs, 500, 100, 50)
	if out.Stats.PrunedCount != 1 {
		t.Fatalf("expected 1 pruned toolResult, got %+v", out.Stats)
	}
	if out.Stats.CharsBefore != 4000 || out.Stats.CharsAfter >= 4000 || out.Stats.TokensSavedEstimate <= 0 {
		t.Fatalf("unexpected prune stats: %+v", out.Stats)
	}
	prunedText := out.Messages[2].Content[0].Text
	if !utf8.ValidString(prunedText) || !strings.Contains(prunedText, ToolResultPruneMarker) {
		t.Fatalf("expected UTF-8 valid pruned text with marker")
	}
	if len(out.Messages[2].Content) != 2 || out.Messages[2].Content[1].Type != "image" {
		t.Fatalf("expected image block preserved")
	}
	if out.Messages[2].ToolCallID != "call_1" || out.Messages[3].Content[0].Text != "small output" {
		t.Fatalf("toolCallID or small toolResult altered")
	}
}

func TestFindCutPoint_NeverSplitsToolCallFromToolResult(t *testing.T) {
	sm := InMemory("/proj")
	// Turn 1: user + assistant(toolCall c1) + huge toolResult(c1)
	_, _ = sm.AppendMessage(userMsg("start task"))
	_, _ = sm.AppendMessage(ai.Message{
		Role:      "assistant",
		Content:   []ai.ContentBlock{ai.ToolCallBlock("c1", "read", map[string]any{"path": "a.go"})},
		Timestamp: 10,
	})
	_, _ = sm.AppendMessage(ai.Message{
		Role:       "toolResult",
		ToolCallID: "c1",
		ToolName:   "read",
		Content:    []ai.ContentBlock{ai.TextBlock(strings.Repeat("x", 1600))}, // 400 tokens
		Timestamp:  11,
	})
	// Step 2: assistant(toolCall c2, c3) + toolResult(c2) + toolResult(c3)
	step2AsstID, _ := sm.AppendMessage(ai.Message{
		Role: "assistant",
		Content: []ai.ContentBlock{
			ai.ToolCallBlock("c2", "read", map[string]any{"path": "b.go"}),
			ai.ToolCallBlock("c3", "edit", map[string]any{"path": "c.go"}),
		},
		Timestamp: 12,
	})
	_, _ = sm.AppendMessage(ai.Message{
		Role:       "toolResult",
		ToolCallID: "c2",
		ToolName:   "read",
		Content:    []ai.ContentBlock{ai.TextBlock(strings.Repeat("y", 800))}, // 200 tokens
		Timestamp:  13,
	})
	_, _ = sm.AppendMessage(ai.Message{
		Role:       "toolResult",
		ToolCallID: "c3",
		ToolName:   "edit",
		Content:    []ai.ContentBlock{ai.TextBlock(strings.Repeat("z", 800))}, // 200 tokens
		Timestamp:  14,
	})

	entries := sm.GetBranch()
	// Check pairing table: before toolResult entries (indices 2, 4, 5), pairing is NOT balanced!
	if ToolPairingBalancedBefore(entries, 2) || ToolPairingBalancedBefore(entries, 4) || ToolPairingBalancedBefore(entries, 5) {
		t.Fatalf("expected unbalanced tool pairing before toolResult entries")
	}
	if !ToolPairingBalancedBefore(entries, 0) || !ToolPairingBalancedBefore(entries, 3) || !ToolPairingBalancedBefore(entries, 6) {
		t.Fatalf("expected balanced pairing at indices 0, 3, 6")
	}

	// Keep ~150 tokens: falls inside toolResult c3 (index 5), so cut MUST snap back to index 3 (step2AsstID)!
	cut := FindCutPoint(entries, 0, len(entries), 150)
	if entries[cut.FirstKeptEntryIndex].ID != step2AsstID {
		t.Fatalf("expected cut to snap back to step2 assistant (%s), got index %d (%s)", step2AsstID, cut.FirstKeptEntryIndex, entries[cut.FirstKeptEntryIndex].ID)
	}
	if !cut.IsSplitTurn {
		t.Fatalf("expected IsSplitTurn=true inside single-prompt multi-step tool loop")
	}
}

func TestCompactWarmPrefix_SortedToolsCacheRetentionAndShrinkGate(t *testing.T) {
	sm := InMemory("/proj")
	_, _ = sm.AppendMessage(userMsg(strings.Repeat("Long user requirement context. ", 80)))
	_, _ = sm.AppendMessage(ai.Message{
		Role: "assistant",
		Content: []ai.ContentBlock{
			ai.TextBlock(strings.Repeat("Detailed analysis. ", 80)),
			ai.ToolCallBlock("c1", "read", map[string]any{"path": "src/main.go"}),
			ai.ToolCallBlock("c2", "edit", map[string]any{"path": "src/app.go"}),
		},
		Timestamp: 1,
	})
	_, _ = sm.AppendMessage(ai.Message{
		Role:       "toolResult",
		ToolCallID: "c1",
		ToolName:   "read",
		Content:    []ai.ContentBlock{ai.TextBlock(strings.Repeat("file content ", 60))},
		Timestamp:  2,
	})
	_, _ = sm.AppendMessage(ai.Message{
		Role:       "toolResult",
		ToolCallID: "c2",
		ToolName:   "edit",
		Content:    []ai.ContentBlock{ai.TextBlock("edited ok")},
		Timestamp:  3,
	})
	_, _ = sm.AppendMessage(userMsg("next question"))

	prep := PrepareCompactionWithKeepRecent(sm.GetBranch(), DefaultCompactionSettings(), 2)
	if prep == nil {
		t.Fatalf("expected non-nil CompactionPreparation")
	}

	var capturedCtx ai.Context
	var capturedOpts ai.StreamOptions
	mockStream := func(_ context.Context, _ ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		capturedCtx = llmCtx
		if opts != nil {
			capturedOpts = *opts
		}
		es := ai.NewEventStream(4)
		msg := ai.Message{
			Role:       "assistant",
			Content:    []ai.ContentBlock{ai.TextBlock("## Goal\nConcise checkpoint summary.")},
			StopReason: ai.StopReasonStop,
			Usage:      &ai.Usage{Input: 500, Output: 20},
		}
		es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonStop})
		es.End(&msg)
		return es
	}

	warm := WarmPrefixContext{
		SystemPrompt: "STATIC_SYSTEM_PROMPT",
		Tools: []ai.Tool{
			{Name: "write"},
			{Name: "bash"},
			{Name: "read"},
		},
		SessionID: "sess-kv-123",
	}
	model := ai.Model{ID: "deepseek-flash", MaxTokens: 128_000}

	res, err := CompactWarmPrefix(context.Background(), prep, warm, model, mockStream, nil, "")
	if err != nil {
		t.Fatalf("CompactWarmPrefix failed: %v", err)
	}
	if capturedCtx.SystemPrompt != "STATIC_SYSTEM_PROMPT" {
		t.Fatalf("system prompt not preserved: %q", capturedCtx.SystemPrompt)
	}
	if len(capturedCtx.Tools) != 3 || capturedCtx.Tools[0].Name != "bash" || capturedCtx.Tools[1].Name != "read" || capturedCtx.Tools[2].Name != "write" {
		t.Fatalf("expected lexicographically sorted tools, got %+v", capturedCtx.Tools)
	}
	if capturedOpts.CacheRetention != ai.CacheRetentionShort || capturedOpts.SessionID != "sess-kv-123" {
		t.Fatalf("unexpected warm prefix options: %+v", capturedOpts)
	}
	if !strings.Contains(res.Summary, "<read-files>\nsrc/main.go\n</read-files>") || !strings.Contains(res.Summary, "<modified-files>\nsrc/app.go\n</modified-files>") {
		t.Fatalf("expected file ops appended to summary, got:\n%s", res.Summary)
	}

	// Shrink gate test: oversized summary must be rejected
	bloatedStream := func(_ context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		es := ai.NewEventStream(4)
		msg := ai.Message{
			Role:       "assistant",
			Content:    []ai.ContentBlock{ai.TextBlock(strings.Repeat("Way too verbose summary text. ", 500))},
			StopReason: ai.StopReasonStop,
		}
		es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonStop})
		es.End(&msg)
		return es
	}
	if _, err := CompactWarmPrefix(context.Background(), prep, warm, model, bloatedStream, nil, ""); err == nil {
		t.Fatalf("expected shrink gate to reject bloated summary")
	}
}
