package server

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	outputSyncInterval = 250 * time.Millisecond
	outputSyncBytes    = 4096
)

// InboxKind enumerates persistent inbox message types.
type InboxKind string

const (
	InboxSteer     InboxKind = "steer"
	InboxInterrupt InboxKind = "interrupt"
	InboxFollowUp  InboxKind = "follow_up"
)

// TurnStatus represents the lifecycle state of a durable turn.
type TurnStatus string

const (
	StatusRunning     TurnStatus = "running"
	StatusPaused      TurnStatus = "paused"
	StatusCompleted   TurnStatus = "completed"
	StatusIncomplete  TurnStatus = "incomplete"
	StatusFailed      TurnStatus = "failed"
	StatusAborted     TurnStatus = "aborted"
	StatusInterrupted TurnStatus = "interrupted"
)

// ExtensionInfo describes a registered server extension.
type ExtensionInfo struct {
	Name         string   `json:"name"`
	Version      string   `json:"version"`
	Tools        []string `json:"tools"`
	Discoverable []string `json:"discoverable"`
}

// JournalSettings captures immutable session settings stored as seq=1 in .run.jsonl.
type JournalSettings struct {
	Brief          *TaskBrief       `json:"task_brief,omitempty"`
	SessionID      string           `json:"session_id"`
	Model          ai.Model         `json:"model"`
	Thinking       ai.ThinkingLevel `json:"thinking"`
	SystemPrompt   string           `json:"system_prompt"`
	ConfirmTools   []string         `json:"confirm_tools"`
	PermissionMode PermissionMode   `json:"permission_mode,omitempty"`
	Web            bool             `json:"web"`
	EnableUI       bool             `json:"enable_ui"`
	Extensions     []ExtensionInfo  `json:"extensions,omitempty"`
}

// TruncationAction is the recovery choice for an incomplete (output_limit) turn.
type TruncationAction string

const (
	ActionContinue   TruncationAction = "continue"
	ActionRegenerate TruncationAction = "regenerate"
)

// ResolutionOutcome reconciles a needsReview tool call with uncertain side effects.
type ResolutionOutcome string

const (
	OutcomeCompleted   ResolutionOutcome = "completed"
	OutcomeFailed      ResolutionOutcome = "failed"
	OutcomeNotExecuted ResolutionOutcome = "not_executed"
)

// Resolution reconciles one uncertain tool call during POST /sessions/{id}/resume.
type Resolution struct {
	ToolCallID string            `json:"toolCallId"`
	Outcome    ResolutionOutcome `json:"outcome"`
	Result     *string           `json:"result,omitempty"`
}

// ResumeRequest is the payload for POST /sessions/{id}/resume.
type ResumeRequest struct {
	Turn         uint64            `json:"turn"`
	Step         int               `json:"step"`
	Attempt      uint32            `json:"attempt"`
	Resolutions  []Resolution      `json:"resolutions,omitempty"`
	Action       *TruncationAction `json:"action,omitempty"`
	ExtendBudget *RunBudget        `json:"extendBudget,omitempty"`
}

// The static part of the model input is only written when it changes. A nil
// environment in older journals leaves system prompt and tools at session defaults.
type preparedEnvironment struct {
	Skills       []string  `json:"skills,omitempty"`
	SystemPrompt string    `json:"system_prompt"`
	Tools        []ai.Tool `json:"tools"`
}

func (p *preparedEnvironment) validateTools(tools []agent.Tool) error {
	current := make(map[string]agent.Tool, len(tools))
	for _, tool := range tools {
		current[tool.Name()] = tool
	}
	for _, saved := range p.Tools {
		t := current[saved.Name]
		if t == nil || t.Description() != saved.Description || !canonicalJSONEqual(t.Parameters(), true, saved.Parameters, true) {
			return ErrConflict(fmt.Sprintf("Prepared tool %q is unavailable or changed. Restore the original tool configuration before retrying.", saved.Name))
		}
	}
	return nil
}

// StepRecovery holds restored step execution state for resuming a turn.
type StepRecovery struct {
	environment  *preparedEnvironment
	Leaf         string
	Messages     []ai.Message
	Thinking     ai.ThinkingLevel
	Answer       *ai.Message
	Continuation *ai.Message
	Results      map[string]ai.Message
	Regenerate   bool
}

// StartKind distinguishes prompt, retry_prompt, and resume start actions.
type StartKind string

const (
	StartPrompt      StartKind = "prompt"
	StartRetryPrompt StartKind = "retry_prompt"
	StartResume      StartKind = "resume"
)

// StartAction tells the runner how to execute a turn.
type StartAction struct {
	Kind     StartKind
	Prompt   string
	Leaf     string
	Recovery *StepRecovery
}

// RunLogPath derives the .run.jsonl sidecar path from a .jsonl session file path.
func RunLogPath(sessionFile string) string {
	ext := filepath.Ext(sessionFile)
	if ext == "" {
		return sessionFile + ".run.jsonl"
	}
	return strings.TrimSuffix(sessionFile, ext) + ".run.jsonl"
}

// outputPatch represents a compact incremental update to streaming text blocks.
type outputPatch struct {
	Block int      `json:"block"`
	Keep  int      `json:"keep"`
	Tail  []string `json:"tail"`
}

func computeOutputPatch(oldBlocks, newBlocks []string) *outputPatch {
	block := 0
	for block < len(oldBlocks) && block < len(newBlocks) && oldBlocks[block] == newBlocks[block] {
		block++
	}
	if block == len(oldBlocks) && block == len(newBlocks) {
		return nil
	}
	keep := 0
	if block < len(oldBlocks) && block < len(newBlocks) && strings.HasPrefix(newBlocks[block], oldBlocks[block]) {
		keep = len(oldBlocks[block])
	}
	tail := make([]string, 0, len(newBlocks)-block)
	for i := block; i < len(newBlocks); i++ {
		if i == block {
			tail = append(tail, newBlocks[i][keep:])
		} else {
			tail = append(tail, newBlocks[i])
		}
	}
	return &outputPatch{Block: block, Keep: keep, Tail: tail}
}

type outputDraft struct {
	seq     uint64
	blocks  []string
	failure ai.StopReason
}

func (d *outputDraft) apply(seq uint64, patch outputPatch) error {
	if patch.Block > len(d.blocks) {
		return errors.New("invalid stream suffix")
	}
	if patch.Keep > 0 {
		if patch.Block >= len(d.blocks) || len(d.blocks[patch.Block]) != patch.Keep || len(patch.Tail) == 0 {
			return errors.New("invalid stream suffix")
		}
		d.blocks[patch.Block] += patch.Tail[0]
		d.blocks = append(d.blocks[:patch.Block+1], patch.Tail[1:]...)
	} else {
		d.blocks = append(d.blocks[:patch.Block], patch.Tail...)
	}
	d.seq = seq
	return nil
}

func visibleTextBlocks(msg ai.Message) []string {
	var out []string
	for _, b := range msg.Content {
		if b.Type == "text" && b.Text != "" {
			out = append(out, b.Text)
		}
	}
	return out
}

type inboxDelivery struct {
	Turn int `json:"turn"`
	Step int `json:"step"`
}

// InboxItem represents one persisted steer/interrupt/follow-up entry.
type InboxItem struct {
	ID            uint64         `json:"id"`
	Kind          InboxKind      `json:"kind"`
	Message       string         `json:"message"`
	At            int64          `json:"at"`
	Key           string         `json:"-"`
	InterruptTurn *uint64        `json:"-"`
	Consumed      *inboxDelivery `json:"consumed"`
}

func (it InboxItem) toUserMessage() ai.Message {
	return ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(it.Message)},
		Timestamp: it.At,
	}
}

func (it InboxItem) receipt() map[string]any {
	return map[string]any{
		"ok":       true,
		"id":       it.ID,
		"kind":     it.Kind,
		"consumed": it.Consumed,
	}
}

type journalInbox struct {
	items           map[uint64]*InboxItem
	order           []uint64
	pending         []uint64
	claimed         *uint64
	interruptCh     chan struct{}
	interruptClosed bool
}

func newJournalInbox() journalInbox {
	return journalInbox{
		items:       make(map[uint64]*InboxItem),
		interruptCh: make(chan struct{}),
	}
}

func (in *journalInbox) push(id uint64, at int64, kind InboxKind, msg, key string, turn uint64) {
	var intTurn *uint64
	if kind == InboxInterrupt {
		t := turn
		intTurn = &t
	}
	in.items[id] = &InboxItem{
		ID:            id,
		Kind:          kind,
		Message:       msg,
		At:            at,
		Key:           key,
		InterruptTurn: intTurn,
	}
	in.order = append(in.order, id)
	in.pending = append(in.pending, id)
	if kind == InboxInterrupt && !in.interruptClosed {
		close(in.interruptCh)
		in.interruptClosed = true
	}
}

func (in *journalInbox) hasPending() bool {
	return len(in.pending) > 0
}

func (in *journalInbox) interruptID() (uint64, bool) {
	for _, id := range in.pending {
		if it := in.items[id]; it != nil && it.Kind == InboxInterrupt {
			return id, true
		}
	}
	return 0, false
}

func (in *journalInbox) hasClaim() bool {
	return in.claimed != nil
}

