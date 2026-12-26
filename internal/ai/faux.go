package ai

import (
	"context"
	"encoding/json"
	"fmt"
	"sync"
	"sync/atomic"
	"time"
)

var fauxProviderSeq atomic.Uint64

// FauxRequest captures a single request sent to a FauxProvider for offline test assertions.
type FauxRequest struct {
	Model   Model
	Context Context
	Options *StreamOptions
}

type fauxStep struct {
	msg *Message
	fn  func(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) (Message, error)
}

// FauxProvider is a deterministic, thread-safe, offline scriptable Provider for tests.
type FauxProvider struct {
	api      string
	mu       sync.Mutex
	queue    []fauxStep
	requests []FauxRequest
}

// NewFauxProvider constructs a FauxProvider with a unique wire API name (or a caller-supplied
// API name if provided) so parallel tests never collide in the global provider registry.
func NewFauxProvider(api ...string) *FauxProvider {
	name := ""
	if len(api) > 0 && api[0] != "" {
		name = api[0]
	} else {
		id := fauxProviderSeq.Add(1)
		name = fmt.Sprintf("faux-%d", id)
	}
	return &FauxProvider{api: name}
}

// API returns the wire API identifier for this FauxProvider.
func (f *FauxProvider) API() string {
	return f.api
}

// Register installs this FauxProvider in the global provider registry and returns f.
func (f *FauxProvider) Register() *FauxProvider {
	RegisterProvider(f)
	return f
}

// Unregister removes this FauxProvider from the global provider registry.
func (f *FauxProvider) Unregister() {
	UnregisterProvider(f.api)
}

// Model returns a Model descriptor routed to this FauxProvider.
func (f *FauxProvider) Model() Model {
	return Model{
		ID:            "faux-1",
		Name:          "Faux Model",
		API:           f.api,
		Provider:      "faux",
		BaseURL:       "http://localhost:0",
		Reasoning:     true,
		Input:         []string{"text", "image"},
		ContextWindow: 128_000,
		MaxTokens:     16_384,
		Cost:          ModelCost{Input: 1.0, Output: 2.0, CacheRead: 0.1},
	}
}

// QueueMessage enqueues an explicit assistant Message response.
func (f *FauxProvider) QueueMessage(msg Message) *FauxProvider {
	cp := msg.Clone()
	if cp.Role == "" {
		cp.Role = "assistant"
	}
	if cp.StopReason == "" {
		if len(cp.ToolCalls()) > 0 {
			cp.StopReason = StopReasonToolUse
		} else {
			cp.StopReason = StopReasonStop
		}
	}
	f.mu.Lock()
	f.queue = append(f.queue, fauxStep{msg: &cp})
	f.mu.Unlock()
	return f
}

// QueueText enqueues a plain text assistant response.
func (f *FauxProvider) QueueText(text string) *FauxProvider {
	return f.QueueMessage(Message{
		Role:       "assistant",
		Content:    []ContentBlock{TextBlock(text)},
		StopReason: StopReasonStop,
	})
}

// QueueToolCalls enqueues an assistant response containing one or more tool calls.
func (f *FauxProvider) QueueToolCalls(calls ...ContentBlock) *FauxProvider {
	blocks := make([]ContentBlock, 0, len(calls))
	for _, c := range calls {
		bc := c
		if bc.Type == "" {
			bc.Type = "toolCall"
		}
		if bc.Arguments == nil {
			bc.Arguments = map[string]any{}
		}
		blocks = append(blocks, bc)
	}
	return f.QueueMessage(Message{
		Role:       "assistant",
		Content:    blocks,
		StopReason: StopReasonToolUse,
	})
}

// QueueError enqueues an assistant error response.
func (f *FauxProvider) QueueError(errMsg string) *FauxProvider {
	return f.QueueMessage(Message{
		Role:         "assistant",
		Content:      []ContentBlock{},
		StopReason:   StopReasonError,
		ErrorMessage: errMsg,
	})
}

