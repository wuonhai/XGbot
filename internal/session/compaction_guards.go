package session

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strings"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	// CacheStableMinClearChars skips tiny tool results when clearing old outputs.
	CacheStableMinClearChars = 600
	// CacheStableKeepLastResults keeps the newest 3 tool outputs intact.
	CacheStableKeepLastResults = 3
	// CacheStableMinSavedTokens only moves toolOutputsClearedThrough when saving >= 8,000 tokens
	// so prompt prefix caches stay hot across subsequent turns.
	CacheStableMinSavedTokens = 8_000
	// MaxExtractedIdentifiers caps the automated verbatim identifier checklist.
	MaxExtractedIdentifiers = 200
)

// AntiThrashPhase models the post-compaction convergence circuit breaker (Alma PM-469).
type AntiThrashPhase string

const (
	AntiThrashArmed     AntiThrashPhase = "armed"
	AntiThrashVerify    AntiThrashPhase = "verify"
	AntiThrashSuspended AntiThrashPhase = "suspended"
)

// CompactionAntiThrash prevents repeated unproductive compactions when context cannot shrink
// below threshold, while exempting context.Canceled and re-arming cleanly on growth or
// model-family changes.
type CompactionAntiThrash struct {
	Phase             AntiThrashPhase `json:"phase"`
	SuspendedAtTokens int             `json:"suspended_at_tokens"`
	LastModelFamily   string          `json:"last_model_family"`
	WireToEstRatio    float64         `json:"wire_to_est_ratio"`
	Suspensions       int             `json:"suspensions"`
}

// NewCompactionAntiThrash creates an armed anti-thrash state machine.
func NewCompactionAntiThrash() CompactionAntiThrash {
	return CompactionAntiThrash{
		Phase:          AntiThrashArmed,
		WireToEstRatio: 1.0,
	}
}

// CalibrateWireRatio updates the empirical API-wire-to-heuristic ratio and resets on model-family switch.
func (a *CompactionAntiThrash) CalibrateWireRatio(modelFamily string, wireInputTokens, estTokens int) {
	if modelFamily != "" && a.LastModelFamily != "" && modelFamily != a.LastModelFamily {
		a.WireToEstRatio = 1.0
		a.Phase = AntiThrashArmed
		a.SuspendedAtTokens = 0
	}
	if modelFamily != "" {
		a.LastModelFamily = modelFamily
	}
	if wireInputTokens > 0 && estTokens > 0 {
		r := float64(wireInputTokens) / float64(estTokens)
		if r < 0.4 {
			r = 0.4
		} else if r > 3.0 {
			r = 3.0
		}
		a.WireToEstRatio = r
	}
}

// ShouldCompact checks whether compaction should trigger given actual/estimated tokens,
// contextWindow, and softRatio (defaults to 0.60 when <=0).
func (a *CompactionAntiThrash) ShouldCompact(currentTokens, contextWindow int, softRatio float64) bool {
	if contextWindow <= 0 {
		contextWindow = 200_000
	}
	if softRatio <= 0 || softRatio >= 0.95 {
		softRatio = 0.60
	}
	softLine := int(float64(contextWindow) * softRatio)
	hardLine := int(float64(contextWindow) * 0.95)

	switch a.Phase {
	case AntiThrashArmed:
		return currentTokens >= softLine
	case AntiThrashVerify:
		if currentTokens >= softLine {
			a.Phase = AntiThrashSuspended
			a.SuspendedAtTokens = currentTokens
			a.Suspensions++
			return currentTokens >= hardLine
		}
		a.Phase = AntiThrashArmed
		a.SuspendedAtTokens = 0
		return false
	case AntiThrashSuspended:
		dropTarget := softLine - int(float64(contextWindow)*0.10)
		if currentTokens < dropTarget {
			a.Phase = AntiThrashArmed
			a.SuspendedAtTokens = 0
			return false
		}
		reArmDelta := contextWindow / 10
		if reArmDelta > 50_000 {
			reArmDelta = 50_000
		}
		if reArmDelta < 100 {
			reArmDelta = 100
		}
		if currentTokens >= a.SuspendedAtTokens+reArmDelta || currentTokens >= hardLine {
			a.Phase = AntiThrashArmed
			a.SuspendedAtTokens = 0
			return true
		}
		return false
	default:
		a.Phase = AntiThrashArmed
		return currentTokens >= softLine
	}
}

// RecordCompactionOutcome transitions to Verify after a successful compaction, ignoring context.Canceled.
func (a *CompactionAntiThrash) RecordCompactionOutcome(err error) {
	if errors.Is(err, context.Canceled) {
		return
	}
	if err == nil {
		a.Phase = AntiThrashVerify
	}
}

func estimateStringTokens(s string) int {
	if s == "" {
		return 0
	}
	// Blended ASCII/CJK estimate using Go stdlib.
	runes := utf8.RuneCountInString(s)
	ascii := 0
	for i := 0; i < len(s); i++ {
		if s[i] < 0x80 {
			ascii++
		}
	}
	nonASCII := runes - ascii
	if nonASCII < 0 {
		nonASCII = 0
	}
	toks := (ascii+3)/4 + (nonASCII*2+2)/3
	if toks < 1 {
		return 1
	}
	return toks
}

func toolResultTextLen(m ai.Message) int {
	n := 0
	for _, blk := range m.Content {
		if blk.Type == "text" {
			n += len(blk.Text)
		}
	}
	return n
}

func toolResultTokens(m ai.Message) int {
	toks := 0
	for _, blk := range m.Content {
		if blk.Type == "text" {
			toks += estimateStringTokens(blk.Text)
		}
	}
	return toks
}

