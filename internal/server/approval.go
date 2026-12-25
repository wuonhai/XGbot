package server

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"sync"

	"github.com/google/uuid"
	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/userwait"
)

const sessionEventChannelCapacity = 1024

// ApprovalDecision is submitted via POST /sessions/{id}/confirm.
type ApprovalDecision struct {
	Approve      bool           `json:"approve"`
	AllowSession bool           `json:"allowSession,omitempty"`
	UpdatedArgs  map[string]any `json:"updatedArgs,omitempty"`
	Reason       string         `json:"reason,omitempty"`
}

// PendingApprovalInfo describes a tool call currently waiting on HITL approval.
type PendingApprovalInfo struct {
	SessionID     string         `json:"session_id"`
	ApprovalID    string         `json:"approval_id"`
	ToolCallID    string         `json:"tool_call_id"`
	ToolName      string         `json:"tool_name"`
	Args          map[string]any `json:"args"`
	ScopeKey      string         `json:"scope_key,omitempty"`
	Risk          string         `json:"risk,omitempty"`
	Reason        string         `json:"reason,omitempty"`
	ConnectorName string         `json:"connector_name,omitempty"`
}

// ServerEvent is a single SSE event broadcast for a session.
type ServerEvent struct {
	EventType string
	Payload   any
}

// ToJSONBytes marshals the event payload to compact JSON for SSE data lines.
func (e ServerEvent) ToJSONBytes() ([]byte, error) {
	return json.Marshal(e.Payload)
}

// NewLifecycleEvent builds a lifecycle ServerEvent (run_start, run_resume, step_start, step_end, run_end, etc.).
func NewLifecycleEvent(kind string, data map[string]any) ServerEvent {
	cp := make(map[string]any, len(data)+1)
	for k, v := range data {
		cp[k] = v
	}
	cp["type"] = kind
	return ServerEvent{EventType: kind, Payload: cp}
}

// NewAgentEvent builds a ServerEvent wrapping an agent.Event.
func NewAgentEvent(ev agent.Event) ServerEvent {
	return ServerEvent{EventType: string(ev.Type), Payload: ev}
}

// NewApprovalRequiredEvent builds an approval_required ServerEvent.
func NewApprovalRequiredEvent(info PendingApprovalInfo) ServerEvent {
	return ServerEvent{EventType: "approval_required", Payload: info}
}

// NewApprovalResolvedEvent builds an approval_resolved ServerEvent.
func NewApprovalResolvedEvent(approvalID, sessionID, toolCallID, decision string) ServerEvent {
	return ServerEvent{
		EventType: "approval_resolved",
		Payload: map[string]any{
			"type":         "approval_resolved",
			"approval_id":  approvalID,
			"session_id":   sessionID,
			"tool_call_id": toolCallID,
			"decision":     decision,
		},
	}
}

// NewErrorEvent builds an error ServerEvent.
func NewErrorEvent(message string) ServerEvent {
	return ServerEvent{
		EventType: "error",
		Payload: map[string]any{
			"type":    "error",
			"message": message,
		},
	}
}

// EventBroker is a race-free fan-out pub/sub hub for session SSE subscribers.
type EventBroker struct {
	// Immutable routing metadata for lifecycle events on a timeline.
	timelineID string
	taskID     string
	sessionID  string
	mu         sync.Mutex
	nextID     uint64
	subs       map[uint64]chan ServerEvent
}

// NewEventBroker creates a new EventBroker.
func NewEventBroker() *EventBroker {
	return &EventBroker{
		subs: make(map[uint64]chan ServerEvent),
	}
}

// Subscribe registers a new subscriber and returns its event channel and an unsubscribe func.
func (b *EventBroker) Subscribe() (<-chan ServerEvent, func()) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.nextID++
	id := b.nextID
	ch := make(chan ServerEvent, sessionEventChannelCapacity)
	b.subs[id] = ch
	var once sync.Once
	unsub := func() {
		once.Do(func() {
			b.mu.Lock()
			if c, ok := b.subs[id]; ok {
				delete(b.subs, id)
				close(c)
			}
			b.mu.Unlock()
		})
	}
	return ch, unsub
}

// Publish sends ev to all currently subscribed listeners without blocking slow consumers.
func (b *EventBroker) Publish(ev ServerEvent) {
	b.mu.Lock()
	defer b.mu.Unlock()
	for _, ch := range b.subs {
		select {
		case ch <- ev:
		default:
			// Drop on full buffer to avoid deadlocking the agent loop.
		}
	}
}

type pendingApprovalEntry struct {
	info PendingApprovalInfo
	ch   chan ApprovalDecision
}

// ApprovalGate coordinates HITL tool approvals via channels and SSE broadcast events.
type ApprovalGate struct {
	mu            sync.Mutex
	pending       map[string]*pendingApprovalEntry
	allowedScopes map[string]struct{}
	broker        *EventBroker
	auditLedger   *AuditLedger
	onEvent       func(ServerEvent)
	waitTracker   *userwait.Tracker
	bgGate        *BackgroundGate
	isBackground  bool
}

