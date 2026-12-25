package bunny

import (
	"fmt"
	"strings"

	"github.com/wuonhai/XGbot/internal/simdaccel"
)

const (
	// SoftCompactionRatio triggers early 60% soft compaction (MiniMax Bunny design).
	SoftCompactionRatio = 0.60
	// HardCompactionRatio triggers mandatory 95% hard compaction.
	HardCompactionRatio = 0.95
	// ToolWatermarkBytes flags oversized tool results (>256 KiB) for immediate trimming.
	ToolWatermarkBytes = 256 * 1024
	// DefaultContextWindow is the standard context window when unspecified.
	DefaultContextWindow = 200_000
	// LedgerConstraintShare is the 70% share dedicated to constraints/decisions/goals.
	LedgerConstraintShare = 0.70
	// LedgerProgressShare is the 30% share dedicated to progress/notes.
	LedgerProgressShare = 0.30
	// RebuildActiveShare allocates 58% of post-compaction budget to Work-State Ledger + recent turns.
	RebuildActiveShare = 0.58
	// RebuildHistoryShare allocates 42% of post-compaction budget to condensed history summary.
	RebuildHistoryShare = 0.42
)

// CompactionMessage is a lightweight message view evaluated by Bunny's early compaction engine.
type CompactionMessage struct {
	ID      string `json:"id"`
	Role    string `json:"role"`
	Content string `json:"content"`
}

// LedgerKind classifies entries in Bunny's 70/30 Work-State Ledger.
type LedgerKind string

const (
	LedgerConstraint LedgerKind = "constraint"
	LedgerDecision   LedgerKind = "decision"
	LedgerGoal       LedgerKind = "goal"
	LedgerProgress   LedgerKind = "progress"
	LedgerNote       LedgerKind = "note"
)

// LedgerEntry is a single item stored in Bunny's generational Work-State Ledger Arena.
type LedgerEntry struct {
	ID        string     `json:"id"`
	SpaceID   string     `json:"space_id"`
	Kind      LedgerKind `json:"kind"`
	Content   string     `json:"content"`
	Active    bool       `json:"active"`
	CreatedMs int64      `json:"created_ms"`
}

// ContextHealth reports current context utilization against Bunny's 60% soft and 95% hard lines.
type ContextHealth struct {
	ContextWindow       int     `json:"context_window"`
	EstimatedTokens     int     `json:"estimated_tokens"`
	Utilization         float64 `json:"utilization"`
	SoftLineTokens      int     `json:"soft_line_tokens"`
	HardLineTokens      int     `json:"hard_line_tokens"`
	NeedsSoftCompaction bool    `json:"needs_soft_compaction"`
	NeedsHardCompaction bool    `json:"needs_hard_compaction"`
	OversizedToolCount  int     `json:"oversized_tool_count"`
	Status              string  `json:"status"` // "healthy" | "soft_compact" | "hard_compact"
}

// CompactionResult describes the rebuilt 6-share (58%/42%) context and 70/30 ledger injection.
type CompactionResult struct {
	Mode              string              `json:"mode"` // "noop" | "soft_60" | "hard_95_fallback"
	BeforeTokens      int                 `json:"before_tokens"`
	AfterTokens       int                 `json:"after_tokens"`
	SavedTokens       int                 `json:"saved_tokens"`
	DroppedMessages   int                 `json:"dropped_messages"`
	TrimmedToolBlocks int                 `json:"trimmed_tool_blocks"`
	LedgerSummary          string              `json:"ledger_summary"`
	HistorySummary         string              `json:"history_summary"`
	BackstoppedIdentifiers []string            `json:"backstopped_identifiers,omitempty"`
	RetainedMessages       []CompactionMessage `json:"retained_messages"`
}

// EvaluateContextHealth measures context pressure using AVX2-accelerated token estimation.
func EvaluateContextHealth(messages []CompactionMessage, contextWindow int) ContextHealth {
	if contextWindow <= 0 {
		contextWindow = DefaultContextWindow
	}
	total := 0
	oversized := 0
	for _, m := range messages {
		total += simdaccel.EstimateTokens(m.Content) + 4
		if m.Role == "tool" && len(m.Content) > ToolWatermarkBytes {
			oversized++
		}
	}
	softLine := int(float64(contextWindow) * SoftCompactionRatio)
	hardLine := int(float64(contextWindow) * HardCompactionRatio)
	util := float64(total) / float64(contextWindow)

	status := "healthy"
	if total >= hardLine {
		status = "hard_compact"
	} else if total >= softLine || oversized > 0 {
		status = "soft_compact"
	}
	return ContextHealth{
		ContextWindow:       contextWindow,
		EstimatedTokens:     total,
		Utilization:         util,
		SoftLineTokens:      softLine,
		HardLineTokens:      hardLine,
		NeedsSoftCompaction: total >= softLine || oversized > 0,
		NeedsHardCompaction: total >= hardLine,
		OversizedToolCount:  oversized,
		Status:              status,
	}
}

