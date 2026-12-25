package bunny

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strings"

	"github.com/wuonhai/XGbot/internal/simdaccel"
)

const (
	// CacheStableMinClearChars skips tiny tool results when clearing old outputs.
	CacheStableMinClearChars = 600
	// CacheStableKeepLastResults keeps the newest 3 tool outputs intact.
	CacheStableKeepLastResults = 3
	// CacheStableMinSavedTokens only moves toolOutputsClearedThrough when saving >= 8,000 tokens
	// so prompt prefix caches stay hot across subsequent turns (Alma tool-output-clearing pattern).
	CacheStableMinSavedTokens = 8_000
	// MaxExtractedIdentifiers caps the automated <identifiers> checklist (Alma compaction-identifiers).
	MaxExtractedIdentifiers = 200
)

// AntiThrashPhase models Alma's usage-anchored post-compaction convergence circuit breaker
// (server-go/internal/turns/compact_decide.go & PM-469).
type AntiThrashPhase string

const (
	AntiThrashArmed     AntiThrashPhase = "armed"
	AntiThrashVerify    AntiThrashPhase = "verify"
	AntiThrashSuspended AntiThrashPhase = "suspended"
)

// CompactionAntiThrash prevents repeated unproductive compactions when context cannot shrink
// below threshold, while exempting context.Canceled (PM-469) and re-arming cleanly on growth
// or tokenizer/model-family changes.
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
		// Cross-tokenizer switch (e.g. DeepSeek -> Claude/Gemini): reset ratio & re-arm!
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