// QueueFunc enqueues a dynamic response generator invoked with the live request context.
func (f *FauxProvider) QueueFunc(fn func(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) (Message, error)) *FauxProvider {
	f.mu.Lock()
	f.queue = append(f.queue, fauxStep{fn: fn})
	f.mu.Unlock()
	return f
}

// Requests returns a snapshot copy of all requests received so far.
func (f *FauxProvider) Requests() []FauxRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]FauxRequest, len(f.requests))
	copy(out, f.requests)
	return out
}

// CallCount returns the number of Stream invocations handled so far.
func (f *FauxProvider) CallCount() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.requests)
}

// Reset clears both the queued responses and recorded requests.
func (f *FauxProvider) Reset() {
	f.mu.Lock()
	f.queue = nil
	f.requests = nil
	f.mu.Unlock()
}

// Stream replays the next queued response step as a full EventStream lifecycle.
func (f *FauxProvider) Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
	stream := NewEventStream(64)

	// Record request snapshot and pop next step synchronously so order is deterministic.
	var optsCopy *StreamOptions
	if opts != nil {
		cp := *opts
		optsCopy = &cp
	}
	msgsCopy := make([]Message, len(llmCtx.Messages))
	for i, m := range llmCtx.Messages {
		msgsCopy[i] = m.Clone()
	}
	toolsCopy := make([]Tool, len(llmCtx.Tools))
	copy(toolsCopy, llmCtx.Tools)

	f.mu.Lock()
	f.requests = append(f.requests, FauxRequest{
		Model: model,
		Context: Context{
			SystemPrompt: llmCtx.SystemPrompt,
			Messages:     msgsCopy,
			Tools:        toolsCopy,
		},
		Options: optsCopy,
	})
	var step fauxStep
	hasStep := len(f.queue) > 0
	if hasStep {
		step = f.queue[0]
		f.queue = f.queue[1:]
	}
	f.mu.Unlock()

	go func() {
		startTime := time.Now()
		if ctx != nil && ctx.Err() != nil {
			msg := Message{
				Role:         "assistant",
				Content:      []ContentBlock{},
				Timestamp:    startTime.UnixMilli(),
				API:          model.API,
				Provider:     model.Provider,
				Model:        model.ID,
				StopReason:   StopReasonAborted,
				ErrorMessage: ctx.Err().Error(),
			}
			stream.Push(StreamEvent{Type: EventError, Reason: StopReasonAborted, Message: &msg})
			stream.End(&msg)
			return
		}

		if !hasStep {
			msg := Message{
				Role:         "assistant",
				Content:      []ContentBlock{},
				Timestamp:    startTime.UnixMilli(),
				API:          model.API,
				Provider:     model.Provider,
				Model:        model.ID,
				StopReason:   StopReasonError,
				ErrorMessage: "faux provider queue is empty",
			}
			stream.Push(StreamEvent{Type: EventError, Reason: StopReasonError, Message: &msg})
			stream.End(&msg)
			return
		}

		var planned Message
		if step.fn != nil {
			m, err := step.fn(ctx, model, llmCtx, opts)
			if err != nil {
				reason := StopReasonError
				if ctx != nil && ctx.Err() != nil {
					reason = StopReasonAborted
				}
				msg := Message{
					Role:         "assistant",
					Content:      []ContentBlock{},
					Timestamp:    startTime.UnixMilli(),
					API:          model.API,
					Provider:     model.Provider,
					Model:        model.ID,
					StopReason:   reason,
					ErrorMessage: err.Error(),
				}
				stream.Push(StreamEvent{Type: EventError, Reason: reason, Message: &msg})
				stream.End(&msg)
				return
			}
			planned = m.Clone()
		} else {
			planned = step.msg.Clone()
		}

		output := Message{
			Role:          "assistant",
			Content:       []ContentBlock{},
			Timestamp:     startTime.UnixMilli(),
			API:           model.API,
			Provider:      model.Provider,
			Model:         model.ID,
			ThinkingLevel: planned.ThinkingLevel,
			ResponseModel: planned.ResponseModel,
			StopReason:    planned.StopReason,
			ErrorMessage:  planned.ErrorMessage,
			Usage:         planned.Usage,
		}
		if output.StopReason == "" {
			if len(planned.ToolCalls()) > 0 {
				output.StopReason = StopReasonToolUse
			} else {
				output.StopReason = StopReasonStop
			}
		}

		startSnap := output.Clone()
		stream.Push(StreamEvent{Type: EventStart, Partial: &startSnap})

		if output.StopReason == StopReasonError || output.StopReason == StopReasonAborted {
			output.DurationMs = time.Since(startTime).Milliseconds()
			finalSnap := output.Clone()
			stream.Push(StreamEvent{Type: EventError, Reason: output.StopReason, Message: &finalSnap})
			stream.End(&finalSnap)
			return
		}

		for _, block := range planned.Content {
			if ctx != nil && ctx.Err() != nil {
				output.StopReason = StopReasonAborted
				output.ErrorMessage = ctx.Err().Error()
				output.DurationMs = time.Since(startTime).Milliseconds()
				finalSnap := output.Clone()
				stream.Push(StreamEvent{Type: EventError, Reason: StopReasonAborted, Message: &finalSnap})
				stream.End(&finalSnap)
				return
			}

			idx := len(output.Content)
			switch block.Type {
			case "thinking":
				output.Content = append(output.Content, ContentBlock{
					Type:              "thinking",
					ThinkingSignature: block.ThinkingSignature,
					Redacted:          block.Redacted,
				})
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: idx, Partial: &cp})
				if block.Thinking != "" {
					output.Content[idx].Thinking = block.Thinking
					cp2 := output.Clone()
					stream.Push(StreamEvent{Type: EventThinkingDelta, ContentIndex: idx, Delta: block.Thinking, Partial: &cp2})
				}
				cp3 := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingEnd, ContentIndex: idx, Content: block.Thinking, Partial: &cp3})

			case "text":
				output.Content = append(output.Content, ContentBlock{
					Type:          "text",
					TextSignature: block.TextSignature,
				})
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextStart, ContentIndex: idx, Partial: &cp})
				if block.Text != "" {
					output.Content[idx].Text = block.Text
					cp2 := output.Clone()
					stream.Push(StreamEvent{Type: EventTextDelta, ContentIndex: idx, Delta: block.Text, Partial: &cp2})
				}
				cp3 := output.Clone()
				stream.Push(StreamEvent{Type: EventTextEnd, ContentIndex: idx, Content: block.Text, Partial: &cp3})

			case "toolCall":
				output.Content = append(output.Content, ToolCallBlock(block.ID, block.Name, map[string]any{}))
				output.Content[idx].ThoughtSignature = block.ThoughtSignature
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallStart, ContentIndex: idx, Partial: &cp})
				argsRaw, _ := json.Marshal(block.Arguments)
				if len(argsRaw) == 0 || string(argsRaw) == "null" {
					argsRaw = []byte("{}")
				}
				output.Content[idx].Arguments = CloneMap(block.Arguments)
				cp2 := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallDelta, ContentIndex: idx, Delta: string(argsRaw), Partial: &cp2})
				tcCopy := output.Content[idx]
				tcCopy.Arguments = CloneMap(tcCopy.Arguments)
				cp3 := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallEnd, ContentIndex: idx, ToolCall: &tcCopy, Partial: &cp3})

			default:
				output.Content = append(output.Content, block)
			}
		}

		if output.Usage == nil || output.Usage.TotalTokens == 0 {
			inTok := EstimateContextTokens(llmCtx)
			outTok := EstimateMessageTokens(output)
			output.Usage = &Usage{
				Input:       inTok,
				Output:      outTok,
				TotalTokens: inTok + outTok,
			}
			CalculateCost(model, output.Usage)
		}
		output.DurationMs = time.Since(startTime).Milliseconds()
		finalSnap := output.Clone()
		stream.Push(StreamEvent{Type: EventDone, Reason: output.StopReason, Message: &finalSnap})
		stream.End(&finalSnap)
	}()

	return stream
}