func (in *journalInbox) claim(kind InboxKind) (*InboxItem, bool) {
	if in.claimed != nil {
		return nil, false
	}
	if kind == InboxSteer {
		if id, ok := in.interruptID(); ok {
			c := id
			in.claimed = &c
			return in.items[id], true
		}
	}
	for _, id := range in.pending {
		if it := in.items[id]; it != nil && it.Kind == kind {
			c := id
			in.claimed = &c
			return it, true
		}
	}
	return nil, false
}

func (in *journalInbox) consume(id uint64, turn, step int) error {
	idx := -1
	for i, pid := range in.pending {
		if pid == id {
			idx = i
			break
		}
	}
	if idx < 0 {
		return errors.New("unknown or already delivered inbox message")
	}
	in.pending = append(in.pending[:idx], in.pending[idx+1:]...)
	if it := in.items[id]; it != nil {
		it.Consumed = &inboxDelivery{Turn: turn, Step: step}
	}
	if _, stillHas := in.interruptID(); !stillHas && in.interruptClosed {
		in.interruptCh = make(chan struct{})
		in.interruptClosed = false
	}
	in.claimed = nil
	return nil
}

func (in *journalInbox) release() {
	in.claimed = nil
}

type journalCall struct {
	Name            string         `json:"name"`
	Args            map[string]any `json:"args,omitempty"`
	Safe            bool           `json:"safe"`
	Started         bool           `json:"started"`
	Result          *ai.Message    `json:"result,omitempty"`
	Terminate       bool           `json:"terminate"`
	Uncertainty     string         `json:"uncertainty,omitempty"`
	Nested          []any          `json:"nested,omitempty"`
	ChildModelCalls uint64         `json:"childModelCalls"`
	ChildLimited    bool           `json:"childLimited"`
}

func (c *journalCall) skippedReason() string {
	if c.Started && !c.Safe {
		return ""
	}
	if c.Result == nil {
		return ""
	}
	m, ok := c.Result.Details.(map[string]any)
	if !ok {
		return ""
	}
	s, _ := m["skipped"].(string)
	if s == "interrupt" || s == "abort" {
		return s
	}
	return ""
}

func (c *journalCall) unknown() bool {
	return c.Started && !c.Safe && (c.Result == nil || c.Uncertainty != "")
}

type truncatedAttempt struct {
	Attempt uint32                  `json:"attempt"`
	Answer  ai.Message              `json:"answer"`
	Calls   map[string]*journalCall `json:"calls"`
}

type failedAttempt struct {
	Attempt uint32     `json:"attempt"`
	Message ai.Message `json:"message"`
}

type journalStep struct {
	abandoned         bool
	guardSettled      bool
	guardAck          bool
	report            *LoopReport
	dispatched        *uint32
	drafts            map[uint32]*outputDraft
	inboxID           *uint64
	parallelTools     []string
	continuation      *ai.Message
	truncatedAttempts []truncatedAttempt
	contextReport     map[string]any
	thinking          ai.ThinkingLevel
	leaf              string
	keep              int
	tail              []ai.Message
	answer            *ai.Message
	answerAttempt     uint32
	calls             map[string]*journalCall
	failures          []failedAttempt
	attempt           uint32
	startedAt         int64
}

func newJournalStep(leaf string, keep int, tail []ai.Message, at int64) *journalStep {
	return &journalStep{
		drafts:    make(map[uint32]*outputDraft),
		calls:     make(map[string]*journalCall),
		leaf:      leaf,
		keep:      keep,
		tail:      tail,
		attempt:   1,
		startedAt: at,
	}
}

func (s *journalStep) unresolved() []string {
	out := make([]string, 0)
	for id, c := range s.calls {
		if c.unknown() {
			out = append(out, id)
		}
	}
	sort.Strings(out)
	return out
}

func (s *journalStep) currentFailure() *ai.Message {
	if len(s.failures) == 0 {
		return nil
	}
	last := s.failures[len(s.failures)-1]
	if last.Attempt == s.attempt {
		return &last.Message
	}
	return nil
}

func (s *journalStep) stopReason() ai.StopReason {
	if s.answer != nil {
		return s.answer.StopReason
	}
	if f := s.currentFailure(); f != nil {
		return f.StopReason
	}
	return ""
}

func (s *journalStep) status() string {
	if len(s.unresolved()) > 0 {
		return "needs_review"
	}
	if s.answer == nil {
		if s.currentFailure() != nil {
			return "failed"
		}
		return "requesting"
	}
	for _, c := range s.calls {
		if c.Result == nil {
			return "tools_pending"
		}
	}
	if s.stopReason() == ai.StopReasonLength {
		return "truncated"
	}
	return "completed"
}

func (s *journalStep) settleOutput(seq uint64, msg ai.Message) {
	if msg.StopReason != ai.StopReasonError && msg.StopReason != ai.StopReasonAborted {
		delete(s.drafts, s.attempt)
		return
	}
	d := s.drafts[s.attempt]
	if d == nil {
		d = &outputDraft{}
		s.drafts[s.attempt] = d
	}
	text := visibleTextBlocks(msg)
	if len(text) > 0 && len(text) >= len(d.blocks) {
		matchesPrefix := true
		for i, old := range d.blocks {
			if !strings.HasPrefix(text[i], old) {
				matchesPrefix = false
				break
			}
		}
		if matchesPrefix {
			d.blocks = text
			d.seq = seq
		}
	}
	d.failure = msg.StopReason
}

func (s *journalStep) outputs(turn, step int, running bool) []map[string]any {
	type rowItem struct {
		attempt uint32
		data    map[string]any
	}
	var items []rowItem
	for att, d := range s.drafts {
		if len(d.blocks) == 0 {
			continue
		}
		status := "interrupted"
		switch {
		case d.failure == ai.StopReasonAborted:
			status = "aborted"
		case d.failure != "":
			status = "failed"
		case running && att == s.attempt:
			status = "streaming"
		}
		blocks := make([]string, len(d.blocks))
		copy(blocks, d.blocks)
		items = append(items, rowItem{
			attempt: att,
			data: map[string]any{
				"turn":    turn,
				"step":    step,
				"attempt": att,
				"seq":     d.seq,
				"status":  status,
				"blocks":  blocks,
			},
		})
	}
	for _, old := range s.truncatedAttempts {
		blocks := visibleTextBlocks(old.Answer)
		if len(blocks) > 0 {
			items = append(items, rowItem{
				attempt: old.Attempt,
				data: map[string]any{
					"turn":    turn,
					"step":    step,
					"attempt": old.Attempt,
					"status":  "truncated",
					"blocks":  blocks,
				},
			})
		}
	}
	sort.Slice(items, func(i, j int) bool { return items[i].attempt < items[j].attempt })
	out := make([]map[string]any, len(items))
	for i, it := range items {
		out[i] = it.data
	}
	return out
}

type journalTurn struct {
	bot           *botTurn
	topicID       string
	guard         LoopGuard
	guardVersion  uint8
	lastInbox     *uint64
	control       BudgetControl
	wakeCh        chan struct{}
	wakeClosed    bool
	memory        *MemoryPlan
	memoryOutcome string
	userBytes     int
	key           string
	prompt        string
	leaf          string
	status        TurnStatus
	startedAt     int64
	attempts      uint32
	steps         []*journalStep
}

func newJournalTurn() *journalTurn {
	return &journalTurn{
		status:   StatusRunning,
		attempts: 1,
		wakeCh:   make(chan struct{}),
	}
}

func (t *journalTurn) signalPause(reason PauseInfo) {
	t.control.Pause = &reason
	if !t.wakeClosed {
		close(t.wakeCh)
		t.wakeClosed = true
	}
}

func (t *journalTurn) resumeControl(budget *RunBudget) {
	if budget != nil {
		t.control.Budget = budget.Clone()
	}
	t.control.Pause = nil
	t.control.Aborted = false
	if t.wakeClosed {
		t.wakeCh = make(chan struct{})
		t.wakeClosed = false
	}
}

func (t *journalTurn) settleGuard() {
	if len(t.steps) == 0 {
		return
	}
	st := t.steps[len(t.steps)-1]
	if st.guardSettled || st.status() != "completed" || st.answer == nil {
		return
	}
	st.guardSettled = true
	var calls []BatchObservation
	for _, block := range st.answer.Content {
		if block.Type != "toolCall" {
			continue
		}
		c := st.calls[block.ID]
		if c == nil || c.Result == nil {
			continue
		}
		args := c.Args
		if args == nil {
			args = block.Arguments
		}
		calls = append(calls, BatchObservation{
			Name:    block.Name,
			Args:    args,
			Result:  *c.Result,
			Skipped: c.skippedReason() != "",
		})
	}
	if len(calls) > 0 {
		st.report = t.guard.ObserveBatch(calls, t.guardVersion)
	}
}

