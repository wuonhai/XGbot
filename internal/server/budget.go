package server

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
)

// ContextNote is an optional bounded reminder injected into a model request.
// Higher priority notes are considered first.
type ContextNote struct {
	Priority int
	Text     string
}

// EstimateContextNoteCost charges UTF-8 bytes including the <system-reminder> wrapper.
func EstimateContextNoteCost(textBytes int) int {
	wrapped := textBytes + len("<system-reminder>\n\n</system-reminder>")
	return (wrapped+2)/3 + 8
}

// RunBudget defines per-turn execution ceilings and timeouts.
type RunBudget struct {
	MaxSteps           *uint64 `json:"maxSteps,omitempty"`
	MaxModelCalls      *uint64 `json:"maxModelCalls,omitempty"`
	MaxToolCalls       *uint64 `json:"maxToolCalls,omitempty"`
	MaxChildModelCalls *uint64 `json:"maxChildModelCalls,omitempty"`
	ToolTimeoutMs      *uint64 `json:"toolTimeoutMs,omitempty"`
	DeadlineMs         *uint64 `json:"deadlineMs,omitempty"`
}

// ParseRunBudgetStrict decodes a RunBudget JSON object, rejecting unknown fields.
func ParseRunBudgetStrict(raw []byte) (RunBudget, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	var b RunBudget
	if err := dec.Decode(&b); err != nil {
		return RunBudget{}, ErrBadRequest(fmt.Sprintf("Invalid budget: %v", err))
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return RunBudget{}, ErrBadRequest("Trailing data in budget JSON")
	}
	return b, nil
}

// Clone returns a deep copy of RunBudget.
func (b RunBudget) Clone() RunBudget {
	return RunBudget{
		MaxSteps:           copyUint64Ptr(b.MaxSteps),
		MaxModelCalls:      copyUint64Ptr(b.MaxModelCalls),
		MaxToolCalls:       copyUint64Ptr(b.MaxToolCalls),
		MaxChildModelCalls: copyUint64Ptr(b.MaxChildModelCalls),
		ToolTimeoutMs:      copyUint64Ptr(b.ToolTimeoutMs),
		DeadlineMs:         copyUint64Ptr(b.DeadlineMs),
	}
}

// RunUsage tracks durable step, model call, and tool call consumption for a turn.
type RunUsage struct {
	Steps      uint64 `json:"steps"`
	ModelCalls uint64 `json:"modelCalls"`
	ToolCalls  uint64 `json:"toolCalls"`
}

// PreStep is a read-only admission snapshot passed before a new provider attempt.
type PreStep struct {
	Turn    int
	Step    int
	Attempt uint32
	Retry   bool
	Budget  RunBudget
	Usage   RunUsage
}

// PauseReason identifies why a turn paused.
type PauseReason string

const (
	PauseUser          PauseReason = "user"
	PauseMaxSteps      PauseReason = "max_steps"
	PauseMaxModelCalls PauseReason = "max_model_calls"
	PauseMaxToolCalls  PauseReason = "max_tool_calls"
	PauseDeadline      PauseReason = "deadline"
	PausePreStep       PauseReason = "pre_step"
	PauseLoopGuard     PauseReason = "loop_guard"
	PauseRequestError  PauseReason = "request_error"
)

// PauseInfo serializes as {"reason": "...", "detail": ...} matching Rust Pause enum.
type PauseInfo struct {
	Reason PauseReason `json:"reason"`
	Detail any         `json:"detail,omitempty"`
}

// EndReason returns the SSE turn_end / pause reason string.
func (p PauseInfo) EndReason() string {
	switch p.Reason {
	case PauseUser:
		return "user_pause"
	case PausePreStep:
		return "pre_step"
	case PauseLoopGuard:
		return "loop_guard"
	case PauseRequestError:
		return "request_error"
	default:
		return "budget_exhausted"
	}
}

// BudgetControl tracks mutable budget, usage, pause state, and abort state for one turn.
type BudgetControl struct {
	Budget          RunBudget
	Usage           RunUsage
	ChildModelCalls uint64
	Pause           *PauseInfo
	Aborted         bool
}