// NewApprovalGate creates an ApprovalGate wired to an EventBroker and optional AuditLedger.
func NewApprovalGate(broker *EventBroker, auditLedger *AuditLedger, onEvent func(ServerEvent)) *ApprovalGate {
	if broker == nil {
		broker = NewEventBroker()
	}
	return &ApprovalGate{
		pending:       make(map[string]*pendingApprovalEntry),
		allowedScopes: make(map[string]struct{}),
		broker:        broker,
		auditLedger:   auditLedger,
		onEvent:       onEvent,
		waitTracker:   userwait.NewTracker(),
	}
}

// SetBackgroundGate attaches a BackgroundGate so background tasks temporarily release their
// concurrency slot while blocked waiting for human approval.
func (g *ApprovalGate) SetBackgroundGate(bg *BackgroundGate) {
	g.mu.Lock()
	g.bgGate = bg
	g.isBackground = bg != nil
	g.mu.Unlock()
}

// WaitTracker returns the pause-aware userwait.Tracker used to freeze active timers during HITL waits.
func (g *ApprovalGate) WaitTracker() *userwait.Tracker {
	return g.waitTracker
}

// AllowScope records a session-level allowlist scope (e.g. "bash:git", "write").
func (g *ApprovalGate) AllowScope(scope string) {
	scope = strings.TrimSpace(scope)
	if scope == "" {
		return
	}
	g.mu.Lock()
	g.allowedScopes[scope] = struct{}{}
	g.mu.Unlock()
}

// IsScopeAllowed returns true if scope was previously approved for this session.
func (g *ApprovalGate) IsScopeAllowed(scope string) bool {
	if strings.TrimSpace(scope) == "" {
		return false
	}
	g.mu.Lock()
	_, ok := g.allowedScopes[scope]
	g.mu.Unlock()
	return ok
}

func (g *ApprovalGate) emit(ev ServerEvent) {
	if g.onEvent != nil {
		g.onEvent(ev)
	} else if g.broker != nil {
		g.broker.Publish(ev)
	}
}

// Ask blocks until an explicit HITL decision arrives, ctx is cancelled, or an optional pause/interrupt channel closes.
func (g *ApprovalGate) Ask(
	ctx context.Context,
	approvalID string,
	sessionID string,
	toolCallID string,
	toolName string,
	args map[string]any,
	pauseCh <-chan struct{},
	interruptCh <-chan struct{},
	meta ...string,
) (res agent.BeforeToolCallResult, deferredReason string) {
	if ctx.Err() != nil {
		return agent.BeforeToolCallResult{
			Block:  true,
			Reason: "Tool execution aborted",
		}, ""
	}
	endWait := g.waitTracker.Begin(sessionID)
	defer endWait()
	g.mu.Lock()
	bgGate, isBg := g.bgGate, g.isBackground
	g.mu.Unlock()
	if isBg && bgGate != nil {
		resumeSlot := bgGate.PauseForApproval(ctx)
		defer func() { _ = resumeSlot() }()
	}
	if approvalID == "" {
		approvalID = uuid.NewString()
	}
	argsCopy := cloneArgsMap(args)
	var scopeKey, risk, reason, connectorName string
	if len(meta) >= 1 {
		scopeKey = meta[0]
	}
	if len(meta) >= 2 {
		risk = meta[1]
	}
	if len(meta) >= 3 {
		reason = meta[2]
	}
	if len(meta) >= 4 {
		connectorName = meta[3]
	}
	info := PendingApprovalInfo{
		SessionID:     sessionID,
		ApprovalID:    approvalID,
		ToolCallID:    toolCallID,
		ToolName:      toolName,
		Args:          argsCopy,
		ScopeKey:      scopeKey,
		Risk:          risk,
		Reason:        reason,
		ConnectorName: connectorName,
	}
	ch := make(chan ApprovalDecision, 1)

	g.mu.Lock()
	if _, exists := g.pending[toolCallID]; exists {
		g.mu.Unlock()
		return agent.BeforeToolCallResult{
			Block:  true,
			Reason: "Duplicate pending approval id",
		}, ""
	}
	g.pending[toolCallID] = &pendingApprovalEntry{
		info: info,
		ch:   ch,
	}
	g.mu.Unlock()

	if g.auditLedger != nil {
		_, _ = g.auditLedger.Record(
			sessionID,
			"tool_approval_requested",
			toolName,
			"pending",
			fmt.Sprintf("tool_call_id=%s approval_id=%s", toolCallID, approvalID),
			"agent",
		)
	}
	g.emit(NewApprovalRequiredEvent(info))

	select {
	case decision := <-ch:
		if decision.Approve {
			return agent.BeforeToolCallResult{
				Block:       false,
				UpdatedArgs: decision.UpdatedArgs,
			}, ""
		}
		reason := strings.TrimSpace(decision.Reason)
		if reason == "" {
			reason = "Tool execution rejected by user"
		}
		return agent.BeforeToolCallResult{
			Block:  true,
			Reason: reason,
		}, ""
	case <-interruptCh:
		g.Withdraw(toolCallID, approvalID, "interrupted")
		return agent.BeforeToolCallResult{Block: true, Reason: "Approval interrupted"}, "interrupted"
	case <-pauseCh:
		g.Withdraw(toolCallID, approvalID, "paused")
		return agent.BeforeToolCallResult{Block: true, Reason: "Approval deferred"}, "paused"
	case <-ctx.Done():
		g.Withdraw(toolCallID, approvalID, "cancelled")
		return agent.BeforeToolCallResult{
			Block:  true,
			Reason: "Tool execution aborted",
		}, ""
	}
}