func (t *journalTurn) cursor(turnNum uint64) map[string]any {
	var st *journalStep
	if len(t.steps) > 0 {
		st = t.steps[len(t.steps)-1]
	}
	live := t.status == StatusRunning
	review := []string{}
	if !live && st != nil {
		review = st.unresolved()
	}
	var stop ai.StopReason
	if st != nil {
		stop = st.stopReason()
	}

	var endReason any
	switch t.status {
	case StatusRunning:
		endReason = nil
	case StatusPaused:
		if t.control.Pause != nil {
			endReason = t.control.Pause.EndReason()
		}
	case StatusCompleted:
		if stop == ai.StopReasonToolUse {
			endReason = "tool_terminated"
		} else {
			endReason = "stop"
		}
	case StatusIncomplete:
		endReason = "output_limit"
	case StatusFailed:
		if len(review) > 0 {
			endReason = "needs_review"
		} else if stop == ai.StopReasonError {
			endReason = "model_error"
		} else {
			endReason = "failed"
		}
	case StatusAborted:
		endReason = "aborted"
	case StatusInterrupted:
		endReason = "interrupted"
	}

	attempt := t.attempts
	var answerAttempt any
	var stepStatus any
	var inboxID any
	var loopGuard any
	if st != nil {
		attempt = st.attempt
		if st.answer != nil {
			answerAttempt = st.answerAttempt
		}
		stepStatus = st.status()
		if st.inboxID != nil {
			inboxID = *st.inboxID
		}
		if st.report != nil {
			loopGuard = st.report
		}
	}

	var stopVal any
	if stop != "" {
		stopVal = stop
	}
	var memVal any
	if t.memoryOutcome != "" {
		memVal = t.memoryOutcome
	}
	var keyVal any
	if t.key != "" {
		keyVal = t.key
	}

	return map[string]any{
		"turn":           turnNum,
		"endReason":      endReason,
		"budget":         t.control.Budget,
		"usage":          t.control.Usage,
		"childUsage":     map[string]any{"modelCalls": t.control.ChildModelCalls},
		"pause":          t.control.Pause,
		"loopGuard":      loopGuard,
		"pauseRequested": live && t.control.Pause != nil,
		"abortRequested": live && t.control.Aborted,
		"stopReason":     stopVal,
		"step":           len(t.steps),
		"attempt":        attempt,
		"answerAttempt":  answerAttempt,
		"status":         t.status,
		"stepStatus":     stepStatus,
		"inboxId":        inboxID,
		"memory":         memVal,
		"idempotencyKey": keyVal,
		"needsReview":    review,
	}
}

// journalRecord is the JSONL wire format for .run.jsonl entries.
type journalRecord struct {
	Seq   uint64 `json:"seq"`
	At    int64  `json:"at"`
	Event string `json:"event"`

	// Settings
	PermissionMode PermissionMode       `json:"permission_mode,omitempty"`
	Version        uint32               `json:"version,omitempty"`
	Config         *JournalSettings     `json:"config,omitempty"`
	Topics         map[string]topicLink `json:"topics,omitempty"`
	TopicID        string               `json:"topic_id,omitempty"`

	// Begin
	Bot          *botTurn    `json:"bot,omitempty"`
	GuardVersion uint8       `json:"guard_version,omitempty"`
	Budget       *RunBudget  `json:"budget,omitempty"`
	Prompt       string      `json:"prompt,omitempty"`
	UserBytes    *int        `json:"user_bytes,omitempty"`
	Memory       *MemoryPlan `json:"memory,omitempty"`
	Leaf         string      `json:"leaf,omitempty"`
	Key          string      `json:"key,omitempty"`

	// Enqueued
	Kind    InboxKind `json:"kind,omitempty"`
	Message string    `json:"message,omitempty"`

	// Prepared / Request
	Environment   *preparedEnvironment `json:"environment,omitempty"`
	Keep          int                  `json:"keep,omitempty"`
	Tail          []ai.Message         `json:"tail,omitempty"`
	Thinking      ai.ThinkingLevel     `json:"thinking,omitempty"`
	ContextReport map[string]any       `json:"context_report,omitempty"`
	InboxID       *uint64              `json:"inbox_id,omitempty"`
	RevisedMemory *MemoryPlan          `json:"revised_memory,omitempty"`
	ParallelTools []string             `json:"parallel_tools,omitempty"`

	// Answer / Continue / Result
	AnswerMsg   *ai.Message `json:"answer_message,omitempty"`
	ContinueMsg *ai.Message `json:"continue_message,omitempty"`
	ResultMsg   *ai.Message `json:"result_message,omitempty"`
	Terminate   bool        `json:"terminate,omitempty"`

	// Output
	Attempt uint32       `json:"attempt,omitempty"`
	Patch   *outputPatch `json:"patch,omitempty"`

	// Intent / Uncertain / Child
	ID        string         `json:"id,omitempty"`
	Args      map[string]any `json:"args,omitempty"`
	Safe      bool           `json:"safe,omitempty"`
	Reason    string         `json:"reason,omitempty"`
	Parent    string         `json:"parent,omitempty"`
	EffectKey string         `json:"effect_key,omitempty"`
	Entry     any            `json:"entry,omitempty"`

	// Pause / Retry / End
	Pause         *PauseInfo   `json:"pause,omitempty"`
	Resolutions   []Resolution `json:"resolutions,omitempty"`
	Status        TurnStatus   `json:"status,omitempty"`
	MemoryOutcome string       `json:"memory_outcome,omitempty"`
}

type journalHistory struct {
	topics      map[string]topicLink
	environment *preparedEnvironment
	inbox       journalInbox
	settings    *JournalSettings
	seq         uint64
	turns       []*journalTurn
	messages    []ai.Message
}

func newJournalHistory() journalHistory {
	return journalHistory{
		topics: make(map[string]topicLink),
		inbox:  newJournalInbox(),
	}
}

func (h *journalHistory) currentTurn() *journalTurn {
	if len(h.turns) == 0 {
		return nil
	}
	return h.turns[len(h.turns)-1]
}

func (h *journalHistory) currentStep() *journalStep {
	t := h.currentTurn()
	if t == nil || len(t.steps) == 0 {
		return nil
	}
	return t.steps[len(t.steps)-1]
}

func (h *journalHistory) aborted() bool {
	t := h.currentTurn()
	return t != nil && t.control.Aborted
}

func (h *journalHistory) skipBatch() bool {
	if h.aborted() {
		return true
	}
	st := h.currentStep()
	return st != nil && st.abandoned
}