// ShouldCompact checks whether compaction should trigger given actual/estimated tokens and window.
func (a *CompactionAntiThrash) ShouldCompact(currentTokens, contextWindow int) bool {
	if contextWindow <= 0 {
		contextWindow = DefaultContextWindow
	}
	softLine := int(float64(contextWindow) * SoftCompactionRatio)
	hardLine := int(float64(contextWindow) * HardCompactionRatio)

	switch a.Phase {
	case AntiThrashArmed:
		return currentTokens >= softLine
	case AntiThrashVerify:
		// Next turn after compaction: if still >= softLine, suspend to avoid thrashing!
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
		// Re-arm on structural drop (< softLine - 10% window) OR significant growth (+min(50k, 10% window)).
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

// RecordCompactionOutcome transitions to Verify after a successful compaction.
// Explicitly ignores context.Canceled so user stops never poison the circuit breaker (Alma PM-469).
func (a *CompactionAntiThrash) RecordCompactionOutcome(err error) {
	if errors.Is(err, context.Canceled) {
		// Never penalize user cancellation!
		return
	}
	if err == nil {
		a.Phase = AntiThrashVerify
	}
}

// ToolClearResult reports the outcome of cache-stable tool output clearing.
type ToolClearResult struct {
	Messages       []CompactionMessage `json:"messages"`
	ClearedThrough string              `json:"cleared_through"`
	ClearedCount   int                 `json:"cleared_count"`
	SavedTokens    int                 `json:"saved_tokens"`
	BoundaryMoved  bool                `json:"boundary_moved"`
}

// ClearOldToolOutputsCacheStable clears bulky old tool outputs (>= 600 chars) outside the
// protected tail (newest 3 tool results) while advancing `prevClearedThrough` ONLY if clearing
// saves >= 8,000 tokens — preserving KV prompt prefix cache hits on subsequent requests.
func ClearOldToolOutputsCacheStable(messages []CompactionMessage, prevClearedThrough string, targetTokenLimit int) ToolClearResult {
	out := make([]CompactionMessage, len(messages))
	copy(out, messages)

	var toolIndices []int
	for i, m := range out {
		if m.Role == "tool" {
			toolIndices = append(toolIndices, i)
		}
	}
	if len(toolIndices) <= CacheStableKeepLastResults {
		return ToolClearResult{Messages: out, ClearedThrough: prevClearedThrough}
	}

	// Keep newest 3 tool results and up to min(40k, 25% target) tokens in tail.
	tailTokBudget := targetTokenLimit / 4
	if tailTokBudget <= 0 || tailTokBudget > 40_000 {
		tailTokBudget = 40_000
	}
	protected := make(map[int]bool, len(toolIndices))
	tailToks := 0
	for k := len(toolIndices) - 1; k >= 0; k-- {
		idx := toolIndices[k]
		if len(toolIndices)-1-k < CacheStableKeepLastResults {
			protected[idx] = true
			tailToks += simdaccel.EstimateTokens(out[idx].Content)
			continue
		}
		t := simdaccel.EstimateTokens(out[idx].Content)
		if tailToks+t <= tailTokBudget {
			protected[idx] = true
			tailToks += t
		} else {
			break
		}
	}

	// First replay any previously persisted cleared boundary (always cache-stable).
	prevBoundaryIdx := -1
	if prevClearedThrough != "" {
		for i, m := range out {
			if m.ID == prevClearedThrough {
				prevBoundaryIdx = i
				break
			}
		}
	}

	// Compute savings if we advance boundary to the last non-protected tool result.
	candidateLastIdx := -1
	candidateSaved := 0
	for _, idx := range toolIndices {
		if protected[idx] {
			continue
		}
		if len(out[idx].Content) < CacheStableMinClearChars {
			continue
		}
		if idx <= prevBoundaryIdx {
			continue
		}
		origToks := simdaccel.EstimateTokens(out[idx].Content)
		if origToks > 24 {
			candidateSaved += origToks - 20
			candidateLastIdx = idx
		}
	}

	effectiveBoundary := prevBoundaryIdx
	boundaryMoved := false
	newClearedThrough := prevClearedThrough
	if candidateLastIdx > prevBoundaryIdx && candidateSaved >= CacheStableMinSavedTokens {
		effectiveBoundary = candidateLastIdx
		boundaryMoved = true
		newClearedThrough = out[candidateLastIdx].ID
	}

	clearedCount := 0
	totalSaved := 0
	if effectiveBoundary >= 0 {
		for _, idx := range toolIndices {
			if idx > effectiveBoundary || len(out[idx].Content) < CacheStableMinClearChars {
				continue
			}
			origLen := len(out[idx].Content)
			origToks := simdaccel.EstimateTokens(out[idx].Content)
			out[idx].Content = fmt.Sprintf("[tool output cleared for cache-stable context (%d chars); id=%s]", origLen, out[idx].ID)
			clearedCount++
			if origToks > 20 {
				totalSaved += origToks - 20
			}
		}
	}

	return ToolClearResult{
		Messages:       out,
		ClearedThrough: newClearedThrough,
		ClearedCount:   clearedCount,
		SavedTokens:    totalSaved,
		BoundaryMoved:  boundaryMoved,
	}
}

var (
	reBacktickIdent = regexp.MustCompile("`([^`\n]{3,96})`")
	reURLIdent      = regexp.MustCompile(`https?://[^\s<>")'\]]{8,140}`)
	rePathIdent     = regexp.MustCompile(`(?:^|[\s(])((?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.[A-Za-z0-9]{1,8})(?:$|[\s),.:;])`)
	reConstIdent    = regexp.MustCompile(`\b[A-Z][A-Z0-9_]{5,48}\b`)
)

// ExtractIdentifiers extracts up to MaxExtractedIdentifiers verbatim backticked handles,
// file paths, URLs, and uppercase constant tokens from messages (Alma compaction-identifiers).
func ExtractIdentifiers(messages []CompactionMessage) []string {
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
	// Walk newest-first so latest handles win if the 200-item cap is reached.
	for i := len(messages) - 1; i >= 0 && len(out) < MaxExtractedIdentifiers; i-- {
		c := messages[i].Content
		if c == "" {
			continue
		}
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
	return out
}

// BackstopDroppedIdentifiers verifies every critical identifier survived compaction;
// any missing identifier is deterministically appended into a compact `## Hard Facts (Backstop)`
// section capped at 30 items (Alma PM-357 Chain-of-Density gap backstop).
func BackstopDroppedIdentifiers(summary string, identifiers []string) (string, []string) {
	if len(identifiers) == 0 {
		return summary, nil
	}
	sumBytes := []byte(summary)
	var missing []string
	for _, id := range identifiers {
		if len(missing) >= 30 {
			break
		}
		if !simdaccel.ContainsLiteral(sumBytes, []byte(id)) {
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
