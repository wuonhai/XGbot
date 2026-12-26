package ai

import (
	"bytes"
	"context"
	"encoding/json"
	"maps"
	"slices"
	"sync"
)

// Known wire API identifiers.
const (
	APIAnthropicMessages = "anthropic-messages"
	APIOpenAICompletions = "openai-completions"
	APIOpenAIResponses   = "openai-responses"
)

// Known provider identifiers.
const (
	ProviderDeepSeek  = "deepseek"
	ProviderOpenAI    = "openai"
	ProviderAnthropic = "anthropic"
)

// DeepSeek Anthropic-compatible defaults (400K context / 128K output).
const (
	DeepSeekAnthropicBaseURL      = "https://api.deepseek.com/anthropic"
	DeepSeekAnthropicDefaultModel = "deepseek-flash"
	DeepSeekOpenAIBaseURL         = "https://api.deepseek.com"
)

// StopReason indicates why an assistant generation terminated.
type StopReason string

const (
	StopReasonStop    StopReason = "stop"
	StopReasonLength  StopReason = "length"
	StopReasonToolUse StopReason = "toolUse"
	StopReasonError   StopReason = "error"
	StopReasonAborted StopReason = "aborted"
)

// ThinkingLevel controls reasoning intensity across providers.
type ThinkingLevel string

const (
	ThinkingOff     ThinkingLevel = "off"
	ThinkingMinimal ThinkingLevel = "minimal"
	ThinkingLow     ThinkingLevel = "low"
	ThinkingMedium  ThinkingLevel = "medium"
	ThinkingHigh    ThinkingLevel = "high"
	ThinkingXhigh   ThinkingLevel = "xhigh"
	ThinkingMax     ThinkingLevel = "max"
)

// CacheRetention controls prompt caching TTL policy.
type CacheRetention string

const (
	CacheRetentionNone  CacheRetention = "none"
	CacheRetentionShort CacheRetention = "short"
	CacheRetentionLong  CacheRetention = "long"
)

// ToolChoice constrains model tool selection.
type ToolChoice string

const (
	ToolChoiceAuto ToolChoice = "auto"
	ToolChoiceNone ToolChoice = "none"
)

// ContentBlock is a polymorphic content item in user, assistant, or toolResult messages.
type ContentBlock struct {
	Type string `json:"type"` // "text" | "thinking" | "image" | "toolCall"

	// Text block
	Text          string `json:"text,omitempty"`
	TextSignature string `json:"textSignature,omitempty"`

	// Thinking block
	Thinking          string `json:"thinking,omitempty"`
	ThinkingSignature string `json:"thinkingSignature,omitempty"`
	Redacted          bool   `json:"redacted,omitempty"`

	// Image block
	Data     string `json:"data,omitempty"`
	MimeType string `json:"mimeType,omitempty"`

	// ToolCall block
	ID               string         `json:"id,omitempty"`
	Name             string         `json:"name,omitempty"`
	Arguments        map[string]any `json:"arguments,omitempty"`
	ThoughtSignature string         `json:"thoughtSignature,omitempty"`
}

// TextBlock constructs a text ContentBlock.
func TextBlock(text string) ContentBlock {
	return ContentBlock{Type: "text", Text: text}
}

// ThinkingBlock constructs a thinking ContentBlock.
func ThinkingBlock(thinking string) ContentBlock {
	return ContentBlock{Type: "thinking", Thinking: thinking}
}

// ToolCallBlock constructs a toolCall ContentBlock.
func ToolCallBlock(id, name string, args map[string]any) ContentBlock {
	if args == nil {
		args = map[string]any{}
	}
	return ContentBlock{Type: "toolCall", ID: id, Name: name, Arguments: args}
}

// ImageBlock constructs an image ContentBlock.
func ImageBlock(data, mimeType string) ContentBlock {
	return ContentBlock{Type: "image", Data: data, MimeType: mimeType}
}