func (h *journalHistory) apply(rec journalRecord) error {
	if rec.Seq != h.seq+1 {
		return errors.New("checkpoint sequence gap")
	}
	h.seq = rec.Seq
	at := rec.At

	switch rec.Event {
	case "settings":
		if rec.Seq != 1 || rec.Config == nil {
			return errors.New("unsupported or misplaced checkpoint header")
		}
		cp := *rec.Config
		h.settings = &cp
		return nil

	case "permission_mode":
		if h.settings == nil || NormalizePermissionMode(string(rec.PermissionMode)) == PermissionLegacy {
			return errors.New("invalid permission mode")
		}
		h.settings.PermissionMode = rec.PermissionMode
		return nil

	case "topics":
		for ref, link := range rec.Topics {
			if _, exists := h.topics[ref]; exists {
				return errors.New("duplicate topic reference")
			}
			h.topics[ref] = link
		}
		return nil

	case "enqueued":
		h.inbox.push(h.seq, at, rec.Kind, rec.Message, rec.Key, uint64(len(h.turns)))
		return nil

	case "begin":
		t := newJournalTurn()
		t.bot = rec.Bot
		t.topicID = rec.TopicID
		t.guardVersion = rec.GuardVersion
		if rec.Budget != nil {
			t.control.Budget = rec.Budget.Clone()
		}
		t.userBytes = len(rec.Prompt)
		if rec.UserBytes != nil && *rec.UserBytes <= len(rec.Prompt) {
			t.userBytes = *rec.UserBytes
		}
		if rec.Memory != nil {
			cp := *rec.Memory
			t.memory = &cp
		}
		t.key = rec.Key
		t.prompt = rec.Prompt
		t.leaf = rec.Leaf
		t.startedAt = at
		h.turns = append(h.turns, t)
		return nil
	}

	turn := h.currentTurn()
	if turn == nil {
		return errors.New("missing turn")
	}
	turnID := len(h.turns)
	settle := rec.Event == "result" || rec.Event == "retry"

	switch rec.Event {
	case "compaction_dispatch":
		turn.control.Usage.ModelCalls++

	case "abort":
		turn.control.Aborted = true
		turn.control.Pause = nil
		h.inbox.release()
		if st := h.currentStep(); st != nil && st.answer != nil {
			st.abandoned = true
		}

	case "pause":
		if rec.Pause != nil {
			turn.signalPause(*rec.Pause)
		}

	case "end":
		h.inbox.release()
		turn.status = rec.Status
		turn.memoryOutcome = rec.MemoryOutcome

	case "prepared", "request":
		if rec.Keep < 0 || rec.Keep > len(h.messages) {
			return errors.New("invalid request prefix")
		}
		if rec.Environment != nil {
			h.environment = rec.Environment
		}
		if rec.InboxID != nil {
			if err := h.inbox.consume(*rec.InboxID, turnID, len(turn.steps)+1); err != nil {
				return err
			}
			id := *rec.InboxID
			turn.lastInbox = &id
			if rec.RevisedMemory != nil {
				cp := *rec.RevisedMemory
				turn.memory = &cp
			}
			turn.guard.Reset()
		}
		h.messages = append(h.messages[:rec.Keep], rec.Tail...)
		turn.control.Usage.Steps++
		st := newJournalStep(rec.Leaf, rec.Keep, rec.Tail, at)
		st.inboxID = rec.InboxID
		st.parallelTools = rec.ParallelTools
		st.contextReport = rec.ContextReport
		st.thinking = rec.Thinking
		turn.steps = append(turn.steps, st)

	case "continue":
		st := h.currentStep()
		if st == nil || turn.status != StatusIncomplete || st.status() != "truncated" {
			return errors.New("invalid output limit decision")
		}
		for _, c := range st.calls {
			if c.Started {
				return errors.New("invalid output limit decision")
			}
		}
		turn.resumeControl(rec.Budget)
		st.continuation = rec.ContinueMsg
		st.attempt++
		turn.status = StatusRunning

	case "regenerate":
		st := h.currentStep()
		if st == nil || turn.status != StatusIncomplete || st.status() != "truncated" || st.answer == nil {
			return errors.New("invalid output limit decision")
		}
		turn.resumeControl(rec.Budget)
		st.truncatedAttempts = append(st.truncatedAttempts, truncatedAttempt{
			Attempt: st.attempt,
			Answer:  *st.answer,
			Calls:   st.calls,
		})
		st.answer = nil
		st.calls = make(map[string]*journalCall)
		st.continuation = nil
		st.attempt++
		turn.status = StatusRunning

	case "retry":
		ack := turn.control.Pause != nil && turn.control.Pause.Reason == PauseLoopGuard
		turn.resumeControl(rec.Budget)
		turn.status = StatusRunning
		if st := h.currentStep(); st != nil {
			if ack {
				st.guardAck = true
			}
			st.attempt++
			for _, r := range rec.Resolutions {
				c := st.calls[r.ToolCallID]
				if c == nil {
					return errors.New("missing resolution target")
				}
				c.Uncertainty = ""
				c.Started = false
				if r.Outcome == OutcomeNotExecuted {
					c.Result = nil
				} else {
					text := ""
					if r.Result != nil {
						text = *r.Result
					}
					c.Result = &ai.Message{
						Role:       "toolResult",
						ToolCallID: r.ToolCallID,
						ToolName:   c.Name,
						Content:    []ai.ContentBlock{ai.TextBlock(text)},
						Details:    map[string]any{"reconciled": true},
						IsError:    r.Outcome == OutcomeFailed,
						Timestamp:  at,
					}
				}
			}
		} else {
			turn.attempts++
		}

	default:
		st := h.currentStep()
		if st == nil {
			return errors.New("missing step")
		}
		switch rec.Event {
		case "model_dispatch":
			if rec.Attempt != st.attempt || (st.dispatched != nil && *st.dispatched == rec.Attempt) || st.answer != nil {
				return errors.New("invalid model dispatch")
			}
			a := rec.Attempt
			st.dispatched = &a
			turn.control.Usage.ModelCalls++

		case "output":
			if st.attempt != rec.Attempt || st.answer != nil || st.currentFailure() != nil || rec.Patch == nil {
				return errors.New("stream outside active attempt")
			}
			d := st.drafts[rec.Attempt]
			if d == nil {
				d = &outputDraft{}
				st.drafts[rec.Attempt] = d
			}
			if err := d.apply(h.seq, *rec.Patch); err != nil {
				return err
			}

		case "answer":
			if rec.AnswerMsg == nil {
				return errors.New("missing answer message")
			}
			msg := *rec.AnswerMsg
			st.settleOutput(h.seq, msg)
			if msg.StopReason == ai.StopReasonError || msg.StopReason == ai.StopReasonAborted {
				st.failures = append(st.failures, failedAttempt{
					Attempt: st.attempt,
					Message: msg,
				})
			} else {
				for _, blk := range msg.Content {
					if blk.Type == "toolCall" {
						if _, dup := st.calls[blk.ID]; dup {
							return errors.New("duplicate tool call id")
						}
						st.calls[blk.ID] = &journalCall{Name: blk.Name}
					}
				}
				st.abandoned = turn.control.Aborted
				st.answerAttempt = st.attempt
				st.answer = &msg
			}

		case "intent":
			turn.control.Usage.ToolCalls++
			c := st.calls[rec.ID]
			if c == nil {
				return errors.New("unplanned tool call")
			}
			c.Started = true
			c.ChildLimited = false
			c.Args = rec.Args
			c.Safe = rec.Safe

		case "child_dispatch":
			c := st.calls[rec.Parent]
			if c == nil {
				return errors.New("missing child effect")
			}
			c.ChildModelCalls++
			turn.control.ChildModelCalls++

		case "child_limit":
			c := st.calls[rec.Parent]
			if c == nil {
				return errors.New("missing child effect")
			}
			c.ChildLimited = true

		case "nested":
			c := st.calls[rec.Parent]
			if c == nil {
				return errors.New("unplanned nested call")
			}
			c.Nested = append(c.Nested, rec.Entry)

		case "uncertain":
			c := st.calls[rec.ID]
			if c == nil {
				return errors.New("unplanned tool error")
			}
			c.Uncertainty = rec.Reason

		case "result":
			if rec.ResultMsg == nil {
				return errors.New("missing result message")
			}
			c := st.calls[rec.ResultMsg.ToolCallID]
			if c == nil {
				return errors.New("unplanned tool result")
			}
			cp := *rec.ResultMsg
			c.Result = &cp
			c.Terminate = rec.Terminate

		default:
			return fmt.Errorf("unknown checkpoint record event %q", rec.Event)
		}
	}

	if settle {
		turn.settleGuard()
	}
	return nil
}

// Journal is the durable append-only execution log (.run.jsonl) for one session.
type Journal struct {
	mu                  sync.Mutex
	path                string
	file                *os.File
	h                   journalHistory
	deferred            map[string]struct{}
	fault               string
	lastOutputSync      time.Time
	unsyncedOutputBytes int
	syncCount           uint64
}

