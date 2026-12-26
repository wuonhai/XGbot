package agent

import (
	"context"
	"errors"

	"github.com/wuonhai/XGbot/internal/ai"
)

// Sentinel errors returned by Agent, RunLoop, and ContinueLoop.
var (
	ErrNoStreamFunc                = errors.New("agent: no stream function configured")
	ErrAlreadyStreaming            = errors.New("agent: already streaming")
	ErrEmptyContext                = errors.New("agent: cannot continue with no messages")
	ErrCannotContinueFromAssistant = errors.New("agent: cannot continue from assistant message")
)

// ToolExecutionMode controls whether a tool may run concurrently with sibling tool calls.
type ToolExecutionMode string

const (
	ToolExecParallel   ToolExecutionMode = "parallel"
	ToolExecSequential ToolExecutionMode = "sequential"
)

// ToolResult is returned by AgentTool.Execute.
type ToolResult struct {
	Content           []ai.ContentBlock `json:"content"`
	Details           any               `json:"details,omitempty"`
	StructuredContent any               `json:"structuredContent,omitempty"`
	IsError           bool              `json:"isError,omitempty"`
}

// ToolUpdateCallback streams incremental tool progress updates.
type ToolUpdateCallback func(partial ToolResult)

// Tool is the executable tool contract used by AgentLoop and implemented in internal/tools.
type Tool interface {
	Name() string
	Label() string
	Description() string
	Parameters() map[string]any
	ExecutionMode() ToolExecutionMode
	Execute(ctx context.Context, toolCallID string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error)
}

// BeforeToolCallResult lets a host hook approve, mutate, or block a tool call before execution.
type BeforeToolCallResult struct {
	Block       bool
	Reason      string
	Terminate   bool
	UpdatedArgs map[string]any
	// SkipExecution allows checkpoint replay to inject a recorded receipt without executing the tool.
	SkipExecution bool
	ReplayResult  *ToolResult
}

// AfterToolCallResult lets a host hook inspect/transform a tool result (e.g., L1 disk spill) or terminate the loop.
type AfterToolCallResult struct {
	Content           []ai.ContentBlock
	Details           any
	StructuredContent any
	ReplaceStructured bool
	IsError           *bool
	Terminate         bool
}

// BeforeToolCallHook runs before each tool call executes.
type BeforeToolCallHook func(ctx context.Context, toolCallID, toolName string, args map[string]any) (BeforeToolCallResult, error)

// AfterToolCallHook runs after each tool call completes.
type AfterToolCallHook func(ctx context.Context, toolCallID, toolName string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error)

// TransformContextHook mutates or prunes messages before each LLM call (e.g., L2/L3 compaction, reminders).
type TransformContextHook func(ctx context.Context, systemPrompt string, messages []ai.Message) (string, []ai.Message, error)

// GetAPIKeyFunc dynamically resolves an API key per provider before each LLM request.
type GetAPIKeyFunc func(ctx context.Context, provider string) string

// EventType enumerates AgentLoop lifecycle events serialized to SSE and recorded by checkpoints.
type EventType string

const (
	EventAgentStart         EventType = "agent_start"
	EventAgentEnd           EventType = "agent_end"
	EventTurnStart          EventType = "turn_start"
	EventTurnEnd            EventType = "turn_end"
	EventMessageStart       EventType = "message_start"
	EventMessageUpdate      EventType = "message_update"
	EventMessageEnd         EventType = "message_end"
	EventToolExecutionStart EventType = "tool_execution_start"
	EventToolExecutionUpd   EventType = "tool_execution_update"
	EventToolExecutionEnd   EventType = "tool_execution_end"
)

// Event is emitted by Agent and AgentLoop to subscribers and the SSE transport.
type Event struct {
	Type          EventType      `json:"type"`
	InboxID       uint64         `json:"inboxId,omitempty"`
	Message       *ai.Message    `json:"message,omitempty"`
	Messages      []ai.Message   `json:"messages,omitempty"`
	ToolCallID    string         `json:"toolCallId,omitempty"`
	ToolName      string         `json:"toolName,omitempty"`
	Args          map[string]any `json:"args,omitempty"`
	PartialResult *ToolResult    `json:"partialResult,omitempty"`
	Result        *ToolResult    `json:"result,omitempty"`
	IsError       bool           `json:"isError,omitempty"`
	DurationMs    int64          `json:"durationMs,omitempty"`
	ToolResults   []ai.Message   `json:"toolResults,omitempty"`
}

// StepInput is a single inbox item being prepared for a model call.
// PullInput must return a fresh instance for each step.
type StepInput struct {
	ID      uint64
	Message ai.Message
	commit  func()
}

// Commit publishes the original input to history and subscribers once.
// The host calls it synchronously in StreamFn after durable preparation.
func (in *StepInput) Commit() {
	if in != nil && in.commit != nil {
		in.commit()
	}
}

type stepInputKey struct{}

// InputFromContext returns the input for the current model call, if any.
func InputFromContext(ctx context.Context) *StepInput {
	input, _ := ctx.Value(stepInputKey{}).(*StepInput)
	return input
}

// TextToolResult is a convenience constructor for plain-text ToolResults.
func TextToolResult(text string, isError bool) ToolResult {
	return ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(text)},
		IsError: isError,
	}
}