// UsageCost tracks USD costs per token category.
type UsageCost struct {
	Input             float64 `json:"input"`
	Output            float64 `json:"output"`
	CacheRead         float64 `json:"cacheRead"`
	CacheWrite        float64 `json:"cacheWrite"`
	Total             float64 `json:"total"`
	TotalFromProvider *bool   `json:"totalFromProvider,omitempty"`
}

// Usage tracks token counts and costs for a single LLM call.
type Usage struct {
	Input        uint64    `json:"input"`
	Output       uint64    `json:"output"`
	CacheRead    uint64    `json:"cacheRead"`
	CacheWrite   uint64    `json:"cacheWrite"`
	CacheWrite1h uint64    `json:"cacheWrite1h,omitempty"`
	TotalTokens  uint64    `json:"totalTokens"`
	Cost         UsageCost `json:"cost"`
}

// Message is the unified wire-compatible chat message for user, assistant, toolResult, and system roles.
type Message struct {
	Role      string         `json:"role"` // "user" | "assistant" | "toolResult" | "system"
	Content   []ContentBlock `json:"content"`
	Timestamp int64          `json:"timestamp"`

	// Assistant metadata
	API           string        `json:"api,omitempty"`
	Provider      string        `json:"provider,omitempty"`
	Model         string        `json:"model,omitempty"`
	ThinkingLevel ThinkingLevel `json:"thinkingLevel,omitempty"`
	Usage         *Usage        `json:"usage,omitempty"`
	StopReason    StopReason    `json:"stopReason,omitempty"`
	ErrorMessage  string        `json:"errorMessage,omitempty"`
	ResponseModel string        `json:"responseModel,omitempty"`
	DurationMs    int64         `json:"durationMs,omitempty"`

	// ToolResult metadata
	ToolCallID        string `json:"toolCallId,omitempty"`
	ToolName          string `json:"toolName,omitempty"`
	Details           any    `json:"details,omitempty"`
	StructuredContent any    `json:"structuredContent,omitempty"`
	IsError           bool   `json:"isError,omitempty"`
}

// UnmarshalJSON supports both string content ("hello") and []ContentBlock content on wire.
func (m *Message) UnmarshalJSON(data []byte) error {
	type Alias Message
	var raw struct {
		Alias
		RawContent json.RawMessage `json:"content"`
	}
	// A nested UnmarshalJSON cannot inherit the journal decoder's UseNumber.
	// Tool arguments, details and structured results can contain 64-bit IDs.
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.UseNumber()
	if err := dec.Decode(&raw); err != nil {
		return err
	}
	*m = Message(raw.Alias)
	if len(raw.RawContent) > 0 && string(raw.RawContent) != "null" {
		if raw.RawContent[0] == '"' {
			var s string
			if err := json.Unmarshal(raw.RawContent, &s); err != nil {
				return err
			}
			m.Content = []ContentBlock{TextBlock(s)}
		} else {
			var blocks []ContentBlock
			dec = json.NewDecoder(bytes.NewReader(raw.RawContent))
			dec.UseNumber()
			if err := dec.Decode(&blocks); err != nil {
				return err
			}
			m.Content = blocks
		}
	}
	if m.Content == nil {
		m.Content = []ContentBlock{}
	}
	return nil
}

// PlainText extracts concatenated text blocks from a message.
func (m Message) PlainText() string {
	var out string
	for _, b := range m.Content {
		if b.Type == "text" && b.Text != "" {
			if out != "" {
				out += "\n"
			}
			out += b.Text
		}
	}
	return out
}

// ToolCalls extracts all toolCall blocks from an assistant message.
func (m Message) ToolCalls() []ContentBlock {
	var calls []ContentBlock
	for _, b := range m.Content {
		if b.Type == "toolCall" {
			calls = append(calls, b)
		}
	}
	return calls
}