// OpenJournal opens or creates the .run.jsonl checkpoint log for sessionFile.
func OpenJournal(sessionFile string) (*Journal, error) {
	path := RunLogPath(sessionFile)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	if err := tryLockFile(f); err != nil {
		_ = f.Close()
		return nil, ErrConflict("Session is already open in another writer")
	}

	h := newJournalHistory()
	var offset int64
	reader := bufio.NewReader(f)
	for {
		line, readErr := reader.ReadBytes('\n')
		if len(line) > 0 {
			if line[len(line)-1] != '\n' {
				// Truncate partial trailing frame from an unclean crash.
				if err := f.Truncate(offset); err != nil {
					unlockFile(f)
					_ = f.Close()
					return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
				}
				_ = f.Sync()
				break
			}
			offset += int64(len(line))
			trimmed := bytes.TrimSpace(line)
			if len(trimmed) > 0 {
				var rec journalRecord
				// Preserve opaque tool IDs and numeric values inside map[string]any.
				dec := json.NewDecoder(bytes.NewReader(trimmed))
				dec.UseNumber()
				err := dec.Decode(&rec)
				if err == nil && dec.InputOffset() != int64(len(trimmed)) {
					err = errors.New("unexpected data after journal record")
				}
				if err != nil {
					unlockFile(f)
					_ = f.Close()
					return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
				}
				if err := h.apply(rec); err != nil {
					unlockFile(f)
					_ = f.Close()
					return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
				}
			}
		}
		if readErr == io.EOF {
			break
		}
		if readErr != nil {
			unlockFile(f)
			_ = f.Close()
			return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", readErr))
		}
	}
	if _, err := f.Seek(0, io.SeekEnd); err != nil {
		unlockFile(f)
		_ = f.Close()
		return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	if h.seq > 0 && h.settings == nil {
		unlockFile(f)
		_ = f.Close()
		return nil, ErrInternal("checkpoint: invalid journal header")
	}

	// Reconcile any turn that was running when the process died.
	if t := h.currentTurn(); t != nil && t.status == StatusRunning {
		st := h.currentStep()
		if t.control.Aborted {
			t.status = StatusAborted
		} else if t.control.Pause != nil && (st == nil || len(st.unresolved()) == 0) {
			t.status = StatusPaused
		} else {
			t.status = StatusInterrupted
		}
	}

	return &Journal{
		path:     path,
		file:     f,
		h:        h,
		deferred: make(map[string]struct{}),
	}, nil
}

// Close unlocks and closes the underlying .run.jsonl file handle (essential on Windows before deletion).
func (j *Journal) Close() error {
	if j == nil {
		return nil
	}
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.file != nil {
		unlockFile(j.file)
		err := j.file.Close()
		j.file = nil
		return err
	}
	return nil
}

func (j *Journal) appendLocked(rec journalRecord, forceSync bool) error {
	if j.fault != "" {
		return errors.New(j.fault)
	}
	if j.file == nil {
		return errors.New("journal closed")
	}
	rec.Seq = j.h.seq + 1
	rec.At = nowMillis()
	data, err := json.Marshal(rec)
	if err != nil {
		j.fault = err.Error()
		return err
	}
	data = append(data, '\n')

	shouldSync := forceSync ||
		j.unsyncedOutputBytes+len(data) >= outputSyncBytes ||
		j.lastOutputSync.IsZero() ||
		time.Since(j.lastOutputSync) >= outputSyncInterval

	if _, err := j.file.Write(data); err != nil {
		j.fault = err.Error()
		return err
	}
	if shouldSync {
		if err := j.file.Sync(); err != nil {
			j.fault = err.Error()
			return err
		}
	}
	if err := j.h.apply(rec); err != nil {
		j.fault = err.Error()
		return err
	}
	if shouldSync {
		j.unsyncedOutputBytes = 0
		j.lastOutputSync = time.Now()
		j.syncCount++
	} else {
		j.unsyncedOutputBytes += len(data)
	}
	return nil
}

// Settings returns the effective settings including subsequent approval mode changes.
func (j *Journal) Settings() *JournalSettings {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.h.settings == nil {
		return nil
	}
	cp := *j.h.settings
	return &cp
}

// Initialize writes the seq=1 Settings header record.
func (j *Journal) Initialize(cfg JournalSettings) error {
	cfg.Model.Headers = nil
	if strings.ContainsAny(cfg.Model.BaseURL, "?#@") {
		return ErrBadRequest("Use a credential-free model base URL")
	}
	j.mu.Lock()
	defer j.mu.Unlock()
	ver := uint32(1)
	if len(cfg.Extensions) > 0 {
		ver = 2
	}
	if err := j.appendLocked(journalRecord{
		Event:   "settings",
		Version: ver,
		Config:  &cfg,
	}, true); err != nil {
		return ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	return nil
}

// Cursor returns the latest turn cursor snapshot (or nil if no turn exists yet).
func (j *Journal) Cursor() map[string]any {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil {
		return nil
	}
	return t.cursor(uint64(len(j.h.turns)))
}

// Emit publishes a lifecycle event carrying the current cursor snapshot.
func (j *Journal) Emit(broker *EventBroker, kind string) {
	if broker == nil {
		return
	}
	cur := j.Cursor()
	if cur == nil {
		cur = map[string]any{}
	}
	if broker.timelineID != "" {
		cur["timelineId"], cur["sessionId"] = broker.timelineID, broker.sessionID
		if broker.taskID != "" {
			cur["taskId"] = broker.taskID
		}
	}
	broker.Publish(NewLifecycleEvent(kind, cur))
}

// AnswerScopes returns stable (turn, step, attempt, timestamp) scopes for every committed assistant answer.
func (j *Journal) AnswerScopes() []map[string]any {
	j.mu.Lock()
	defer j.mu.Unlock()
	scopes := make([]map[string]any, 0)
	for i, t := range j.h.turns {
		for k, st := range t.steps {
			if st.answer != nil {
				scopes = append(scopes, map[string]any{
					"turn":      i + 1,
					"step":      k + 1,
					"attempt":   st.answerAttempt,
					"timestamp": st.answer.Timestamp,
				})
			}
		}
	}
	return scopes
}

// Outputs returns streaming, failed, interrupted, truncated, and unrecorded answer fragments.
func (j *Journal) Outputs(messages []ai.Message) []map[string]any {
	j.mu.Lock()
	defer j.mu.Unlock()
	rows := make([]map[string]any, 0)
	for i, t := range j.h.turns {
		for k, st := range t.steps {
			last := k+1 == len(t.steps)
			rows = append(rows, st.outputs(i+1, k+1, last && t.status == StatusRunning)...)
			if last && t.status == StatusInterrupted && st.answer != nil {
				blocks := visibleTextBlocks(*st.answer)
				if len(blocks) > 0 && !containsAssistantTimestamp(messages, st.answer.Timestamp) {
					rows = append(rows, map[string]any{
						"turn":    i + 1,
						"step":    k + 1,
						"attempt": st.attempt,
						"status":  "recorded",
						"blocks":  blocks,
					})
				}
			}
		}
	}
	return rows
}

func containsAssistantTimestamp(messages []ai.Message, ts int64) bool {
	for _, m := range messages {
		if m.Role == "assistant" && m.Timestamp == ts {
			return true
		}
	}
	return false
}

// LastContext returns the latest step's context metadata for GET /sessions/{id}/context.
func (j *Journal) LastContext() map[string]any {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil || len(t.steps) == 0 {
		return nil
	}
	st := t.steps[len(t.steps)-1]
	return map[string]any{
		"turn":    len(j.h.turns),
		"step":    len(t.steps),
		"attempt": st.attempt,
		"context": st.contextReport,
	}
}

// Turns returns the full inspection array for GET /sessions/{id}/turns.
func (j *Journal) Turns() []map[string]any {
	j.mu.Lock()
	defer j.mu.Unlock()
	sessionID := ""
	if j.h.settings != nil {
		sessionID = j.h.settings.SessionID
	}
	turns := make([]map[string]any, 0, len(j.h.turns))
	for i, t := range j.h.turns {
		summary := t.cursor(uint64(i + 1))
		summary["startedAt"] = t.startedAt
		steps := make([]map[string]any, 0, len(t.steps))
		for k, st := range t.steps {
			calls := make([]map[string]any, 0)
			if st.answer != nil {
				for _, blk := range st.answer.Content {
					if blk.Type != "toolCall" {
						continue
					}
					c := st.calls[blk.ID]
					if c == nil {
						continue
					}
					var skipped any
					if c.Result != nil && st.stopReason() == ai.StopReasonLength {
						skipped = "output_limit"
					} else if r := c.skippedReason(); r != "" {
						skipped = r
					}
					state := "pending"
					switch {
					case t.status == StatusRunning && c.Started && c.Result == nil:
						state = "running"
					case c.unknown():
						state = "needs_review"
					case skipped != nil:
						state = "skipped"
					case c.Result != nil:
						state = "recorded"
					case c.Started:
						state = "retryable"
					}
					calls = append(calls, map[string]any{
						"id":              blk.ID,
						"name":            c.Name,
						"state":           state,
						"skipped":         skipped,
						"childModelCalls": c.ChildModelCalls,
						"childLimited":    c.ChildLimited,
						"effectKey":       fmt.Sprintf("%s/%d/%d/%s", sessionID, i+1, k+1, blk.ID),
					})
				}
			}
			var stopVal any
			if sr := st.stopReason(); sr != "" {
				stopVal = sr
			}
			var inboxVal any
			if st.inboxID != nil {
				inboxVal = *st.inboxID
			}
			steps = append(steps, map[string]any{
				"step":       k + 1,
				"attempt":    st.attempt,
				"startedAt":  st.startedAt,
				"status":     st.status(),
				"stopReason": stopVal,
				"calls":      calls,
				"inboxId":    inboxVal,
				"loopGuard":  st.report,
				"context":    st.contextReport,
			})
		}
		summary["steps"] = steps
		turns = append(turns, summary)
	}
	return turns
}

// StepSnapshot returns detailed inspection data for GET /sessions/{id}/turns/{turn}/steps/{step}.
func (j *Journal) StepSnapshot(turn, step int) (map[string]any, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	msgs := make([]ai.Message, 0)
	for i, t := range j.h.turns {
		for k, st := range t.steps {
			if st.keep <= len(msgs) {
				msgs = append(msgs[:st.keep], st.tail...)
			}
			if i+1 == turn && k+1 == step {
				var model ai.Model
				var thinking ai.ThinkingLevel
				if j.h.settings != nil {
					model = j.h.settings.Model
					thinking = j.h.settings.Thinking
				}
				if st.thinking != "" {
					thinking = st.thinking
				}
				var stopVal any
				if sr := st.stopReason(); sr != "" {
					stopVal = sr
				}
				var inboxVal any
				if st.inboxID != nil {
					inboxVal = *st.inboxID
				}
				msgsCopy := make([]ai.Message, len(msgs))
				copy(msgsCopy, msgs)
				return map[string]any{
					"turn":              turn,
					"step":              step,
					"attempt":           st.attempt,
					"leaf":              st.leaf,
					"model":             model,
					"thinkingLevel":     thinking,
					"messages":          msgsCopy,
					"context":           st.contextReport,
					"answer":            st.answer,
					"loopGuard":         st.report,
					"calls":             st.calls,
					"failedAttempts":    st.failures,
					"truncatedAttempts": st.truncatedAttempts,
					"outputs":           st.outputs(turn, step, t.status == StatusRunning && step == len(t.steps)),
					"parallelTools":     st.parallelTools,
					"inboxId":           inboxVal,
					"status":            st.status(),
					"stopReason":        stopVal,
				}, nil
			}
		}
	}
	return nil, ErrNotFound("Unknown turn or step")
}

// Ready checks whether the journal can accept a new prompt, branch, or compaction.
func (j *Journal) Ready() error {
	j.mu.Lock()
	defer j.mu.Unlock()
	return j.readyLocked()
}

func (j *Journal) readyLocked() error {
	if j.fault != "" {
		return ErrInternal("checkpoint: " + j.fault)
	}
	if t := j.h.currentTurn(); t != nil {
		switch t.status {
		case StatusRunning, StatusPaused, StatusInterrupted, StatusFailed, StatusIncomplete:
			return ErrConflict("Unfinished turn: inspect /turns, then POST /resume")
		case StatusAborted:
			if j.h.inbox.hasPending() {
				return ErrConflict("Unfinished turn: inspect /turns, then POST /resume")
			}
		}
		if st := hStep(t); st != nil && len(st.unresolved()) > 0 {
			return ErrConflict("Unfinished turn: inspect /turns, then POST /resume")
		}
	}
	return nil
}

func hStep(t *journalTurn) *journalStep {
	if t == nil || len(t.steps) == 0 {
		return nil
	}
	return t.steps[len(t.steps)-1]
}

// Begin starts a new durable turn after validating readiness, budget, and Idempotency-Key.
func (j *Journal) Begin(prompt string, budget RunBudget, leaf, idempotencyKey string, memStore *MemoryStore) (StartAction, error) {
	return j.begin(prompt, budget, leaf, idempotencyKey, memStore, "", nil)
}

func (j *Journal) begin(prompt string, budget RunBudget, leaf, idempotencyKey string, memStore *MemoryStore, topicID string, bot *botTurn) (StartAction, error) {
	j.mu.Lock()
	if err := j.readyLocked(); err != nil {
		j.mu.Unlock()
		return StartAction{}, err
	}
	if budget.ToolTimeoutMs != nil && *budget.ToolTimeoutMs == 0 {
		j.mu.Unlock()
		return StartAction{}, ErrBadRequest("toolTimeoutMs must be positive")
	}
	if idempotencyKey != "" {
		for idx, t := range j.h.turns {
			if t.key == idempotencyKey {
				j.mu.Unlock()
				return StartAction{}, ErrConflict(fmt.Sprintf("Idempotency-Key already accepted as turn %d", idx+1))
			}
		}
	}
	j.mu.Unlock()

	var memPlan *MemoryPlan
	if memStore != nil {
		if plan, ok := memStore.Plan(prompt); ok {
			memPlan = &plan
		}
	}
	userBytes := len(prompt)
	bCopy := budget.Clone()

	j.mu.Lock()
	if bot != nil && j.h.settings != nil {
		bot.Mode = j.h.settings.PermissionMode
	}
	err := j.appendLocked(journalRecord{
		Event:        "begin",
		Bot:          bot,
		TopicID:      topicID,
		GuardVersion: LoopGuardVersion,
		Budget:       &bCopy,
		Prompt:       prompt,
		UserBytes:    &userBytes,
		Memory:       memPlan,
		Leaf:         leaf,
		Key:          idempotencyKey,
	}, true)
	j.mu.Unlock()
	if err != nil {
		return StartAction{}, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	return StartAction{Kind: StartPrompt, Prompt: prompt}, nil
}

// Resume validates the recovery cursor, reconciliations, truncation action, and budget grant.
func (j *Journal) Resume(req ResumeRequest, tools []agent.Tool) (StartAction, error) {
	return j.resume(req, tools, nil)
}

func (j *Journal) resume(req ResumeRequest, tools []agent.Tool, disabledSkills []string) (StartAction, error) {
	j.mu.Lock()
	defer j.mu.Unlock()

	t := j.h.currentTurn()
	if t == nil {
		return StartAction{}, ErrConflict("No turn to resume")
	}
	curAttempt := t.attempts
	if st := hStep(t); st != nil {
		curAttempt = st.attempt
	}
	resumable := t.status == StatusPaused || t.status == StatusFailed ||
		t.status == StatusInterrupted || t.status == StatusAborted || t.status == StatusIncomplete
	if !resumable || req.Turn != uint64(len(j.h.turns)) || req.Step != len(t.steps) || req.Attempt != curAttempt {
		return StartAction{}, ErrConflict("Completed turn or stale recovery cursor")
	}
	if (t.status == StatusIncomplete) != (req.Action != nil) {
		return StartAction{}, ErrConflict("Only an incomplete turn requires action: continue or regenerate")
	}
	budget, err := t.control.Grant(req.ExtendBudget)
	if err != nil {
		return StartAction{}, err
	}

	st := hStep(t)
	if st == nil {
		if len(req.Resolutions) > 0 {
			return StartAction{}, ErrConflict("No tool to reconcile")
		}
		if err := j.appendLocked(journalRecord{
			Event:  "retry",
			Budget: budget,
		}, true); err != nil {
			return StartAction{}, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
		}
		return StartAction{
			Kind:   StartRetryPrompt,
			Leaf:   t.leaf,
			Prompt: t.prompt,
		}, nil
	}

	// Do not advance the recovery cursor or re-enable revoked capabilities.
	if j.h.environment != nil && (st.answer == nil || (req.Action != nil && *req.Action == ActionRegenerate)) {
		for _, name := range disabledSkills {
			if slices.Contains(j.h.environment.Skills, name) {
				return StartAction{}, ErrConflict("预备快照中的 Skill 已停用，请恢复原配置后再重试。")
			}
		}
		if err := j.h.environment.validateTools(tools); err != nil {
			return StartAction{}, err
		}
	}

	// Reconcile uncertain tool calls.
	needed := make(map[string]struct{})
	for _, id := range st.unresolved() {
		needed[id] = struct{}{}
	}
	for _, r := range req.Resolutions {
		if _, ok := needed[r.ToolCallID]; !ok {
			return StartAction{}, ErrBadRequest("Expected one decision per unknown call, with a verified result for completed/failed")
		}
		delete(needed, r.ToolCallID)
		if r.Outcome != OutcomeNotExecuted && (r.Result == nil || strings.TrimSpace(*r.Result) == "") {
			return StartAction{}, ErrBadRequest("Expected one decision per unknown call, with a verified result for completed/failed")
		}
	}
	if len(needed) > 0 {
		return StartAction{}, ErrConflict("Unknown side effects: reconcile every needsReview call first")
	}

	var rec journalRecord
	isRegenerate := false
	if req.Action != nil {
		switch *req.Action {
		case ActionContinue:
			contMsg := ai.Message{
				Role: "user",
				Content: []ai.ContentBlock{
					ai.TextBlock("<system-reminder>Continue from the output limit without repeating the previous answer or completed actions. Reissue any skipped tool calls with complete arguments if still needed.</system-reminder>"),
				},
				Timestamp: nowMillis(),
			}
			rec = journalRecord{
				Event:       "continue",
				Budget:      budget,
				ContinueMsg: &contMsg,
			}
		case ActionRegenerate:
			isRegenerate = true
			rec = journalRecord{
				Event:  "regenerate",
				Budget: budget,
			}
		default:
			return StartAction{}, ErrBadRequest("Invalid action (expected: continue or regenerate)")
		}
	} else {
		rec = journalRecord{
			Event:       "retry",
			Budget:      budget,
			Resolutions: req.Resolutions,
		}
	}

	if err := j.appendLocked(rec, true); err != nil {
		return StartAction{}, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}

	st = j.h.currentStep()
	msgsCopy := make([]ai.Message, len(j.h.messages))
	copy(msgsCopy, j.h.messages)
	results := make(map[string]ai.Message)
	for id, c := range st.calls {
		if c.Result != nil {
			results[id] = *c.Result
		}
	}
	var ansCopy *ai.Message
	if st.answer != nil {
		cp := *st.answer
		ansCopy = &cp
	}
	var contCopy *ai.Message
	if st.continuation != nil {
		cp := *st.continuation
		contCopy = &cp
	}
	thinking := st.thinking
	if thinking == "" && j.h.settings != nil {
		thinking = j.h.settings.Thinking
	}

	return StartAction{
		Kind: StartResume,
		Leaf: st.leaf,
		Recovery: &StepRecovery{
			environment:  j.h.environment,
			Leaf:         st.leaf,
			Messages:     msgsCopy,
			Thinking:     thinking,
			Answer:       ansCopy,
			Continuation: contCopy,
			Results:      results,
			Regenerate:   isRegenerate,
		},
	}, nil
}

// RecordPrepared persists a step preparation boundary before dispatching to the model.
func (j *Journal) RecordPrepared(
	leaf string,
	input ai.Context,
	thinking ai.ThinkingLevel,
	parallelTools []string,
	inboxID *uint64,
	revisedMemory *MemoryPlan,
	contextReport map[string]any,
	skills ...string,
) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.h.aborted() {
		return nil
	}
	allMessages := input.Messages
	env := &preparedEnvironment{SystemPrompt: input.SystemPrompt, Tools: input.Tools, Skills: skills}
	if prev := j.h.environment; prev != nil && prev.SystemPrompt == env.SystemPrompt && canonicalJSONEqual(prev.Tools, true, env.Tools, true) {
		env = nil
	}
	keep := 0
	for keep < len(j.h.messages) && keep < len(allMessages) && messagesEqual(j.h.messages[keep], allMessages[keep]) {
		keep++
	}
	tail := make([]ai.Message, len(allMessages)-keep)
	copy(tail, allMessages[keep:])
	return j.appendLocked(journalRecord{
		Event:         "prepared",
		Environment:   env,
		Leaf:          leaf,
		Keep:          keep,
		Tail:          tail,
		Thinking:      thinking,
		ContextReport: contextReport,
		InboxID:       inboxID,
		RevisedMemory: revisedMemory,
		ParallelTools: parallelTools,
	}, true)
}

func messagesEqual(a, b ai.Message) bool {
	if a.Role != b.Role || a.Timestamp != b.Timestamp || a.ToolCallID != b.ToolCallID || len(a.Content) != len(b.Content) {
		return false
	}
	ba, _ := json.Marshal(a)
	bb, _ := json.Marshal(b)
	return bytes.Equal(ba, bb)
}

// ModelAllowed checks budget/pause/loop-guard gates before a step or model dispatch.
func (j *Journal) ModelAllowed(newStep bool) (bool, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	return j.modelAllowedLocked(newStep)
}

func (j *Journal) modelAllowedLocked(newStep bool) (bool, error) {
	t := j.h.currentTurn()
	if t == nil {
		return false, errors.New("no running turn")
	}
	if t.control.Aborted || t.control.Pause != nil {
		return false, nil
	}
	// Keep the uncertain step as the recovery cursor until its outcome is
	// reconciled. A transport error does not prove that a remote write failed.
	if st := hStep(t); st != nil && len(st.unresolved()) > 0 {
		return false, errors.New("Verify unresolved tool outcomes before continuing")
	}
	if newStep && !j.h.inbox.hasClaim() {
		if st := j.h.currentStep(); st != nil && st.report != nil && !st.guardAck && st.report.ShouldPause() {
			if err := j.pauseLocked(PauseInfo{Reason: PauseLoopGuard, Detail: *st.report}); err != nil {
				return false, err
			}
			return false, nil
		}
	}
	var pauseReason *PauseInfo
	switch {
	case t.control.Expired():
		pauseReason = &PauseInfo{Reason: PauseDeadline}
	case newStep && t.control.Budget.MaxSteps != nil && t.control.Usage.Steps >= *t.control.Budget.MaxSteps:
		pauseReason = &PauseInfo{Reason: PauseMaxSteps}
	case t.control.Budget.MaxModelCalls != nil && t.control.Usage.ModelCalls >= *t.control.Budget.MaxModelCalls:
		pauseReason = &PauseInfo{Reason: PauseMaxModelCalls}
	default:
		return true, nil
	}
	if err := j.pauseLocked(*pauseReason); err != nil {
		return false, err
	}
	return false, nil
}

func (j *Journal) pauseLocked(reason PauseInfo) error {
	t := j.h.currentTurn()
	if t == nil || t.status != StatusRunning {
		return errors.New("no running turn")
	}
	if !t.control.Aborted && t.control.Pause == nil {
		cp := reason
		return j.appendLocked(journalRecord{
			Event: "pause",
			Pause: &cp,
		}, true)
	}
	return nil
}

// Internal summaries count against the running turn but are not assistant
// answers, tool steps or consumers of pending instructions.
func (j *Journal) chargeCompaction() (bool, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	if t := j.h.currentTurn(); t == nil || t.status != StatusRunning {
		return true, nil // explicit /compact outside a run
	}
	if ok, err := j.modelAllowedLocked(true); !ok || err != nil {
		return false, err
	}
	err := j.appendLocked(journalRecord{Event: "compaction_dispatch"}, true)
	return err == nil, err
}

// ChargeModelDispatch checks budget and records a ModelDispatch boundary.
func (j *Journal) ChargeModelDispatch() (bool, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	ok, err := j.modelAllowedLocked(false)
	if err != nil || !ok {
		return false, err
	}
	st := j.h.currentStep()
	if st == nil {
		return false, errors.New("no prepared step")
	}
	if st.dispatched != nil && *st.dispatched == st.attempt {
		return true, nil
	}
	if err := j.appendLocked(journalRecord{
		Event:   "model_dispatch",
		Attempt: st.attempt,
	}, true); err != nil {
		return false, err
	}
	return true, nil
}

// RecordOutput appends an incremental text-only streaming patch (with coalesced fsync).
func (j *Journal) RecordOutput(msg ai.Message) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	st := j.h.currentStep()
	if st == nil || st.answer != nil || st.currentFailure() != nil {
		return nil
	}
	att := st.attempt
	var oldBlocks []string
	if d := st.drafts[att]; d != nil {
		oldBlocks = d.blocks
	}
	patch := computeOutputPatch(oldBlocks, visibleTextBlocks(msg))
	if patch == nil {
		return nil
	}
	return j.appendLocked(journalRecord{
		Event:   "output",
		Attempt: att,
		Patch:   patch,
	}, false)
}

// RecordAnswer commits a terminal assistant message for the current step.
func (j *Journal) RecordAnswer(msg ai.Message) error {
	seen := make(map[string]struct{})
	for _, blk := range msg.Content {
		if blk.Type == "toolCall" {
			if blk.ID == "" {
				return errors.New("empty tool call id")
			}
			if _, dup := seen[blk.ID]; dup {
				return errors.New("duplicate tool call id")
			}
			seen[blk.ID] = struct{}{}
		}
	}
	j.mu.Lock()
	defer j.mu.Unlock()
	if st := j.h.currentStep(); st == nil {
		return nil
	}
	cp := msg
	return j.appendLocked(journalRecord{
		Event:     "answer",
		AnswerMsg: &cp,
	}, true)
}

// RecordIntent admits a tool call before execution, honoring budgets, pause, and interrupt gates.
func (j *Journal) RecordIntent(id, name string, args map[string]any, safe bool) (string, bool, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil || t.status != StatusRunning || t.control.Pause != nil {
		j.deferred[id] = struct{}{}
		return "", false, nil
	}
	if j.h.skipBatch() {
		j.deferred[id] = struct{}{}
		return "", false, nil
	}
	if st := hStep(t); st != nil {
		for _, call := range st.calls {
			if call.Uncertainty != "" {
				j.deferred[id] = struct{}{}
				return "", false, nil
			}
		}
	}
	if _, hasInt := j.h.inbox.interruptID(); hasInt {
		j.deferred[id] = struct{}{}
		return "", false, nil
	}
	if t.control.Expired() {
		_ = j.pauseLocked(PauseInfo{Reason: PauseDeadline})
		j.deferred[id] = struct{}{}
		return "", false, nil
	}
	if t.control.ToolSlots() == 0 {
		_ = j.pauseLocked(PauseInfo{Reason: PauseMaxToolCalls})
		j.deferred[id] = struct{}{}
		return "", false, nil
	}
	st := j.h.currentStep()
	if st == nil {
		return "", false, errors.New("missing step for tool intent")
	}
	c := st.calls[id]
	if c == nil {
		return "", false, errors.New("missing tool intent")
	}
	if c.Name != name || c.Result != nil || c.unknown() {
		return "", false, errors.New("unresolved or duplicate tool effect")
	}
	sessID := ""
	if j.h.settings != nil {
		sessID = j.h.settings.SessionID
	}
	effectKey := fmt.Sprintf("%s/%d/%d/%s", sessID, len(j.h.turns), len(t.steps), id)
	if err := j.appendLocked(journalRecord{
		Event: "intent",
		ID:    id,
		Args:  args,
		Safe:  safe,
	}, true); err != nil {
		return "", false, err
	}
	return effectKey, true, nil
}

// RecordResult persists a tool execution result receipt.
func (j *Journal) RecordResult(msg ai.Message, terminate bool) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	st := j.h.currentStep()
	if st == nil || st.calls[msg.ToolCallID] == nil || st.calls[msg.ToolCallID].Result != nil {
		return nil
	}
	cp := msg
	return j.appendLocked(journalRecord{
		Event:     "result",
		ResultMsg: &cp,
		Terminate: terminate,
	}, true)
}