func (g *ApprovalGate) take(toolCallID, approvalID string) *pendingApprovalEntry {
	g.mu.Lock()
	defer g.mu.Unlock()
	entry, ok := g.pending[toolCallID]
	if !ok || entry.info.ApprovalID != approvalID {
		return nil
	}
	delete(g.pending, toolCallID)
	return entry
}

func (g *ApprovalGate) settled(info PendingApprovalInfo, label, event, reason, actor string) {
	if g.auditLedger != nil {
		ids := fmt.Sprintf("tool_call_id=%s approval_id=%s", info.ToolCallID, info.ApprovalID)
		if strings.TrimSpace(reason) != "" {
			ids = ids + " " + reason
		}
		_, _ = g.auditLedger.Record(
			info.SessionID,
			event,
			info.ToolName,
			label,
			ids,
			actor,
		)
	}
	g.emit(NewApprovalResolvedEvent(info.ApprovalID, info.SessionID, info.ToolCallID, label))
}

// Withdraw removes a pending approval when cancelled, paused, or interrupted.
func (g *ApprovalGate) Withdraw(toolCallID, approvalID, label string) {
	if entry := g.take(toolCallID, approvalID); entry != nil {
		g.settled(entry.info, label, "tool_approval_withdrawn", "", "agent")
	}
}

// Resolve delivers a human decision for a matching (toolCallID, approvalID) pair.
func (g *ApprovalGate) Resolve(toolCallID, approvalID string, decision ApprovalDecision) bool {
	entry := g.take(toolCallID, approvalID)
	if entry == nil {
		return false
	}
	label := "reject"
	auditEvent := "tool_rejected"
	auditReason := strings.TrimSpace(decision.Reason)
	if decision.Approve {
		label = "approve"
		auditEvent = "tool_approved"
		auditReason = ""
		if decision.AllowSession && entry.info.ScopeKey != "" {
			g.AllowScope(entry.info.ScopeKey)
			label = "allow_session"
			auditReason = "scope=" + entry.info.ScopeKey
		}
	}
	g.settled(entry.info, label, auditEvent, auditReason, "human")
	select {
	case entry.ch <- decision:
	default:
	}
	return true
}

// CancelAll withdraws and rejects all currently pending approvals (e.g. on /abort or /delete).
func (g *ApprovalGate) CancelAll() {
	g.cancelMatching(func(string) bool { return true }, "Session aborted")
}

func (g *ApprovalGate) cancelMatching(blocked func(string) bool, reason string) {
	g.mu.Lock()
	drained := make([]*pendingApprovalEntry, 0, len(g.pending))
	for k, v := range g.pending {
		if !blocked(v.info.ToolName) {
			continue
		}
		drained = append(drained, v)
		delete(g.pending, k)
	}
	g.mu.Unlock()

	for _, entry := range drained {
		g.settled(entry.info, "cancelled", "tool_approval_withdrawn", "", "agent")
		select {
		case entry.ch <- ApprovalDecision{Approve: false, Reason: reason}:
		default:
		}
	}
}

// ListPending returns a snapshot of all currently pending approval requests.
func (g *ApprovalGate) ListPending() []PendingApprovalInfo {
	g.mu.Lock()
	defer g.mu.Unlock()
	out := make([]PendingApprovalInfo, 0, len(g.pending))
	for _, entry := range g.pending {
		cp := entry.info
		cp.Args = cloneArgsMap(entry.info.Args)
		out = append(out, cp)
	}
	return out
}

func cloneArgsMap(src map[string]any) map[string]any {
	if src == nil {
		return map[string]any{}
	}
	b, err := json.Marshal(src)
	if err != nil {
		return map[string]any{}
	}
	var out map[string]any
	if err := json.Unmarshal(b, &out); err != nil || out == nil {
		return map[string]any{}
	}
	return out
}

// textFromBlocks extracts concatenated text from content blocks.
func textFromBlocks(blocks []ai.ContentBlock) string {
	var parts []string
	for _, b := range blocks {
		if b.Type == "text" && b.Text != "" {
			parts = append(parts, b.Text)
		}
	}
	return strings.Join(parts, "\n")
}
