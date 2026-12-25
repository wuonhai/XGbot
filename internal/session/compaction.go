package session

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	DefaultReserveTokens        = 16_384
	DefaultKeepRecentTokens     = 20_000
	DefaultThresholdRatio       = 0.80
	DefaultRetainRatio          = 0.16
	DefaultHeadroomTokens       = 65_536
	DefaultPruneThresholdChars  = 8_192
	DefaultPruneHeadChars       = 4_096
	DefaultPruneTailChars       = 1_024
	ToolResultMaxChars          = 2_000
	ToolResultPruneMarker       = "\n\n[... tool result middle pruned ...]\n\n"
	DefaultMaxInlineTokens      = 12_500
	SpillGap                    = "\n\n[...]\n\n"
	estimatedImageChars         = 4_800
	messageFramingOverheadToken = 4
)

const SummarizationSystemPrompt = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."

const WarmPrefixCompactionInstruction = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.\n\nInclude:\n- Current progress and key decisions made\n- Important context, constraints, or user preferences\n- What remains to be done (clear next steps)\n- Any critical data, examples, or references needed to continue\n\nBe concise, structured, and focused on helping the next LLM seamlessly continue the work.\n\n- Output only the checkpoint text: do not call any tool.\n- If the conversation contains an earlier <summary> or <compacted-summary> block, preserve facts that are still true and merge newer information into this summary instead of copying it forward."

const summarizationPrompt = `The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages.`

const updateSummarizationPrompt = `The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use the EXACT format with ## Goal, ## Constraints & Preferences, ## Progress (### Done, ### In Progress, ### Blocked), ## Key Decisions, ## Next Steps, ## Critical Context.`

// CompactionSettings holds compaction thresholds and switches matching Pi + DeepSeek Harness defaults.
type CompactionSettings struct {
	Enabled          bool    `json:"enabled"`
	ReserveTokens    int     `json:"reserveTokens"`
	KeepRecentTokens int     `json:"keepRecentTokens"`
	ThresholdRatio   float64 `json:"thresholdRatio"`
	RetainRatio      float64 `json:"retainRatio"`
	HeadroomTokens   int     `json:"headroomTokens"`
}

// DefaultCompactionSettings returns the standard DeepSeek Harness + Pi compaction configuration.
func DefaultCompactionSettings() CompactionSettings {
	return CompactionSettings{
		Enabled:          true,
		ReserveTokens:    DefaultReserveTokens,
		KeepRecentTokens: DefaultKeepRecentTokens,
		ThresholdRatio:   DefaultThresholdRatio,
		RetainRatio:      DefaultRetainRatio,
		HeadroomTokens:   DefaultHeadroomTokens,
	}
}

// CompactionBudget is the capacity-scaled compaction budget computed by EffectiveBudget.
type CompactionBudget struct {
	ThresholdTokens int `json:"thresholdTokens"`
	RetainTokens    int `json:"retainTokens"`
	HeadroomTokens  int `json:"headroomTokens"`
}

// EffectiveBudget computes capacity-scaled threshold and retain budgets for a given model window
// and max output cap. Uses DeepSeek Harness's formula when W > O + B, falling back cleanly for
// smaller windows.
func (s CompactionSettings) EffectiveBudget(contextWindow, maxOutputTokens int) CompactionBudget {
	ratio := s.ThresholdRatio
	if ratio < 0 {
		ratio = 0
	} else if ratio > 1 {
		ratio = 1
	}
	retainRatio := s.RetainRatio
	if retainRatio < 0 {
		retainRatio = 0
	} else if retainRatio > 1 {
		retainRatio = 1
	}

	if contextWindow > maxOutputTokens+s.HeadroomTokens {
		ratioCap := int(math.Floor(float64(contextWindow) * ratio))
		pressureBudget := contextWindow - maxOutputTokens - s.HeadroomTokens
		threshold := ratioCap
		if pressureBudget < threshold {
			threshold = pressureBudget
		}
		if threshold < 0 {
			threshold = 0
		}
		messageBudget := contextWindow - maxOutputTokens
		retain := int(math.Floor(float64(messageBudget) * retainRatio))
		if retain < 0 {
			retain = 0
		}
		return CompactionBudget{
			ThresholdTokens: threshold,
			RetainTokens:    retain,
			HeadroomTokens:  s.HeadroomTokens,
		}
	}

	// Small-window safe fallback (e.g. test windows where W <= O + headroom).
	var threshold int
	if s.ReserveTokens > 0 {
		threshold = contextWindow - s.ReserveTokens
		if threshold < 0 {
			threshold = 0
		}
	} else {
		threshold = int(math.Floor(float64(contextWindow) * ratio))
	}

	var retain int
	if s.KeepRecentTokens < contextWindow {
		retain = s.KeepRecentTokens
	} else {
		msgBudget := contextWindow - maxOutputTokens
		if msgBudget < 0 {
			msgBudget = 0
		}
		retain = int(math.Floor(float64(msgBudget) * retainRatio))
	}
	headroom := s.HeadroomTokens
	if headroom > contextWindow {
		headroom = contextWindow
	}
	return CompactionBudget{
		ThresholdTokens: threshold,
		RetainTokens:    retain,
		HeadroomTokens:  headroom,
	}
}

// CompactionStats tracks L2/L3 compaction, warm-cache protection, and overflow recovery telemetry on AgentSession.
type CompactionStats struct {
	L2Prunes           int `json:"l2Prunes"`
	L3Compactions      int `json:"l3Compactions"`
	OverflowRecoveries int `json:"overflowRecoveries"`
	L3SkippedAfterL2   int `json:"l3SkippedAfterL2"`
	WarmCacheDefers    int `json:"warmCacheDefers,omitempty"`
}

const (
	WarmCacheWindowMs      int64   = 5 * 60 * 1000
	WarmCacheMinReadTokens uint64  = 8_000
	WarmCacheMinHitRatio   float64 = 0.50
	WarmCacheHardRatio     float64 = 0.90
)

// HasWarmPrefixCache inspects recent assistant usage telemetry to determine whether
// the provider's prompt prefix cache is currently warm (DeepSeek / Anthropic KV cache).
func HasWarmPrefixCache(messages []ai.Message, nowMs int64) (bool, float64) {
	for i := len(messages) - 1; i >= 0; i-- {
		msg := messages[i]
		if msg.Role != "assistant" || msg.Usage == nil {
			continue
		}
		promptTokens := msg.Usage.Input + msg.Usage.CacheRead
		if promptTokens == 0 {
			continue
		}
		ratio := float64(msg.Usage.CacheRead) / float64(promptTokens)
		if msg.Usage.CacheRead < WarmCacheMinReadTokens || ratio < WarmCacheMinHitRatio {
			return false, ratio
		}
		if nowMs > 0 && msg.Timestamp > 0 && (nowMs-msg.Timestamp) > WarmCacheWindowMs {
			return false, ratio
		}
		return true, ratio
	}
	return false, 0
}

// ShouldDeferCompactionForWarmCache protects an active warm KV cache from premature
// prefix-busting L2/L3 pruning until context usage nears the hard headroom ceiling.
func ShouldDeferCompactionForWarmCache(measured, contextWindow, maxOutputTokens int, settings CompactionSettings, messages []ai.Message, nowMs int64) bool {
	if contextWindow <= 0 || measured <= 0 {
		return false
	}
	warm, _ := HasWarmPrefixCache(messages, nowMs)
	if !warm {
		return false
	}
	available := contextWindow - maxOutputTokens
	if available <= 0 {
		available = contextWindow
	}
	hardLimit := int(math.Floor(float64(available) * WarmCacheHardRatio))
	reserve := settings.ReserveTokens
	if reserve <= 0 {
		reserve = DefaultReserveTokens
	}
	if maxSafe := available - reserve; maxSafe > 0 && maxSafe < hardLimit {
		hardLimit = maxSafe
	}
	return measured < hardLimit
}

// PruneStats records statistics from PruneOversizedToolResults.
type PruneStats struct {
	PrunedCount         int `json:"prunedCount"`
	CharsBefore         int `json:"charsBefore"`
	CharsAfter          int `json:"charsAfter"`
	TokensSavedEstimate int `json:"tokensSavedEstimate"`
}

// PruneToolResultsOutput is returned by PruneOversizedToolResults.
type PruneToolResultsOutput struct {
	Messages []ai.Message
	Stats    PruneStats
}

// WarmPrefixContext is passed to CompactWarmPrefix to maximize provider KV cache reuse.
type WarmPrefixContext struct {
	SystemPrompt string
	Tools        []ai.Tool
	SessionID    string
}

// CutPointResult is returned by FindCutPoint.
type CutPointResult struct {
	FirstKeptEntryIndex int
	TurnStartIndex      *int
	IsSplitTurn         bool
}

// CompactionPreparation holds pre-computed compaction inputs for Compact / CompactWarmPrefix.
type CompactionPreparation struct {
	FirstKeptEntryID    string
	MessagesToSummarize []ai.Message
	TokensBefore        int
	PreviousSummary     string
	HasPreviousSummary  bool
	ReadFiles           []string
	ModifiedFiles       []string
	Settings            CompactionSettings
}

// CompactionResult is produced by Compact / CompactWarmPrefix.
type CompactionResult struct {
	Summary          string    `json:"summary"`
	FirstKeptEntryID string    `json:"firstKeptEntryId"`
	TokensBefore     int       `json:"tokensBefore"`
	Details          any       `json:"details,omitempty"`
	Usage            *ai.Usage `json:"usage,omitempty"`
}

// ---- L1 Disk SpillPolicy ----

// EstimateTextTokens estimates token count for plain text using ceil(bytes / 4).
func EstimateTextTokens(text string) int {
	return divCeil(len(text), 4)
}

func divCeil(n, d int) int {
	if n <= 0 {
		return 0
	}
	return (n + d - 1) / d
}

// SpillOutcome describes the result of evaluating a SpillPolicy against a tool output.
type SpillOutcome struct {
	Text          string
	Spilled       bool
	SpillPath     string
	OriginalBytes int
	OmittedBytes  int
}

// SpillPolicy implements L1 post-tool disk spill: oversized outputs are written under SpillDir
// (OS temp dir, NEVER user cwd) and replaced inline with a UTF-8-safe 50/50 head+tail preview.
type SpillPolicy struct {
	MaxInlineTokens int
	SpillDir        string
	SkipTools       []string
}

// DefaultSpillPolicy returns a SpillPolicy writing to os.TempDir()/xgbot-spill and skipping `read`.
func DefaultSpillPolicy() SpillPolicy {
	return SpillPolicy{
		MaxInlineTokens: DefaultMaxInlineTokens,
		SpillDir:        filepath.Join(os.TempDir(), "xgbot-spill"),
		SkipTools:       []string{"read"},
	}
}

// NewSpillPolicy constructs a SpillPolicy targeting spillDir (defaults to os.TempDir()/xgbot-spill if empty).
func NewSpillPolicy(spillDir string) SpillPolicy {
	p := DefaultSpillPolicy()
	if strings.TrimSpace(spillDir) != "" {
		p.SpillDir = spillDir
	}
	return p
}

// WithMaxInlineTokens returns a copy with the specified inline token budget.
func (p SpillPolicy) WithMaxInlineTokens(maxTokens int) SpillPolicy {
	p.MaxInlineTokens = maxTokens
	return p
}

// WithSkipTools returns a copy with the specified skip-tools list.
func (p SpillPolicy) WithSkipTools(tools []string) SpillPolicy {
	cp := make([]string, len(tools))
	copy(cp, tools)
	p.SkipTools = cp
	return p
}

func (p SpillPolicy) shouldSkipTool(toolName string) bool {
	for _, s := range p.SkipTools {
		if s == toolName {
			return true
		}
	}
	return false
}

func sanitizeToolSegment(toolName string) string {
	var b strings.Builder
	for _, r := range toolName {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '-' || r == '_' {
			b.WriteRune(r)
		} else {
			b.WriteByte('_')
		}
	}
	if b.Len() == 0 {
		return "tool"
	}
	return b.String()
}

func sliceHeadBytesUTF8(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	end := maxBytes
	for end > 0 && !utf8.RuneStart(s[end]) {
		end--
	}
	return s[:end]
}

func sliceTailBytesUTF8(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	start := len(s) - maxBytes
	for start < len(s) && !utf8.RuneStart(s[start]) {
		start++
	}
	return s[start:]
}

func formatSpillFooter(omittedBytes int, spillPath string) string {
	return fmt.Sprintf("\n\n(Omitted %d bytes. Full formatted result stored at: %s. Use read with offset/limit or grep to inspect.)", omittedBytes, spillPath)
}

// ApplySpill evaluates the spill policy on (toolName, text).
func (p SpillPolicy) ApplySpill(toolName, text string) SpillOutcome {
	origBytes := len(text)
	maxInline := p.MaxInlineTokens
	if maxInline <= 0 {
		maxInline = DefaultMaxInlineTokens
	}
	if p.shouldSkipTool(toolName) || EstimateTextTokens(text) <= maxInline {
		return SpillOutcome{
			Text:          text,
			Spilled:       false,
			OriginalBytes: origBytes,
		}
	}

	spillDir := p.SpillDir
	if strings.TrimSpace(spillDir) == "" {
		spillDir = filepath.Join(os.TempDir(), "xgbot-spill")
	}

	unique := newSimpleHex(6)
	filename := fmt.Sprintf("%s-%s.txt", unique, sanitizeToolSegment(toolName))
	spillPath := filepath.Join(spillDir, filename)

	if err := os.MkdirAll(spillDir, 0o755); err != nil {
		return SpillOutcome{Text: text, Spilled: false, OriginalBytes: origBytes}
	}
	if err := os.WriteFile(spillPath, []byte(text), 0o600); err != nil {
		return SpillOutcome{Text: text, Spilled: false, OriginalBytes: origBytes}
	}

	maxTotalBytes := maxInline * 4
	worstFooter := formatSpillFooter(origBytes, spillPath)
	overhead := len(SpillGap) + len(worstFooter)
	contentBudget := maxTotalBytes - overhead
	if contentBudget < 0 {
		contentBudget = 0
	}

	var preview string
	var omitted int
	if contentBudget == 0 {
		omitted = origBytes
		preview = strings.TrimLeft(formatSpillFooter(omitted, spillPath), " \t\r\n")
	} else {
		headBudget := divCeil(contentBudget, 2)
		tailBudget := contentBudget / 2

		head := sliceHeadBytesUTF8(text, headBudget)
		remaining := text[len(head):]
		tail := sliceTailBytesUTF8(remaining, tailBudget)

		retained := len(head) + len(tail)
		omitted = origBytes - retained
		if omitted < 0 {
			omitted = 0
		}
		footer := formatSpillFooter(omitted, spillPath)
		preview = head + SpillGap + tail + footer
	}

	return SpillOutcome{
		Text:          preview,
		Spilled:       true,
		SpillPath:     spillPath,
		OriginalBytes: origBytes,
		OmittedBytes:  omitted,
	}
}

// AfterToolCallHook converts SpillPolicy into an agent.AfterToolCallHook that automatically
// spills oversized tool outputs to disk and records `spillSha256` in result details.
func (p SpillPolicy) AfterToolCallHook() agent.AfterToolCallHook {
	policy := p
	return func(_ context.Context, _ string, toolName string, _ map[string]any, res agent.ToolResult, _ int64) (agent.AfterToolCallResult, error) {
		if policy.shouldSkipTool(toolName) {
			return agent.AfterToolCallResult{}, nil
		}
		var textParts []string
		var nonTextBlocks []ai.ContentBlock
		for _, block := range res.Content {
			if block.Type == "text" {
				textParts = append(textParts, block.Text)
			} else {
				nonTextBlocks = append(nonTextBlocks, block)
			}
		}
		if len(textParts) == 0 {
			return agent.AfterToolCallResult{}, nil
		}
		combined := strings.Join(textParts, "\n")
		maxInline := policy.MaxInlineTokens
		if maxInline <= 0 {
			maxInline = DefaultMaxInlineTokens
		}
		if EstimateTextTokens(combined) <= maxInline {
			return agent.AfterToolCallResult{}, nil
		}

		outcome := policy.ApplySpill(toolName, combined)
		if !outcome.Spilled {
			return agent.AfterToolCallResult{}, nil
		}

		rawContent, _ := json.Marshal(res.Content)
		sum := sha256.Sum256(rawContent)
		detailsMap := make(map[string]any)
		switch d := res.Details.(type) {
		case map[string]any:
			for k, v := range d {
				detailsMap[k] = v
			}
		case nil:
		default:
			detailsMap["originalDetails"] = d
		}
		detailsMap["spillSha256"] = hex.EncodeToString(sum[:])

		newContent := make([]ai.ContentBlock, 0, 1+len(nonTextBlocks))
		newContent = append(newContent, ai.TextBlock(outcome.Text))
		newContent = append(newContent, nonTextBlocks...)

		return agent.AfterToolCallResult{
			Content: newContent,
			Details: detailsMap,
		}, nil
	}
}

// ---- Token estimation & threshold helpers ----

// ShouldCompact reports whether contextTokens exceeds contextWindow - settings.ReserveTokens.
func ShouldCompact(contextTokens, contextWindow int, settings CompactionSettings) bool {
	if !settings.Enabled {
		return false
	}
	limit := contextWindow - settings.ReserveTokens
	if limit < 0 {
		limit = 0
	}
	return contextTokens > limit
}

// ShouldCompactForBudget reports whether contextTokens reaches the model's capacity-scaled threshold budget.
func ShouldCompactForBudget(contextTokens, contextWindow, maxOutputTokens int, settings CompactionSettings) bool {
	if !settings.Enabled || contextWindow <= 0 {
		return false
	}
	budget := settings.EffectiveBudget(contextWindow, maxOutputTokens)
	if contextWindow > maxOutputTokens+settings.HeadroomTokens {
		return contextTokens >= budget.ThresholdTokens
	}
	return contextTokens > budget.ThresholdTokens
}

func calculateContextTokens(u *ai.Usage) int {
	if u == nil {
		return 0
	}
	if u.TotalTokens > 0 {
		return int(u.TotalTokens)
	}
	return int(u.Input + u.Output + u.CacheRead + u.CacheWrite)
}

// EstimateMessageTokens estimates token count for a single ai.Message using Pi's chars/4 heuristic.
func EstimateMessageTokens(msg ai.Message) int {
	if isCompactionSummaryMessage(msg) {
		if dm, ok := msg.Details.(map[string]any); ok {
			if summary, ok := dm["summary"].(string); ok {
				return EstimateFramedCompactionTokens(summary)
			}
		}
		chars := utf8.RuneCountInString(msg.PlainText())
		return divCeil(chars, 4) + messageFramingOverheadToken
	}

	chars := 0
	for _, b := range msg.Content {
		switch b.Type {
		case "text":
			chars += utf8.RuneCountInString(b.Text)
		case "thinking":
			chars += utf8.RuneCountInString(b.Thinking)
		case "image":
			chars += estimatedImageChars
		case "toolCall":
			chars += utf8.RuneCountInString(b.Name)
			if raw, err := json.Marshal(b.Arguments); err == nil {
				chars += len(raw)
			} else {
				chars += 2
			}
		}
	}
	return divCeil(chars, 4)
}

// EstimateSessionContextTokens estimates total context tokens for a message slice,
// anchoring on the last valid post-compaction assistant usage.
func EstimateSessionContextTokens(messages []ai.Message) int {
	lastUsageIdx := -1
	lastUsageTokens := 0
	var hasCompactedAt bool
	var compactedAt int64

	for idx, msg := range messages {
		if isCompactionSummaryMessage(msg) {
			lastUsageIdx = -1
			lastUsageTokens = 0
			hasCompactedAt = true
			compactedAt = msg.Timestamp
			continue
		}
		if msg.Role == "assistant" {
			if hasCompactedAt && msg.Timestamp <= compactedAt {
				continue
			}
			if msg.StopReason != ai.StopReasonAborted && msg.StopReason != ai.StopReasonError {
				if total := calculateContextTokens(msg.Usage); total > 0 {
					lastUsageIdx = idx
					lastUsageTokens = total
				}
			}
		}
	}

	if lastUsageIdx >= 0 {
		trailing := 0
		for i := lastUsageIdx + 1; i < len(messages); i++ {
			trailing += EstimateMessageTokens(messages[i])
		}
		return lastUsageTokens + trailing
	}
	total := 0
	for _, m := range messages {
		total += EstimateMessageTokens(m)
	}
	return total
}

// EstimateFramedCompactionTokens estimates token count of a framed compaction summary message.
func EstimateFramedCompactionTokens(summary string) int {
	framedChars := utf8.RuneCountInString(CompactionSummaryPrefix) +
		utf8.RuneCountInString(summary) +
		utf8.RuneCountInString(CompactionSummarySuffix)
	return divCeil(framedChars, 4) + messageFramingOverheadToken
}

func estimateShadowedTokens(messages []ai.Message) int {
	total := 0
	for _, m := range messages {
		total += EstimateMessageTokens(m) + messageFramingOverheadToken
	}
	return total
}

// ---- Tool-pairing-balanced cut point ----

func computeBalancedBeforeTable(entries []SessionEntry) []bool {
	balanced := make([]bool, 0, len(entries)+1)
	inProgressIDs := make(map[string]struct{})
	anonymousInProgress := 0

	for i := range entries {
		balanced = append(balanced, len(inProgressIDs) == 0 && anonymousInProgress == 0)
		e := &entries[i]
		switch e.Type {
		case EntryTypeMessage:
			if e.Message == nil {
				continue
			}
			switch e.Message.Role {
			case "assistant":
				for _, b := range e.Message.Content {
					if b.Type == "toolCall" {
						if b.ID == "" {
							anonymousInProgress++
						} else {
							inProgressIDs[b.ID] = struct{}{}
						}
					}
				}
			case "toolResult":
				if e.Message.ToolCallID != "" {
					if _, ok := inProgressIDs[e.Message.ToolCallID]; ok {
						delete(inProgressIDs, e.Message.ToolCallID)
						continue
					}
				}
				if anonymousInProgress > 0 {
					anonymousInProgress--
				} else if len(inProgressIDs) > 0 {
					for id := range inProgressIDs {
						delete(inProgressIDs, id)
						break
					}
				}
			case "user":
				clear(inProgressIDs)
				anonymousInProgress = 0
			}
		case EntryTypeBranchSummary, EntryTypeCompaction:
			clear(inProgressIDs)
			anonymousInProgress = 0
		}
	}
	balanced = append(balanced, len(inProgressIDs) == 0 && anonymousInProgress == 0)
	return balanced
}

// ToolPairingBalancedBefore reports whether toolCall/toolResult pairing is balanced before entries[idx].
func ToolPairingBalancedBefore(entries []SessionEntry, idx int) bool {
	table := computeBalancedBeforeTable(entries)
	if idx < 0 {
		idx = 0
	}
	if idx > len(entries) {
		idx = len(entries)
	}
	return table[idx]
}

func isTurnStartEntry(entry SessionEntry) bool {
	switch entry.Type {
	case EntryTypeMessage:
		if entry.Message == nil {
			return false
		}
		switch entry.Message.Role {
		case "user", "custom", "branchSummary", "compactionSummary", "bashExecution":
			return true
		}
		return false
	case EntryTypeBranchSummary:
		return entry.Summary != ""
	default:
		return false
	}
}

func isContextCutCandidate(entry SessionEntry) bool {
	switch entry.Type {
	case EntryTypeCompaction:
		return false
	case EntryTypeMessage:
		if entry.Message == nil {
			return false
		}
		switch entry.Message.Role {
		case "toolResult", "system":
			return false
		case "user", "assistant":
			return true
		default:
			return len(entryToContextMessages(entry)) > 0
		}
	case EntryTypeBranchSummary:
		return entry.Summary != ""
	default:
		return false
	}
}