// RecordUncertain marks an in-flight tool call as having uncertain side effects (needsReview).
func (j *Journal) RecordUncertain(id, reason string) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	return j.appendLocked(journalRecord{
		Event:  "uncertain",
		ID:     id,
		Reason: reason,
	}, true)
}

// SavedResult returns a previously recorded tool result for replay on resume.
func (j *Journal) SavedResult(toolCallID string) (*ai.Message, bool) {
	j.mu.Lock()
	defer j.mu.Unlock()
	st := j.h.currentStep()
	if st == nil {
		return nil, false
	}
	c := st.calls[toolCallID]
	if c == nil || c.Result == nil {
		return nil, false
	}
	cp := *c.Result
	return &cp, true
}

// SavedArgs returns previously approved/recorded arguments for toolCallID.
func (j *Journal) SavedArgs(toolCallID string) (map[string]any, bool) {
	j.mu.Lock()
	defer j.mu.Unlock()
	st := j.h.currentStep()
	if st == nil {
		return nil, false
	}
	c := st.calls[toolCallID]
	if c == nil || c.Args == nil {
		return nil, false
	}
	return cloneArgsMap(c.Args), true
}

// SkipToolResult returns a skip ToolResult if the batch was aborted or interrupted.
func (j *Journal) SkipToolResult() (*agent.ToolResult, bool) {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.h.skipBatch() {
		return &agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock("Skipped because the user stopped this batch.")},
			Details: map[string]any{"skipped": "abort"},
			IsError: true,
		}, true
	}
	if id, ok := j.h.inbox.interruptID(); ok {
		return &agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock("Skipped before execution because the user interrupted this batch. Follow the new instruction.")},
			Details: map[string]any{"skipped": "interrupt", "inboxId": id},
			IsError: true,
		}, true
	}
	return nil, false
}

// CurrentLoopGuardNote returns the active LoopGuard ContextNote if a loop was detected.
func (j *Journal) CurrentLoopGuardNote() (ContextNote, bool) {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.h.inbox.hasClaim() {
		return ContextNote{}, false
	}
	st := j.h.currentStep()
	if st == nil || st.report == nil {
		return ContextNote{}, false
	}
	return st.report.Note(), true
}

// CurrentUserPrompt returns the original turn prompt (and latest delivered inbox instruction if any).
func (j *Journal) CurrentUserPrompt() (userPrompt string, latestInstruction string) {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil {
		return "", ""
	}
	if t.userBytes <= len(t.prompt) {
		userPrompt = t.prompt[:t.userBytes]
	} else {
		userPrompt = t.prompt
	}
	var id uint64
	if j.h.inbox.claimed != nil {
		id = *j.h.inbox.claimed
	} else if t.lastInbox != nil {
		id = *t.lastInbox
	}
	if id != 0 {
		if it := j.h.inbox.items[id]; it != nil {
			latestInstruction = it.Message
		}
	}
	return userPrompt, latestInstruction
}

// ToolTimeoutMs computes the effective timeout for a tool call under the active turn's budget.
func (j *Journal) ToolTimeoutMs(declared *uint64, delegated bool) *uint64 {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil {
		return declared
	}
	return t.control.Budget.EffectiveToolTimeoutMs(declared, delegated, uint64(nowMillis()))
}