// ClearOldToolOutputsCacheStable clears bulky old toolResult messages (>= 600 chars) outside
// the newest 3 tool outputs while advancing clearedThroughCallID ONLY if clearing saves >= 8,000
// tokens — preserving prompt KV prefix cache stability across turns.
func ClearOldToolOutputsCacheStable(messages []ai.Message, prevClearedCallID string, targetTokenLimit int) (out []ai.Message, clearedThrough string, clearedCount int, savedTokens int) {
	out = make([]ai.Message, len(messages))
	copy(out, messages)

	var toolIndices []int
	for i, m := range out {
		if m.Role == "toolResult" {
			toolIndices = append(toolIndices, i)
		}
	}
	if len(toolIndices) <= CacheStableKeepLastResults {
		return out, prevClearedCallID, 0, 0
	}

	tailBudget := targetTokenLimit / 4
	if tailBudget <= 0 || tailBudget > 40_000 {
		tailBudget = 40_000
	}
	protected := make(map[int]bool, len(toolIndices))
	tailToks := 0
	for k := len(toolIndices) - 1; k >= 0; k-- {
		idx := toolIndices[k]
		t := toolResultTokens(out[idx])
		if len(toolIndices)-1-k < CacheStableKeepLastResults {
			protected[idx] = true
			tailToks += t
			continue
		}
		if tailToks+t <= tailBudget {
			protected[idx] = true
			tailToks += t
		} else {
			break
		}
	}

	prevBoundaryIdx := -1
	if prevClearedCallID != "" {
		for i, m := range out {
			if m.Role == "toolResult" && m.ToolCallID == prevClearedCallID {
				prevBoundaryIdx = i
				break
			}
		}
	}

	candidateLastIdx := -1
	candidateSaved := 0
	for _, idx := range toolIndices {
		if protected[idx] || idx <= prevBoundaryIdx {
			continue
		}
		if toolResultTextLen(out[idx]) < CacheStableMinClearChars {
			continue
		}
		origToks := toolResultTokens(out[idx])
		if origToks > 24 {
			candidateSaved += origToks - 20
			candidateLastIdx = idx
		}
	}

	effectiveBoundary := prevBoundaryIdx
	clearedThrough = prevClearedCallID
	if candidateLastIdx > prevBoundaryIdx && candidateSaved >= CacheStableMinSavedTokens {
		effectiveBoundary = candidateLastIdx
		clearedThrough = out[candidateLastIdx].ToolCallID
	}

	if effectiveBoundary >= 0 {
		for _, idx := range toolIndices {
			if idx > effectiveBoundary || toolResultTextLen(out[idx]) < CacheStableMinClearChars {
				continue
			}
			origLen := toolResultTextLen(out[idx])
			origToks := toolResultTokens(out[idx])
			cp := out[idx]
			cp.Content = []ai.ContentBlock{
				ai.TextBlock(fmt.Sprintf("[tool output cleared for cache-stable context (%d chars); call_id=%s]", origLen, cp.ToolCallID)),
			}
			out[idx] = cp
			clearedCount++
			if origToks > 20 {
				savedTokens += origToks - 20
			}
		}
	}
	return out, clearedThrough, clearedCount, savedTokens
}

var (
	reBacktickIdent = regexp.MustCompile("`([^`\n]{3,96})`")
	reURLIdent      = regexp.MustCompile(`https?://[^\s<>")'\]]{8,140}`)
	rePathIdent     = regexp.MustCompile(`(?:^|[\s(])((?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.[A-Za-z0-9]{1,8})(?:$|[\s),.:;])`)
	reConstIdent    = regexp.MustCompile(`\b[A-Z][A-Z0-9_]{5,48}\b`)
)

// ExtractIdentifiersFromMessages extracts up to MaxExtractedIdentifiers verbatim backticked handles,
// file paths, URLs, and uppercase constants from session messages before compaction.
func ExtractIdentifiersFromMessages(messages []ai.Message) []string {
	seen := make(map[string]struct{}, 64)
	var out []string
	add := func(raw string) {
		s := strings.TrimSpace(raw)
		if len(s) < 3 || len(out) >= MaxExtractedIdentifiers {
			return
		}
		if _, dup := seen[s]; dup {
			return
		}
		seen[s] = struct{}{}
		out = append(out, s)
	}
	for i := len(messages) - 1; i >= 0 && len(out) < MaxExtractedIdentifiers; i-- {
		for _, blk := range messages[i].Content {
			if blk.Type != "text" || blk.Text == "" {
				continue
			}
			c := blk.Text
			for _, m := range reBacktickIdent.FindAllStringSubmatch(c, -1) {
				add(m[1])
			}
			for _, m := range reURLIdent.FindAllString(c, -1) {
				add(m)
			}
			for _, m := range rePathIdent.FindAllStringSubmatch(c, -1) {
				add(m[1])
			}
			for _, m := range reConstIdent.FindAllString(c, -1) {
				add(m)
			}
		}
	}
	return out
}

// BackstopDroppedIdentifiers verifies every critical identifier survived compaction;
// any missing identifier is deterministically appended into a compact backstop section (capped at 30).
func BackstopDroppedIdentifiers(summary string, identifiers []string) (string, []string) {
	if len(identifiers) == 0 {
		return summary, nil
	}
	var missing []string
	for _, id := range identifiers {
		if len(missing) >= 30 {
			break
		}
		if !strings.Contains(summary, id) {
			missing = append(missing, id)
		}
	}
	if len(missing) == 0 {
		return summary, nil
	}
	var b strings.Builder
	b.WriteString(strings.TrimRight(summary, "\n"))
	b.WriteString("\n\n## Hard Facts (Verbatim Identifier Backstop)\n")
	for _, id := range missing {
		b.WriteString("- `")
		b.WriteString(id)
		b.WriteString("`\n")
	}
	return b.String(), missing
}