// FormatWorkerConstraints formats active ledger entries under the 70/30 weight rule,
// capped strictly at <= maxTokens (default 500 tokens) for Worker injection.
func FormatWorkerConstraints(entries []LedgerEntry, maxTokens int) string {
	if maxTokens <= 0 {
		maxTokens = 500
	}
	hardBudget := int(float64(maxTokens) * LedgerConstraintShare)
	progBudget := maxTokens - hardBudget

	var hardLines, progLines []string
	hardToks, progToks := 0, 0

	for i := len(entries) - 1; i >= 0; i-- {
		e := entries[i]
		if !e.Active || strings.TrimSpace(e.Content) == "" {
			continue
		}
		line := fmt.Sprintf("- [%s] %s", e.Kind, strings.TrimSpace(e.Content))
		t := simdaccel.EstimateTokens(line) + 1
		switch e.Kind {
		case LedgerConstraint, LedgerDecision, LedgerGoal:
			if hardToks+t <= hardBudget || len(hardLines) == 0 {
				hardLines = append(hardLines, line)
				hardToks += t
			}
		default:
			if progToks+t <= progBudget || len(progLines) == 0 {
				progLines = append(progLines, line)
				progToks += t
			}
		}
	}

	var b strings.Builder
	b.WriteString("## Worker Constraints (70/30 Ledger, <=500t)\n")
	if len(hardLines) > 0 {
		b.WriteString("### Core Constraints & Decisions (70%)\n")
		for i := len(hardLines) - 1; i >= 0; i-- {
			b.WriteString(hardLines[i])
			b.WriteByte('\n')
		}
	}
	if len(progLines) > 0 {
		b.WriteString("### Active Progress & Notes (30%)\n")
		for i := len(progLines) - 1; i >= 0; i-- {
			b.WriteString(progLines[i])
			b.WriteByte('\n')
		}
	}
	if len(hardLines) == 0 && len(progLines) == 0 {
		b.WriteString("- (no active constraints)\n")
	}
	return b.String()
}

// Compact6Share executes Bunny's 6-share (58% active/ledger + 42% condensed history) rebuild
// with deterministic zero-LLM fallback and 256 KiB tool-watermark trimming.
func Compact6Share(messages []CompactionMessage, ledger []LedgerEntry, contextWindow int) CompactionResult {
	health := EvaluateContextHealth(messages, contextWindow)
	if !health.NeedsSoftCompaction && !health.NeedsHardCompaction {
		return CompactionResult{
			Mode:             "noop",
			BeforeTokens:     health.EstimatedTokens,
			AfterTokens:      health.EstimatedTokens,
			LedgerSummary:    FormatWorkerConstraints(ledger, 500),
			RetainedMessages: messages,
		}
	}

	mode := "soft_60"
	if health.NeedsHardCompaction {
		mode = "hard_95_fallback"
	}

	// Step 1: Trim any tool outputs exceeding 256 KiB watermark.
	trimmedTools := 0
	cleaned := make([]CompactionMessage, len(messages))
	for i, m := range messages {
		if m.Role == "tool" && len(m.Content) > ToolWatermarkBytes {
			trimmedTools++
			head := m.Content[:1024]
			tail := m.Content[len(m.Content)-512:]
			m.Content = head + "\n...[trimmed >256KiB tool output]...\n" + tail
		}
		cleaned[i] = m
	}

	// Step 2: 6-share budget split (target <= 45% of window after compaction).
	targetBudget := int(float64(health.ContextWindow) * 0.45)
	if targetBudget < 600 {
		targetBudget = 600
	}
	activeBudget := int(float64(targetBudget) * RebuildActiveShare)  // 58%
	historyBudget := int(float64(targetBudget) * RebuildHistoryShare) // 42%

	ledgerSummary := FormatWorkerConstraints(ledger, 500)
	ledgerToks := simdaccel.EstimateTokens(ledgerSummary)
	recentBudget := activeBudget - ledgerToks
	if recentBudget < 200 {
		recentBudget = 200
	}

	// Keep newest messages within recentBudget.
	keepStart := len(cleaned)
	usedRecent := 0
	for i := len(cleaned) - 1; i >= 0; i-- {
		t := simdaccel.EstimateTokens(cleaned[i].Content) + 4
		if usedRecent+t > recentBudget && keepStart < len(cleaned) {
			break
		}
		usedRecent += t
		keepStart = i
	}

	// Condense older dropped messages into deterministic history summary within 42% share.
	var hist strings.Builder
	hist.WriteString("## Condensed History (42% Share)\n")
	histToks := 10
	for i := 0; i < keepStart; i++ {
		m := cleaned[i]
		if m.Role == "tool" || m.Role == "card" {
			continue
		}
		snippet := strings.TrimSpace(strings.ReplaceAll(m.Content, "\n", " "))
		if len(snippet) > 160 {
			snippet = snippet[:160] + "..."
		}
		line := fmt.Sprintf("- [%s] %s\n", m.Role, snippet)
		t := simdaccel.EstimateTokens(line)
		if histToks+t > historyBudget {
			break
		}
		hist.WriteString(line)
		histToks += t
	}
	historySummary := hist.String()
	extractedIdents := ExtractIdentifiers(cleaned[:keepStart])
	combinedCheckpoint := ledgerSummary + "\n" + historySummary
	combinedCheckpoint, backstopped := BackstopDroppedIdentifiers(combinedCheckpoint, extractedIdents)

	retained := make([]CompactionMessage, 0, len(cleaned)-keepStart+1)
	retained = append(retained, CompactionMessage{
		ID:      "compaction-checkpoint",
		Role:    "system",
		Content: combinedCheckpoint,
	})
	retained = append(retained, cleaned[keepStart:]...)

	afterTokens := 0
	for _, m := range retained {
		afterTokens += simdaccel.EstimateTokens(m.Content) + 4
	}
	saved := health.EstimatedTokens - afterTokens
	if saved < 0 {
		saved = 0
	}
	return CompactionResult{
		Mode:                   mode,
		BeforeTokens:           health.EstimatedTokens,
		AfterTokens:            afterTokens,
		SavedTokens:            saved,
		DroppedMessages:        keepStart,
		TrimmedToolBlocks:      trimmedTools,
		LedgerSummary:          ledgerSummary,
		HistorySummary:         historySummary,
		BackstoppedIdentifiers: backstopped,
		RetainedMessages:       retained,
	}
}