// PauseCh returns a channel that closes when the active turn is paused.
func (j *Journal) PauseCh() <-chan struct{} {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil {
		return nil
	}
	return t.wakeCh
}

// InterruptCh returns a channel that closes when an interrupt inbox message is queued.
func (j *Journal) InterruptCh() <-chan struct{} {
	j.mu.Lock()
	defer j.mu.Unlock()
	return j.h.inbox.interruptCh
}

// Defer marks a tool call as deferred due to pause or interrupt before execution.
func (j *Journal) Defer(toolCallID string) {
	j.mu.Lock()
	defer j.mu.Unlock()
	j.deferred[toolCallID] = struct{}{}
}

// ConsumeDeferred checks and clears whether toolCallID was deferred.
func (j *Journal) ConsumeDeferred(toolCallID string) bool {
	j.mu.Lock()
	defer j.mu.Unlock()
	_, ok := j.deferred[toolCallID]
	delete(j.deferred, toolCallID)
	return ok
}

// MustPause reports whether the active turn must pause before continuing.
func (j *Journal) MustPause() bool {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.fault != "" {
		return true
	}
	if t := j.h.currentTurn(); t != nil && t.control.Pause != nil {
		return true
	}
	if st := j.h.currentStep(); st != nil && len(st.unresolved()) > 0 {
		return true
	}
	return false
}

// Pause requests a user pause on the given running turn.
func (j *Journal) Pause(turn uint64) (map[string]any, bool, error) {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if t == nil {
		return nil, false, ErrConflict("No turn")
	}
	if turn != uint64(len(j.h.turns)) || (t.status != StatusRunning && t.status != StatusPaused) {
		return nil, false, ErrConflict("No matching running turn")
	}
	accepted := t.status == StatusRunning && !t.control.Aborted && t.control.Pause == nil
	if accepted {
		if err := j.pauseLocked(PauseInfo{Reason: PauseUser}); err != nil {
			return nil, false, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
		}
	}
	return t.cursor(turn), accepted, nil
}

// Abort commits an abort record and invokes cancel while holding the journal lock.
func (j *Journal) Abort(turn *uint64, cancel func()) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	if turn != nil && *turn != uint64(len(j.h.turns)) {
		return ErrConflict("Stale abort target")
	}
	t := j.h.currentTurn()
	if t != nil && t.control.Aborted {
		return nil
	}
	if t == nil || t.status != StatusRunning {
		if turn == nil {
			return nil
		}
		return ErrConflict("No matching running turn")
	}
	if err := j.appendLocked(journalRecord{Event: "abort"}, true); err != nil {
		return ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	if cancel != nil {
		cancel()
	}
	return nil
}

// Enqueue persists a steer, interrupt, or follow-up message in the session inbox with Idempotency-Key deduplication.
func (j *Journal) Enqueue(kind InboxKind, message, idempotencyKey string, turn *uint64) (map[string]any, error) {
	if strings.TrimSpace(message) == "" {
		return nil, ErrBadRequest("Empty inbox message")
	}
	if kind == InboxInterrupt && turn == nil {
		return nil, ErrBadRequest("Interrupt requires a turn")
	}
	j.mu.Lock()
	defer j.mu.Unlock()

	if idempotencyKey != "" {
		for _, id := range j.h.inbox.order {
			it := j.h.inbox.items[id]
			if it != nil && it.Key == idempotencyKey {
				turnMatch := true
				if kind == InboxInterrupt {
					turnMatch = it.InterruptTurn != nil && turn != nil && *it.InterruptTurn == *turn
				}
				if it.Kind != kind || it.Message != message || !turnMatch {
					return nil, ErrConflict("Idempotency-Key already used for a different inbox message")
				}
				return it.receipt(), nil
			}
		}
	}

	if turn != nil {
		t := j.h.currentTurn()
		allowLoopSteer := kind == InboxSteer && t != nil && t.status == StatusPaused &&
			t.control.Pause != nil && t.control.Pause.Reason == PauseLoopGuard
		if j.h.aborted() || *turn != uint64(len(j.h.turns)) || t == nil || (t.status != StatusRunning && !allowLoopSteer) {
			return nil, ErrConflict("Turn is no longer running")
		}
	}

	if err := j.appendLocked(journalRecord{
		Event:   "enqueued",
		Kind:    kind,
		Message: message,
		Key:     idempotencyKey,
	}, true); err != nil {
		return nil, ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	return j.h.inbox.items[j.h.seq].receipt(), nil
}

// Inbox returns all inbox items in chronological order for GET /sessions/{id}/inbox.
func (j *Journal) Inbox() []InboxItem {
	j.mu.Lock()
	defer j.mu.Unlock()
	out := make([]InboxItem, 0, len(j.h.inbox.order))
	for _, id := range j.h.inbox.order {
		if it := j.h.inbox.items[id]; it != nil {
			out = append(out, *it)
		}
	}
	return out
}

// PendingInbox returns pending inbox items for GET /sessions/{id}.
func (j *Journal) PendingInbox() []InboxItem {
	j.mu.Lock()
	defer j.mu.Unlock()
	out := make([]InboxItem, 0, len(j.h.inbox.pending))
	for _, id := range j.h.inbox.pending {
		if it := j.h.inbox.items[id]; it != nil {
			out = append(out, *it)
		}
	}
	return out
}

// ClaimInbox claims the next pending inbox item of the requested kind for the active running turn.
func (j *Journal) ClaimInbox(kind InboxKind) (*InboxItem, *MemoryPlan, bool) {
	j.mu.Lock()
	defer j.mu.Unlock()
	t := j.h.currentTurn()
	if j.fault != "" || j.h.aborted() || t == nil || t.status != StatusRunning {
		return nil, nil, false
	}
	it, ok := j.h.inbox.claim(kind)
	if !ok {
		return nil, nil, false
	}
	var revised *MemoryPlan
	if t.memory != nil && it.Kind != InboxFollowUp {
		if rev, changed := t.memory.Revised(it.Message); changed {
			revised = &rev
		}
	}
	cp := *it
	return &cp, revised, true
}

// Finish commits the terminal End record for the active turn and commits any derived memory plan.
func (j *Journal) Finish(failed, aborted bool, memStore *MemoryStore) error {
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.fault != "" {
		return ErrInternal("checkpoint: " + j.fault)
	}
	t := j.h.currentTurn()
	if t == nil {
		return nil
	}
	st := hStep(t)
	var status TurnStatus
	switch {
	// A denied dispatch ends the provider stream with StopReasonAborted.
	// A recorded pause still owns the cursor unless the user aborted it.
	case j.h.aborted() || (aborted && t.control.Pause == nil):
		status = StatusAborted
	case failed || (st != nil && len(st.unresolved()) > 0):
		status = StatusFailed
	case st != nil && st.status() == "truncated" && st.continuation == nil:
		status = StatusIncomplete
	case t.control.Pause != nil:
		status = StatusPaused
	default:
		stStatus := ""
		if st != nil {
			stStatus = st.status()
		}
		switch {
		case stStatus == "truncated":
			status = StatusIncomplete
		case stStatus == "completed" && j.h.inbox.hasPending():
			status = StatusInterrupted
		case stStatus == "completed":
			status = StatusCompleted
		default:
			status = StatusFailed
		}
	}

	var memoryOutcome string
	if status == StatusCompleted && t.memory != nil {
		if memStore == nil {
			return ErrConflict("Missing learned memory store")
		}
		sessID := ""
		if j.h.settings != nil {
			sessID = j.h.settings.SessionID
		}
		outcome, err := memStore.Commit(sessID, uint64(len(j.h.turns)), *t.memory)
		if err != nil {
			_ = j.appendLocked(journalRecord{
				Event:         "end",
				Status:        StatusFailed,
				MemoryOutcome: "failed",
			}, true)
			return err
		}
		memoryOutcome = outcome
	}

	if err := j.appendLocked(journalRecord{
		Event:         "end",
		Status:        status,
		MemoryOutcome: memoryOutcome,
	}, true); err != nil {
		return ErrInternal(fmt.Sprintf("checkpoint: %v", err))
	}
	return nil
}

// ObserveEvent updates the journal for streaming assistant output updates and tool execution end events.
func (j *Journal) ObserveEvent(ev agent.Event) error {
	switch ev.Type {
	case agent.EventMessageStart, agent.EventMessageUpdate:
		if ev.Message != nil && ev.Message.Role == "assistant" {
			return j.RecordOutput(*ev.Message)
		}
	case agent.EventToolExecutionEnd:
		if j.ConsumeDeferred(ev.ToolCallID) {
			return nil
		}
		if ev.Result != nil {
			msg := ai.Message{
				Role:              "toolResult",
				ToolCallID:        ev.ToolCallID,
				ToolName:          ev.ToolName,
				Content:           ev.Result.Content,
				Details:           ev.Result.Details,
				StructuredContent: ev.Result.StructuredContent,
				IsError:           ev.IsError,
				Timestamp:         nowMillis(),
				DurationMs:        ev.DurationMs,
			}
			return j.RecordResult(msg, false)
		}
	}
	return nil
}