// Clone isolates the message's mutable wire data. Strings (including long
// responses and base64 images) are immutable and safe to share.
func (m Message) Clone() Message {
	m.Content = CloneContent(m.Content)
	if m.Usage != nil {
		u := *m.Usage
		if u.Cost.TotalFromProvider != nil {
			v := *u.Cost.TotalFromProvider
			u.Cost.TotalFromProvider = &v
		}
		m.Usage = &u
	}
	m.Details = CloneJSONValue(m.Details)
	m.StructuredContent = CloneJSONValue(m.StructuredContent)
	return m
}

// CloneMessages detaches a batch of messages for a new owner.
func CloneMessages(msgs []Message) []Message {
	if msgs == nil {
		return nil
	}
	out := make([]Message, len(msgs))
	for i, m := range msgs {
		out[i] = m.Clone()
	}
	return out
}

// CloneContent copies the blocks and their tool arguments for a new owner.
func CloneContent(src []ContentBlock) []ContentBlock {
	out := slices.Clone(src)
	for i := range out {
		if out[i].Arguments != nil {
			out[i].Arguments = CloneMap(out[i].Arguments)
		}
	}
	return out
}

// CloneMap copies an argument or schema object, preserving a nil map.
func CloneMap(src map[string]any) map[string]any {
	if src == nil {
		return nil
	}
	dst := make(map[string]any, len(src))
	for k, v := range src {
		dst[k] = CloneJSONValue(v)
	}
	return dst
}

// CloneJSONValue preserves the concrete types of JSON values, including
// 64-bit IDs. A tool with mutable typed data can implement CloneToolData
// without making ai depend on tools. Other opaque values must be immutable.
func CloneJSONValue(v any) any {
	switch x := v.(type) {
	case map[string]any:
		return CloneMap(x)
	case []any:
		out := slices.Clone(x)
		for i, item := range out {
			out[i] = CloneJSONValue(item)
		}
		return out
	case []map[string]any:
		out := slices.Clone(x)
		for i, item := range out {
			out[i] = CloneMap(item)
		}
		return out
	case map[string]string:
		return maps.Clone(x)
	case []string:
		return slices.Clone(x)
	case []byte:
		return slices.Clone(x)
	case json.RawMessage:
		return slices.Clone(x)
	case interface{ CloneToolData() any }:
		return x.CloneToolData()
	default:
		return v
	}
}

// Tool defines a JSON-Schema tool declaration sent to LLM providers.
type Tool struct {
	Name        string         `json:"name"`
	Description string         `json:"description"`
	Parameters  map[string]any `json:"parameters"`
}

// ModelCostTier prices tokens above a prompt-length threshold.
type ModelCostTier struct {
	MinPromptTokens uint64  `json:"minPromptTokens"`
	Input           float64 `json:"input"`
	Output          float64 `json:"output"`
	CacheRead       float64 `json:"cacheRead"`
	CacheWrite      float64 `json:"cacheWrite"`
	CacheWrite1h    float64 `json:"cacheWrite1h,omitempty"`
}

// ModelCost holds per-million-token USD pricing.
type ModelCost struct {
	Input        float64         `json:"input"`
	Output       float64         `json:"output"`
	CacheRead    float64         `json:"cacheRead"`
	CacheWrite   float64         `json:"cacheWrite"`
	CacheWrite1h float64         `json:"cacheWrite1h,omitempty"`
	Tiers        []ModelCostTier `json:"tiers,omitempty"`
}

// Model describes a concrete LLM endpoint and its capabilities.
type Model struct {
	ID            string            `json:"id"`
	Name          string            `json:"name"`
	API           string            `json:"api"`
	Provider      string            `json:"provider"`
	BaseURL       string            `json:"baseUrl"`
	Reasoning     bool              `json:"reasoning"`
	Input         []string          `json:"input,omitempty"`
	Cost          ModelCost         `json:"cost"`
	ContextWindow uint64            `json:"contextWindow"`
	MaxTokens     uint64            `json:"maxTokens"`
	Headers       map[string]string `json:"headers,omitempty"`
}