// FindCutPoint walks backwards from endIdx accumulating tokens until keepRecentTokens,
// stopping only at a tool-pairing-balanced boundary so an Assistant(toolCall) is never
// split from its matching toolResult messages.
func FindCutPoint(entries []SessionEntry, startIdx, endIdx, keepRecentTokens int) CutPointResult {
	end := endIdx
	if end > len(entries) {
		end = len(entries)
	}
	start := startIdx
	if start < 0 {
		start = 0
	}
	if start > end {
		start = end
	}

	balancedBefore := computeBalancedBeforeTable(entries)
	var cutPoints []int
	for i := start; i < end; i++ {
		if balancedBefore[i] && isContextCutCandidate(entries[i]) {
			cutPoints = append(cutPoints, i)
		}
	}

	if len(cutPoints) == 0 {
		return CutPointResult{
			FirstKeptEntryIndex: start,
		}
	}

	var cutIndex int
	if keepRecentTokens <= 0 {
		cutIndex = cutPoints[len(cutPoints)-1]
	} else {
		accumulated := 0
		selected := cutPoints[0]
		for i := end - 1; i >= start; i-- {
			entryTokens := 0
			for _, m := range entryToContextMessages(entries[i]) {
				entryTokens += EstimateMessageTokens(m)
			}
			if entryTokens == 0 {
				continue
			}
			accumulated += entryTokens
			if accumulated >= keepRecentTokens {
				// Pick nearest tool-pairing-balanced cut point <= i.
				chosen := cutPoints[0]
				for j := len(cutPoints) - 1; j >= 0; j-- {
					if cutPoints[j] <= i {
						chosen = cutPoints[j]
						break
					}
				}
				selected = chosen
				break
			}
		}
		cutIndex = selected
	}

	// Include immediately preceding non-context metadata entries (model/thinking/label/session_info).
	for cutIndex > start {
		prev := entries[cutIndex-1]
		if prev.Type == EntryTypeCompaction || len(entryToContextMessages(prev)) > 0 {
			break
		}
		cutIndex--
	}

	startsTurn := isTurnStartEntry(entries[cutIndex])
	var turnStartIdx *int
	if !startsTurn {
		for i := cutIndex - 1; i >= start; i-- {
			if isTurnStartEntry(entries[i]) {
				v := i
				turnStartIdx = &v
				break
			}
		}
	}

	return CutPointResult{
		FirstKeptEntryIndex: cutIndex,
		TurnStartIndex:      turnStartIdx,
		IsSplitTurn:         !startsTurn && turnStartIdx != nil,
	}
}

// ---- L2 Batch Tool-Result Pruner ----

// PruneOversizedToolResults middle-trims oversized toolResult text blocks (UTF-8 rune-safe),
// never altering user, assistant, system, or toolCall pairing.
func PruneOversizedToolResults(messages []ai.Message, thresholdChars, headChars, tailChars int) PruneToolResultsOutput {
	out := make([]ai.Message, 0, len(messages))
	var stats PruneStats

	for _, msg := range messages {
		if msg.Role == "toolResult" {
			var joined strings.Builder
			var preservedNonText []ai.ContentBlock
			for _, b := range msg.Content {
				if b.Type == "text" {
					joined.WriteString(b.Text)
				} else {
					preservedNonText = append(preservedNonText, b)
				}
			}

			runes := []rune(joined.String())
			totalChars := len(runes)
			if totalChars > thresholdChars {
				hc := headChars
				if hc > totalChars {
					hc = totalChars
				}
				tc := tailChars
				if tc > totalChars {
					tc = totalChars
				}
				skipForTail := totalChars - tc
				if skipForTail < 0 {
					skipForTail = 0
				}
				prunedText := string(runes[:hc]) + ToolResultPruneMarker + string(runes[skipForTail:])
				prunedChars := utf8.RuneCountInString(prunedText)

				if prunedChars < totalChars {
					newMsg := *cloneMessage(&msg)
					newContent := make([]ai.ContentBlock, 0, 1+len(preservedNonText))
					newContent = append(newContent, ai.TextBlock(prunedText))
					newContent = append(newContent, preservedNonText...)
					newMsg.Content = newContent

					stats.PrunedCount++
					stats.CharsBefore += totalChars
					stats.CharsAfter += prunedChars
					saved := divCeil(totalChars, 4) - divCeil(prunedChars, 4)
					if saved > 0 {
						stats.TokensSavedEstimate += saved
					}

					out = append(out, newMsg)
					continue
				}
			}
		}
		out = append(out, *cloneMessage(&msg))
	}

	return PruneToolResultsOutput{
		Messages: out,
		Stats:    stats,
	}
}

// ---- L3 Compaction Preparation & Summarization ----

func truncateForSummary(text string, maxChars int) string {
	runes := []rune(text)
	if len(runes) <= maxChars {
		return text
	}
	truncated := len(runes) - maxChars
	return fmt.Sprintf("%s\n\n[... %d more characters truncated]", string(runes[:maxChars]), truncated)
}

func blocksText(blocks []ai.ContentBlock) string {
	var b strings.Builder
	for _, blk := range blocks {
		if blk.Type == "text" {
			b.WriteString(blk.Text)
		}
	}
	return b.String()
}

// SummarizeInteractiveBlocks compresses fenced openblocks and html-widget blocks into
// concise single-line structured summaries so compaction preserves chart/control facts
// without bloating context with raw JSX or HTML markup.
func SummarizeInteractiveBlocks(text string) string {
	if !strings.Contains(text, "```") {
		return text
	}
	lines := strings.Split(text, "\n")
	var out []string
	for i := 0; i < len(lines); i++ {
		trimmed := strings.TrimSpace(lines[i])
		if strings.HasPrefix(trimmed, "```") {
			lang := strings.ToLower(strings.TrimSpace(strings.TrimPrefix(trimmed, "```")))
			if idx := strings.IndexAny(lang, " \t"); idx >= 0 {
				lang = lang[:idx]
			}
			if lang == "openblocks" || lang == "html-widget" || lang == "xg-widget" {
				var body []string
				closed := false
				for i++; i < len(lines); i++ {
					if strings.HasPrefix(strings.TrimSpace(lines[i]), "```") {
						closed = true
						break
					}
					body = append(body, lines[i])
				}
				if closed || len(body) > 0 {
					out = append(out, summarizeInteractiveBlock(lang, strings.Join(body, "\n")))
				}
				continue
			}
		}
		out = append(out, lines[i])
	}
	return strings.Join(out, "\n")
}