// Expired reports whether the turn deadline has been reached.
func (c *BudgetControl) Expired() bool {
	return c.ExpiredAt(uint64(nowMillis()))
}

// ExpiredAt reports whether nowMs has reached or passed the deadline.
func (c *BudgetControl) ExpiredAt(nowMs uint64) bool {
	return c.Budget.DeadlineMs != nil && nowMs >= *c.Budget.DeadlineMs
}

// ToolSlots returns remaining permitted tool calls in the current turn.
func (c *BudgetControl) ToolSlots() int {
	if c.Budget.MaxToolCalls == nil {
		return math.MaxInt
	}
	if c.Usage.ToolCalls >= *c.Budget.MaxToolCalls {
		return 0
	}
	rem := *c.Budget.MaxToolCalls - c.Usage.ToolCalls
	if rem > uint64(math.MaxInt) {
		return math.MaxInt
	}
	return int(rem)
}

// Grant validates an optional extendBudget grant against current ceilings and pause state.
// Returns the updated RunBudget (if grant != nil) or a 409 Conflict error.
func (c *BudgetControl) Grant(grant *RunBudget) (*RunBudget, error) {
	return c.GrantAt(grant, uint64(nowMillis()))
}

// GrantAt is the deterministic version of Grant with an explicit current timestamp.
func (c *BudgetControl) GrantAt(grant *RunBudget, nowMs uint64) (*RunBudget, error) {
	limits := c.Budget.Clone()
	if grant != nil {
		pairs := []struct {
			current  **uint64
			proposed *uint64
		}{
			{&limits.MaxSteps, grant.MaxSteps},
			{&limits.MaxModelCalls, grant.MaxModelCalls},
			{&limits.MaxToolCalls, grant.MaxToolCalls},
			{&limits.MaxChildModelCalls, grant.MaxChildModelCalls},
			{&limits.ToolTimeoutMs, grant.ToolTimeoutMs},
			{&limits.DeadlineMs, grant.DeadlineMs},
		}
		for _, pair := range pairs {
			if pair.proposed != nil {
				if *pair.current == nil || *pair.proposed <= **pair.current {
					return nil, ErrConflict("extendBudget must raise an existing finite ceiling")
				}
				v := *pair.proposed
				*pair.current = &v
			}
		}
	}

	blocked := false
	if c.Pause != nil {
		switch c.Pause.Reason {
		case PauseMaxSteps:
			blocked = limits.MaxSteps != nil && *limits.MaxSteps <= c.Usage.Steps
		case PauseMaxModelCalls:
			blocked = limits.MaxModelCalls != nil && *limits.MaxModelCalls <= c.Usage.ModelCalls
		case PauseMaxToolCalls:
			blocked = limits.MaxToolCalls != nil && *limits.MaxToolCalls <= c.Usage.ToolCalls
		case PauseDeadline:
			blocked = limits.DeadlineMs != nil && *limits.DeadlineMs <= nowMs
		}
	}
	if blocked {
		return nil, ErrConflict("Budget exhausted. Raise the exhausted ceiling with extendBudget")
	}
	if grant == nil {
		return nil, nil
	}
	return &limits, nil
}

// EffectiveToolTimeoutMs returns the minimum of declared, budget toolTimeoutMs, and remaining deadline (if delegated).
func (b RunBudget) EffectiveToolTimeoutMs(declared *uint64, delegated bool, nowMs uint64) *uint64 {
	var minVal *uint64
	consider := func(v *uint64) {
		if v == nil {
			return
		}
		if minVal == nil || *v < *minVal {
			c := *v
			minVal = &c
		}
	}
	consider(declared)
	consider(b.ToolTimeoutMs)
	if delegated && b.DeadlineMs != nil {
		var rem uint64
		if *b.DeadlineMs > nowMs {
			rem = *b.DeadlineMs - nowMs
		}
		consider(&rem)
	}
	return minVal
}