// Context is the LLM request payload passed to providers.
type Context struct {
	SystemPrompt string    `json:"systemPrompt,omitempty"`
	Messages     []Message `json:"messages"`
	Tools        []Tool    `json:"tools,omitempty"`
}

// StreamOptions configures a single LLM streaming call.
type StreamOptions struct {
	APIKey         string
	SessionID      string
	MaxTokens      *uint64
	Temperature    *float64
	Reasoning      ThinkingLevel
	CacheRetention CacheRetention
	ToolChoice     ToolChoice
	Headers        map[string]string
	SSEIdleTimeout int64 // milliseconds; <= 0 uses default
	MaxRetries     int   // < 0 disables retries; 0 uses default
	OnRetryWait    func(attempt int, status int, delayMs int64, errMsg string)
	OnAttemptStart func(attempt int)
	OnPayload      func(payload any)
}

// StreamEventType enumerates assistant streaming lifecycle events.
type StreamEventType string

const (
	EventStart         StreamEventType = "start"
	EventTextStart     StreamEventType = "text_start"
	EventTextDelta     StreamEventType = "text_delta"
	EventTextEnd       StreamEventType = "text_end"
	EventThinkingStart StreamEventType = "thinking_start"
	EventThinkingDelta StreamEventType = "thinking_delta"
	EventThinkingEnd   StreamEventType = "thinking_end"
	EventToolCallStart StreamEventType = "toolcall_start"
	EventToolCallDelta StreamEventType = "toolcall_delta"
	EventToolCallEnd   StreamEventType = "toolcall_end"
	EventDone          StreamEventType = "done"
	EventError         StreamEventType = "error"
)

// StreamEvent is emitted incrementally by an EventStream.
type StreamEvent struct {
	Type         StreamEventType
	ContentIndex int
	Delta        string
	Content      string
	ToolCall     *ContentBlock
	Partial      *Message
	Message      *Message
	Reason       StopReason
}

// EventStream is a channel-backed stream of StreamEvents resolving to a final assistant Message.
type EventStream struct {
	ch     chan StreamEvent
	done   chan struct{}
	once   sync.Once
	mu     sync.Mutex
	result *Message
}

// NewEventStream allocates a buffered EventStream.
func NewEventStream(buf int) *EventStream {
	if buf <= 0 {
		buf = 64
	}
	return &EventStream{
		ch:   make(chan StreamEvent, buf),
		done: make(chan struct{}),
	}
}

// Push sends an event unless the stream is already closed.
func (s *EventStream) Push(ev StreamEvent) {
	s.mu.Lock()
	defer s.mu.Unlock()
	select {
	case <-s.done:
		return
	default:
	}
	if ev.Type == EventDone && ev.Message != nil {
		cp := *ev.Message
		s.result = &cp
	} else if ev.Type == EventError && ev.Message != nil {
		cp := *ev.Message
		s.result = &cp
	}
	s.ch <- ev
}

// End closes the stream with an optional final message.
func (s *EventStream) End(final *Message) {
	s.once.Do(func() {
		s.mu.Lock()
		if final != nil {
			cp := *final
			s.result = &cp
		}
		close(s.done)
		close(s.ch)
		s.mu.Unlock()
	})
}

// Events returns the read-only event channel.
func (s *EventStream) Events() <-chan StreamEvent {
	return s.ch
}

// Result waits until the stream completes and returns the final assistant Message.
func (s *EventStream) Result() Message {
	for range s.ch {
	}
	<-s.done
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.result != nil {
		return *s.result
	}
	return Message{
		Role:         "assistant",
		Content:      []ContentBlock{},
		StopReason:   StopReasonError,
		ErrorMessage: "stream ended without terminal event",
	}
}

// Provider streams completions for one or more wire APIs.
type Provider interface {
	API() string
	Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream
}

// StreamFunc is a pluggable LLM streaming function (used by Agent, FauxProvider, and Checkpoint replay).
type StreamFunc func(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream
