package ai

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"
)

// Registry dispatches LLM streaming and completion calls to registered wire-API providers.
type Registry struct {
	mu        sync.RWMutex
	providers map[string]Provider
}

// NewRegistry creates an empty Provider registry.
func NewRegistry() *Registry {
	return &Registry{
		providers: make(map[string]Provider),
	}
}

// Register installs p under its API() identifier, replacing any previous provider for that API.
func (r *Registry) Register(p Provider) {
	if p == nil || p.API() == "" {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	r.providers[p.API()] = p
}

// Unregister removes the provider registered for api.
func (r *Registry) Unregister(api string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.providers, api)
}

// Get retrieves the provider registered for api.
func (r *Registry) Get(api string) (Provider, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	p, ok := r.providers[api]
	return p, ok
}

// Stream dispatches a streaming completion request to the provider matching model.API.
func (r *Registry) Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
	p, ok := r.Get(model.API)
	if !ok {
		es := NewEventStream(4)
		msg := Message{
			Role:         "assistant",
			Content:      []ContentBlock{},
			Timestamp:    time.Now().UnixMilli(),
			API:          model.API,
			Provider:     model.Provider,
			Model:        model.ID,
			StopReason:   StopReasonError,
			ErrorMessage: fmt.Sprintf("no provider registered for API %q", model.API),
		}
		es.Push(StreamEvent{Type: EventError, Reason: StopReasonError, Message: &msg})
		es.End(&msg)
		return es
	}
	return p.Stream(ctx, model, llmCtx, opts)
}

// Complete executes Stream and awaits the final assistant Message.
// Returns a non-nil error when the stream finishes with StopReasonError or StopReasonAborted.
func (r *Registry) Complete(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) (Message, error) {
	msg := r.Stream(ctx, model, llmCtx, opts).Result()
	switch msg.StopReason {
	case StopReasonError:
		if msg.ErrorMessage != "" {
			return msg, errors.New(msg.ErrorMessage)
		}
		return msg, errors.New("completion failed with error")
	case StopReasonAborted:
		if ctx != nil && ctx.Err() != nil {
			return msg, ctx.Err()
		}
		if msg.ErrorMessage != "" {
			return msg, errors.New(msg.ErrorMessage)
		}
		return msg, context.Canceled
	default:
		return msg, nil
	}
}

var defaultRegistry = NewRegistry()

func init() {
	defaultRegistry.Register(NewAnthropicProvider())
	defaultRegistry.Register(NewOpenAICompletionsProvider())
	defaultRegistry.Register(NewOpenAIResponsesProvider())
}

// RegisterProvider registers a provider in the global registry.
func RegisterProvider(p Provider) {
	defaultRegistry.Register(p)
}

// UnregisterProvider removes a provider from the global registry.
func UnregisterProvider(api string) {
	defaultRegistry.Unregister(api)
}

// GetProvider returns a provider from the global registry.
func GetProvider(api string) (Provider, bool) {
	return defaultRegistry.Get(api)
}

// Stream dispatches a streaming LLM request via the global provider registry.
func Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
	return defaultRegistry.Stream(ctx, model, llmCtx, opts)
}

// Complete dispatches an LLM request via the global provider registry and awaits the final Message.
func Complete(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) (Message, error) {
	return defaultRegistry.Complete(ctx, model, llmCtx, opts)
}