func summarizeInteractiveBlock(lang, body string) string {
	extractTag := func(src, tag string) string {
		open := "<" + tag
		start := strings.Index(src, open)
		if start < 0 {
			return ""
		}
		gt := strings.IndexByte(src[start:], '>')
		if gt < 0 {
			return ""
		}
		rest := src[start+gt+1:]
		end := strings.Index(rest, "</"+tag+">")
		if end < 0 {
			return ""
		}
		return strings.TrimSpace(rest[:end])
	}
	extractAttrValues := func(src, marker string, limit int) []string {
		var vals []string
		seen := make(map[string]struct{})
		for offset := 0; len(vals) < limit && offset < len(src); {
			idx := strings.Index(src[offset:], marker)
			if idx < 0 {
				break
			}
			pos := offset + idx + len(marker)
			if pos >= len(src) {
				break
			}
			quote := src[pos]
			if quote != '"' && quote != '\'' {
				offset = pos
				continue
			}
			end := strings.IndexByte(src[pos+1:], quote)
			if end < 0 {
				break
			}
			val := strings.TrimSpace(src[pos+1 : pos+1+end])
			if val != "" {
				if _, dup := seen[val]; !dup {
					seen[val] = struct{}{}
					vals = append(vals, val)
				}
			}
			offset = pos + 1 + end + 1
		}
		return vals
	}

	if lang == "openblocks" {
		var parts []string
		if title := extractTag(body, "Heading"); title != "" {
			parts = append(parts, "标题: "+title)
		}
		if vars := extractAttrValues(body, "useValue(", 6); len(vars) > 0 {
			parts = append(parts, "交互参数: "+strings.Join(vars, ", "))
		}
		if labels := extractAttrValues(body, "label=", 6); len(labels) > 0 {
			parts = append(parts, "指标/控件: "+strings.Join(labels, ", "))
		}
		if charts := extractAttrValues(body, "kind=", 3); len(charts) > 0 {
			parts = append(parts, "图表: "+strings.Join(charts, ", "))
		}
		if len(parts) == 0 {
			return "[OpenBlocks 交互视图]"
		}
		return "[OpenBlocks 视图] " + strings.Join(parts, "; ")
	}

	title := extractTag(body, "h1")
	if title == "" {
		title = extractTag(body, "h2")
	}
	if title == "" {
		title = extractTag(body, "h3")
	}
	if title == "" {
		title = extractTag(body, "title")
	}
	if title != "" {
		return "[HTML 高级视图] " + title
	}
	return "[HTML 高级视图]"
}

// SerializeConversation formats messages into structured [User], [Assistant], [Assistant thinking],
// [Assistant tool calls], and [Tool result] blocks (truncating tool results past 2000 chars and
// compacting verbose openblocks/html-widget fences into single-line summaries).
func SerializeConversation(messages []ai.Message) string {
	llmMsgs := SessionConvertToLLM(messages)
	var parts []string

	for _, msg := range llmMsgs {
		switch msg.Role {
		case "user":
			if text := blocksText(msg.Content); text != "" {
				parts = append(parts, fmt.Sprintf("[User]: %s", text))
			}
		case "assistant":
			var thinkingParts []string
			var textParts []string
			var toolCalls []string
			for _, b := range msg.Content {
				switch b.Type {
				case "thinking":
					if b.Thinking != "" {
						thinkingParts = append(thinkingParts, b.Thinking)
					}
				case "text":
					if b.Text != "" {
						textParts = append(textParts, SummarizeInteractiveBlocks(b.Text))
					}
				case "toolCall":
					keys := make([]string, 0, len(b.Arguments))
					for k := range b.Arguments {
						keys = append(keys, k)
					}
					sort.Strings(keys)
					argPairs := make([]string, 0, len(keys))
					for _, k := range keys {
						val, _ := json.Marshal(b.Arguments[k])
						argPairs = append(argPairs, fmt.Sprintf("%s=%s", k, string(val)))
					}
					toolCalls = append(toolCalls, fmt.Sprintf("%s(%s)", b.Name, strings.Join(argPairs, ", ")))
				}
			}
			if len(thinkingParts) > 0 {
				parts = append(parts, fmt.Sprintf("[Assistant thinking]: %s", strings.Join(thinkingParts, "\n")))
			}
			if len(textParts) > 0 {
				parts = append(parts, fmt.Sprintf("[Assistant]: %s", strings.Join(textParts, "\n")))
			}
			if len(toolCalls) > 0 {
				parts = append(parts, fmt.Sprintf("[Assistant tool calls]: %s", strings.Join(toolCalls, "; ")))
			}
		case "toolResult":
			if text := blocksText(msg.Content); text != "" {
				parts = append(parts, fmt.Sprintf("[Tool result]: %s", truncateForSummary(text, ToolResultMaxChars)))
			}
		}
	}

	return strings.Join(parts, "\n\n")
}

func extractFileOps(messages []ai.Message, prevDetails any) ([]string, []string) {
	readSet := make(map[string]struct{})
	modifiedSet := make(map[string]struct{})

	if dm, ok := prevDetails.(map[string]any); ok {
		if arr, ok := dm["readFiles"].([]any); ok {
			for _, v := range arr {
				if s, ok := v.(string); ok {
					readSet[s] = struct{}{}
				}
			}
		} else if arr, ok := dm["readFiles"].([]string); ok {
			for _, s := range arr {
				readSet[s] = struct{}{}
			}
		}
		if arr, ok := dm["modifiedFiles"].([]any); ok {
			for _, v := range arr {
				if s, ok := v.(string); ok {
					modifiedSet[s] = struct{}{}
				}
			}
		} else if arr, ok := dm["modifiedFiles"].([]string); ok {
			for _, s := range arr {
				modifiedSet[s] = struct{}{}
			}
		}
	}

	for _, msg := range messages {
		if msg.Role != "assistant" {
			continue
		}
		for _, b := range msg.Content {
			if b.Type != "toolCall" || b.Arguments == nil {
				continue
			}
			p, ok := b.Arguments["path"].(string)
			if !ok || p == "" {
				continue
			}
			switch b.Name {
			case "read":
				readSet[p] = struct{}{}
			case "write", "edit":
				modifiedSet[p] = struct{}{}
			}
		}
	}

	var readFiles []string
	for p := range readSet {
		if _, mod := modifiedSet[p]; !mod {
			readFiles = append(readFiles, p)
		}
	}
	var modifiedFiles []string
	for p := range modifiedSet {
		modifiedFiles = append(modifiedFiles, p)
	}
	sort.Strings(readFiles)
	sort.Strings(modifiedFiles)
	return readFiles, modifiedFiles
}

func formatFileOperations(readFiles, modifiedFiles []string) string {
	var sections []string
	if len(readFiles) > 0 {
		sections = append(sections, fmt.Sprintf("<read-files>\n%s\n</read-files>", strings.Join(readFiles, "\n")))
	}
	if len(modifiedFiles) > 0 {
		sections = append(sections, fmt.Sprintf("<modified-files>\n%s\n</modified-files>", strings.Join(modifiedFiles, "\n")))
	}
	if len(sections) == 0 {
		return ""
	}
	return "\n\n" + strings.Join(sections, "\n\n")
}

// PrepareCompaction extracts messages to summarize, cut boundary, prior summary, and file ops.
func PrepareCompaction(pathEntries []SessionEntry, settings CompactionSettings) *CompactionPreparation {
	return PrepareCompactionWithKeepRecent(pathEntries, settings, settings.KeepRecentTokens)
}

// PrepareCompactionWithKeepRecent prepares compaction using an explicit keepRecentTokens override
// (e.g. 0 for overflow recovery or budget.RetainTokens for capacity-scaled compaction).
func PrepareCompactionWithKeepRecent(pathEntries []SessionEntry, settings CompactionSettings, keepRecentTokens int) *CompactionPreparation {
	if len(pathEntries) == 0 {
		return nil
	}
	if pathEntries[len(pathEntries)-1].Type == EntryTypeCompaction {
		return nil
	}

	leafID := pathEntries[len(pathEntries)-1].ID
	activeEntries := BuildContextEntries(pathEntries, leafID)
	if len(activeEntries) == 0 {
		return nil
	}

	var prevSummary string
	var hasPrevSummary bool
	var prevDetails any
	boundaryStart := 0
	if activeEntries[0].Type == EntryTypeCompaction {
		prevSummary = activeEntries[0].Summary
		hasPrevSummary = true
		prevDetails = activeEntries[0].Details
		boundaryStart = 1
	}

	ctx := BuildSessionContext(pathEntries, leafID)
	tokensBefore := EstimateSessionContextTokens(ctx.Messages)

	cut := FindCutPoint(activeEntries, boundaryStart, len(activeEntries), keepRecentTokens)
	if cut.FirstKeptEntryIndex < 0 || cut.FirstKeptEntryIndex >= len(activeEntries) {
		return nil
	}
	firstKeptID := activeEntries[cut.FirstKeptEntryIndex].ID

	var msgsToSummarize []ai.Message
	for i := boundaryStart; i < cut.FirstKeptEntryIndex; i++ {
		if activeEntries[i].Type == EntryTypeCompaction {
			continue
		}
		for _, m := range entryToContextMessages(activeEntries[i]) {
			if m.Role != "system" {
				msgsToSummarize = append(msgsToSummarize, m)
			}
		}
	}
	if len(msgsToSummarize) == 0 {
		return nil
	}

	readFiles, modifiedFiles := extractFileOps(msgsToSummarize, prevDetails)
	return &CompactionPreparation{
		FirstKeptEntryID:    firstKeptID,
		MessagesToSummarize: msgsToSummarize,
		TokensBefore:        tokensBefore,
		PreviousSummary:     prevSummary,
		HasPreviousSummary:  hasPrevSummary,
		ReadFiles:           readFiles,
		ModifiedFiles:       modifiedFiles,
		Settings:            settings,
	}
}

func validateAndFinalizeSummary(response ai.Message, prep *CompactionPreparation, enforceShrinkGate bool) (CompactionResult, error) {
	switch response.StopReason {
	case ai.StopReasonError:
		errMsg := response.ErrorMessage
		if errMsg == "" {
			errMsg = "Unknown error"
		}
		return CompactionResult{}, fmt.Errorf("%w: Summarization failed: %s", ErrCompaction, errMsg)
	case ai.StopReasonLength:
		return CompactionResult{}, fmt.Errorf("%w: Summarization failed: generation hit the token cap and the summary is incomplete", ErrCompaction)
	case ai.StopReasonAborted:
		return CompactionResult{}, fmt.Errorf("%w: Summarization aborted", ErrCompaction)
	}

	for _, b := range response.Content {
		if b.Type == "toolCall" {
			return CompactionResult{}, fmt.Errorf("%w: Summarization attempted to call a tool", ErrCompaction)
		}
	}

	var summaryBuilder strings.Builder
	for _, b := range response.Content {
		if b.Type == "text" {
			summaryBuilder.WriteString(b.Text)
		}
	}
	summary := summaryBuilder.String()
	if strings.TrimSpace(summary) == "" {
		return CompactionResult{}, fmt.Errorf("%w: Summarization produced empty summary", ErrCompaction)
	}

	summary += formatFileOperations(prep.ReadFiles, prep.ModifiedFiles)
	if idents := ExtractIdentifiersFromMessages(prep.MessagesToSummarize); len(idents) > 0 {
		candidate, _ := BackstopDroppedIdentifiers(summary, idents)
		// Only append backstop if it still respects the shrink gate.
		if !enforceShrinkGate || EstimateFramedCompactionTokens(candidate) < estimateShadowedTokens(prep.MessagesToSummarize) {
			summary = candidate
		}
	}

	if enforceShrinkGate {
		shadowedTokens := estimateShadowedTokens(prep.MessagesToSummarize)
		framedTokens := EstimateFramedCompactionTokens(summary)
		if framedTokens >= shadowedTokens {
			return CompactionResult{}, fmt.Errorf("%w: Compaction summary did not shrink context (%d >= %d tokens)", ErrCompaction, framedTokens, shadowedTokens)
		}
	}

	readFiles := prep.ReadFiles
	if readFiles == nil {
		readFiles = []string{}
	}
	modifiedFiles := prep.ModifiedFiles
	if modifiedFiles == nil {
		modifiedFiles = []string{}
	}
	details := map[string]any{
		"readFiles":     readFiles,
		"modifiedFiles": modifiedFiles,
	}

	return CompactionResult{
		Summary:          summary,
		FirstKeptEntryID: prep.FirstKeptEntryID,
		TokensBefore:     prep.TokensBefore,
		Details:          details,
		Usage:            response.Usage,
	}, nil
}

// Compact runs flattened `<conversation>` LLM summarization with a strict shrink gate.
func Compact(
	ctx context.Context,
	prep *CompactionPreparation,
	model ai.Model,
	streamFn ai.StreamFunc,
	opts *ai.StreamOptions,
	customInstructions string,
) (CompactionResult, error) {
	if prep == nil {
		return CompactionResult{}, fmt.Errorf("%w: nil compaction preparation", ErrCompaction)
	}
	if streamFn == nil {
		streamFn = ai.Stream
	}

	convText := SerializeConversation(prep.MessagesToSummarize)
	instructions := summarizationPrompt
	if prep.HasPreviousSummary {
		instructions = updateSummarizationPrompt
	}
	if trimmed := strings.TrimSpace(customInstructions); trimmed != "" {
		instructions += "\n\nAdditional focus: " + trimmed
	}

	var prompt strings.Builder
	prompt.WriteString("<conversation>\n")
	prompt.WriteString(convText)
	prompt.WriteString("\n</conversation>\n\n")
	if prep.HasPreviousSummary {
		prompt.WriteString("<previous-summary>\n")
		prompt.WriteString(prep.PreviousSummary)
		prompt.WriteString("\n</previous-summary>\n\n")
	}
	prompt.WriteString(instructions)

	llmCtx := ai.Context{
		SystemPrompt: SummarizationSystemPrompt,
		Messages: []ai.Message{{
			Role:      "user",
			Content:   []ai.ContentBlock{ai.TextBlock(prompt.String())},
			Timestamp: nowMillis(),
		}},
	}

	reqOpts := ai.StreamOptions{}
	if opts != nil {
		reqOpts = *opts
	}
	if reqOpts.CacheRetention == "" {
		reqOpts.CacheRetention = ai.CacheRetentionNone
	}

	stream := streamFn(ctx, model, llmCtx, &reqOpts)
	if stream == nil {
		return CompactionResult{}, fmt.Errorf("%w: stream function returned nil", ErrCompaction)
	}
	resp := stream.Result()
	return validateAndFinalizeSummary(resp, prep, true)
}

// CompactWarmPrefix runs L3 prefix-cache-reusing LLM compaction with lexicographically sorted tools,
// CacheRetentionShort, preserved session ID, and a strict shrink gate (`framedTokens < shadowedTokens`).
func CompactWarmPrefix(
	ctx context.Context,
	prep *CompactionPreparation,
	warmPrefix WarmPrefixContext,
	model ai.Model,
	streamFn ai.StreamFunc,
	opts *ai.StreamOptions,
	customInstructions string,
) (CompactionResult, error) {
	if prep == nil {
		return CompactionResult{}, fmt.Errorf("%w: nil compaction preparation", ErrCompaction)
	}
	if streamFn == nil {
		streamFn = ai.Stream
	}

	sortedTools := make([]ai.Tool, len(warmPrefix.Tools))
	copy(sortedTools, warmPrefix.Tools)
	sort.Slice(sortedTools, func(i, j int) bool {
		return sortedTools[i].Name < sortedTools[j].Name
	})

	messages := SessionConvertToLLM(prep.MessagesToSummarize)
	if prep.HasPreviousSummary && prep.PreviousSummary != "" {
		alreadyPresent := false
		for _, m := range messages {
			if m.Role == "user" && strings.Contains(m.PlainText(), prep.PreviousSummary) {
				alreadyPresent = true
				break
			}
		}
		if !alreadyPresent {
			prevMsg := ai.Message{
				Role:      "user",
				Content:   []ai.ContentBlock{ai.TextBlock(CompactionSummaryPrefix + prep.PreviousSummary + CompactionSummarySuffix)},
				Timestamp: nowMillis(),
			}
			messages = append([]ai.Message{prevMsg}, messages...)
		}
	}

	instruction := WarmPrefixCompactionInstruction
	if trimmed := strings.TrimSpace(customInstructions); trimmed != "" {
		instruction += "\n\nAdditional focus: " + trimmed
	}
	messages = append(messages, ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(instruction)},
		Timestamp: nowMillis(),
	})

	llmCtx := ai.Context{
		SystemPrompt: warmPrefix.SystemPrompt,
		Messages:     messages,
		Tools:        sortedTools,
	}

	reqOpts := ai.StreamOptions{}
	if opts != nil {
		reqOpts = *opts
	}
	reqOpts.CacheRetention = ai.CacheRetentionShort
	if warmPrefix.SessionID != "" {
		reqOpts.SessionID = warmPrefix.SessionID
	}
	if reqOpts.MaxTokens == nil && prep.Settings.HeadroomTokens > 0 {
		capTokens := uint64(prep.Settings.HeadroomTokens)
		if model.MaxTokens > 0 && model.MaxTokens < capTokens {
			capTokens = model.MaxTokens
		}
		if capTokens > 0 {
			reqOpts.MaxTokens = &capTokens
		}
	}

	stream := streamFn(ctx, model, llmCtx, &reqOpts)
	if stream == nil {
		return CompactionResult{}, fmt.Errorf("%w: stream function returned nil", ErrCompaction)
	}
	resp := stream.Result()
	return validateAndFinalizeSummary(resp, prep, true)
}
