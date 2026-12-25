package server

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"math"
	"strings"

	"github.com/wuonhai/XGbot/internal/ai"
)

func stripVolatileTimingKeys(v any) any {
	switch x := v.(type) {
	case map[string]any:
		out := make(map[string]any, len(x))
		for k, val := range x {
			if strings.HasSuffix(k, "Ms") || strings.HasSuffix(k, "At") ||
				k == "timestamp" || k == "duration" || k == "elapsed" || k == "duration_ms" {
				continue
			}
			out[k] = stripVolatileTimingKeys(val)
		}
		return out
	case []any:
		out := make([]any, len(x))
		for i, elem := range x {
			out[i] = stripVolatileTimingKeys(elem)
		}
		return out
	default:
		return v
	}
}

func normalizeContentBlocksForLoop(blocks []ai.ContentBlock) any {
	out := make([]any, len(blocks))
	for i, blk := range blocks {
		if blk.Type == "text" {
			trimmed := strings.TrimSpace(blk.Text)
			if len(trimmed) >= 2 && (trimmed[0] == '{' || trimmed[0] == '[') {
				var parsed any
				if err := json.Unmarshal([]byte(trimmed), &parsed); err == nil {
					out[i] = map[string]any{"type": blk.Type, "json": stripVolatileTimingKeys(parsed)}
					continue
				}
			}
		}
		out[i] = blk
	}
	return out
}

// LoopGuardVersion is the current loop-guard fingerprinting version.
const LoopGuardVersion uint8 = 1

// DefaultRepeatToolThresholds matches Rust pi-session DEFAULT_REPEAT_TOOL_THRESHOLDS = [3, 5, 8].
var DefaultRepeatToolThresholds = [3]int{3, 5, 8}

// LoopPattern classifies the detected tool-calling loop.
type LoopPattern string

const (
	LoopPatternRepeat      LoopPattern = "repeat"
	LoopPatternAlternating LoopPattern = "alternating"
	LoopPatternBatch       LoopPattern = "batch"
	LoopPatternError       LoopPattern = "error"
	LoopPatternPoll        LoopPattern = "poll"
)

// LoopReport summarizes a detected tool loop pattern.
type LoopReport struct {
	Kind   LoopPattern `json:"kind"`
	Tool   string      `json:"tool"`
	Count  int         `json:"count"`
	Period int         `json:"period"`
}

// Note formats the loop warning/stop instruction as a maximum-priority ContextNote.
func (r LoopReport) Note() ContextNote {
	warning := DefaultRepeatToolThresholds[1]
	stop := DefaultRepeatToolThresholds[2]
	var advice string
	switch {
	case r.Count >= stop:
		advice = "Stop the loop. Explain what is blocking progress or choose a different strategy."
	case r.Count >= warning:
		advice = "Change strategy or summarize the evidence you have."
	default:
		advice = "Check the existing results before calling another tool."
	}
	unit := "calls"
	if r.Kind == LoopPatternBatch {
		unit = "identical batches"
	}
	return ContextNote{
		Priority: math.MaxInt32,
		Text:     fmt.Sprintf("Loop guard: %d %s without new results (period %d, last tool %s). %s", r.Count, unit, r.Period, r.Tool, advice),
	}
}

// ShouldPause reports whether the loop count has reached the stop threshold.
func (r LoopReport) ShouldPause() bool {
	return r.Count >= DefaultRepeatToolThresholds[2]
}

type loopObservation struct {
	input  [32]byte
	output [32]byte
}

func sha256JSON(v any) [32]byte {
	// Go's encoding/json sorts all map keys lexicographically, producing canonical JSON!
	data, _ := json.Marshal(v)
	return sha256.Sum256(data)
}

// LoopGuard tracks per-turn tool-call observations to detect repeat, alternating,
// error, poll, and batch loops without mutating the transcript.
type LoopGuard struct {
	previous    *loopObservation
	older       *loopObservation
	repeated    int
	alternating int
	batch       *[32]byte
	batchCount  int
}

// Reset clears all loop detection history (e.g. after skipped calls or user questions).
func (g *LoopGuard) Reset() {
	g.previous = nil
	g.older = nil
	g.repeated = 0
	g.alternating = 0
	g.batch = nil
	g.batchCount = 0
}

// Observe records a single settled tool invocation and returns a LoopReport if a threshold is crossed.
func (g *LoopGuard) Observe(name string, args any, result ai.Message, version uint8) *LoopReport {
	inputDigest := sha256JSON([]any{name, args})
	var outputDigest [32]byte
	if spillHash := extractSpillSHA256(result.Details); version >= 1 && len(spillHash) == 64 {
		outputDigest = sha256JSON([]any{result.IsError, spillHash})
	} else {
		outputDigest = sha256JSON([]any{result.IsError, normalizeContentBlocksForLoop(result.Content)})
	}
	current := loopObservation{
		input:  inputDigest,
		output: outputDigest,
	}

	if g.previous != nil && *g.previous == current {
		g.repeated++
	} else {
		g.repeated = 1
	}

	// Require distinct inputs for A/B. A single poll with changing output
	// must not look like an alternating loop.
	if g.previous != nil && g.previous.input != current.input {
		if g.older != nil && *g.older == current {
			g.alternating++
		} else {
			g.alternating = 2
		}
	} else {
		g.alternating = 1
	}

	g.older = g.previous
	cp := current
	g.previous = &cp

	if g.alternating >= 4 {
		return &LoopReport{
			Kind:   LoopPatternAlternating,
			Tool:   name,
			Count:  g.alternating,
			Period: 2,
		}
	}
	if g.repeated >= DefaultRepeatToolThresholds[0] {
		kind := LoopPatternRepeat
		if result.IsError {
			kind = LoopPatternError
		} else if name == "wait_agent" || name == "job_output" {
			kind = LoopPatternPoll
		}
		return &LoopReport{
			Kind:   kind,
			Tool:   name,
			Count:  g.repeated,
			Period: 1,
		}
	}
	return nil
}

// BatchObservation represents one tool call in a settled step for ObserveBatch.
type BatchObservation struct {
	Name    string
	Args    any
	Result  ai.Message
	Skipped bool
}

// ObserveBatch processes a settled step's tool calls in declaration order and detects
// both per-call loops and multi-call (>=3) repeated batches.
func (g *LoopGuard) ObserveBatch(calls []BatchObservation, version uint8) *LoopReport {
	batchHasher := sha256.New()
	width := 0
	lastName := ""
	var report *LoopReport

	for _, c := range calls {
		if c.Skipped || c.Name == "ask_user_question" {
			g.Reset()
			width = 0
			batchHasher = sha256.New()
			report = nil
			continue
		}
		if c.Name == "todo_write" || c.Name == "team_task_update" || c.Name == "update_goal" {
			continue
		}
		report = g.Observe(c.Name, c.Args, c.Result, version)
		if version >= 1 && g.previous != nil {
			batchHasher.Write(g.previous.input[:])
			batchHasher.Write(g.previous.output[:])
			width++
			lastName = c.Name
		}
	}

	if width < 3 {
		g.batch = nil
		return report
	}
	var fp [32]byte
	copy(fp[:], batchHasher.Sum(nil))
	if g.batch != nil && *g.batch == fp {
		g.batchCount++
	} else {
		g.batchCount = 1
	}
	g.batch = &fp

	if g.batchCount >= DefaultRepeatToolThresholds[0] && (report == nil || report.Count < g.batchCount) {
		report = &LoopReport{
			Kind:   LoopPatternBatch,
			Tool:   lastName,
			Count:  g.batchCount,
			Period: width,
		}
	}
	return report
}

func extractSpillSHA256(details any) string {
	m, ok := details.(map[string]any)
	if !ok || m == nil {
		return ""
	}
	s, _ := m["spillSha256"].(string)
	return s
}
