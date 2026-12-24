package ai

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func TestAnthropicProviderStreamingPayloadAndCaching(t *testing.T) {
	var (
		mu             sync.Mutex
		gotHeaders     http.Header
		gotPayload     map[string]any
		gotPath        string
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		gotHeaders = r.Header.Clone()
		gotPath = r.URL.Path
		_ = json.NewDecoder(r.Body).Decode(&gotPayload)
		mu.Unlock()

		w.Header().Set("Content-Type", "text/event-stream")
		flusher, _ := w.(http.Flusher)

		events := []string{
			"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"deepseek-flash\",\"usage\":{\"input_tokens\":100,\"output_tokens\":0,\"cache_read_input_tokens\":500,\"cache_creation_input_tokens\":200,\"cache_creation\":{\"ephemeral_1h_input_tokens\":50}}}}\n\n",
			"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me think\"}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc\"}}\n\n",
			"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
			"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n",
			"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
			"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\",\"input\":{}}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"main\"}}\n\n",
			"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\".go\\\"}\"}}\n\n",
			"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
			"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n",
			"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
		}
		for _, ev := range events {
			_, _ = w.Write([]byte(ev))
			if flusher != nil {
				flusher.Flush()
			}
		}
	}))
	defer srv.Close()

	model := DefaultDeepSeekAnthropicModel()
	model.BaseURL = srv.URL

	temp := 0.7
	llmCtx := Context{
		SystemPrompt: "You are a helpful assistant.",
		Tools: []Tool{
			{Name: "write", Description: "Write file"},
			{Name: "read", Description: "Read file"},
		},
		Messages: []Message{
			{Role: "user", Content: []ContentBlock{TextBlock("hi")}},
			{
				Role:       "assistant",
				API:        model.API,
				Provider:   model.Provider,
				Model:      model.ID,
				StopReason: StopReasonStop,
				Content: []ContentBlock{
					{Type: "thinking", Thinking: "prior thought", ThinkingSignature: "prior_sig"},
					TextBlock("prior reply"),
				},
			},
			{Role: "user", Content: []ContentBlock{TextBlock("read main.go")}},
		},
	}

	var payloadHookCalled bool
	es := NewAnthropicProvider(srv.Client()).Stream(context.Background(), model, llmCtx, &StreamOptions{
		APIKey:         "sk-ds-secret",
		Reasoning:      ThinkingMax,
		Temperature:    &temp, // must be omitted because thinking is enabled
		CacheRetention: CacheRetentionShort,
		OnPayload: func(p any) {
			payloadHookCalled = true
		},
	})

	var eventTypes []StreamEventType
	for ev := range es.Events() {
		eventTypes = append(eventTypes, ev.Type)
	}
	msg := es.Result()

	if !payloadHookCalled {
		t.Fatal("expected OnPayload callback to be called")
	}
	if msg.StopReason != StopReasonToolUse {
		t.Fatalf("expected StopReasonToolUse, got %q (err=%q)", msg.StopReason, msg.ErrorMessage)
	}
	if len(msg.Content) != 3 {
		t.Fatalf("expected 3 content blocks, got %d: %+v", len(msg.Content), msg.Content)
	}
	if msg.Content[0].Thinking != "Let me think" || msg.Content[0].ThinkingSignature != "sig_abc" {
		t.Fatalf("unexpected thinking block: %+v", msg.Content[0])
	}
	if msg.Content[1].Text != "Hello world" {
		t.Fatalf("unexpected text block: %+v", msg.Content[1])
	}
	if msg.Content[2].Name != "read" || msg.Content[2].Arguments["path"] != "main.go" {
		t.Fatalf("unexpected toolCall block: %+v", msg.Content[2])
	}
	if msg.Usage.Input != 100 || msg.Usage.Output != 42 || msg.Usage.CacheRead != 500 || msg.Usage.CacheWrite != 200 || msg.Usage.CacheWrite1h != 50 {
		t.Fatalf("unexpected usage: %+v", msg.Usage)
	}

	mu.Lock()
	defer mu.Unlock()
	if gotPath != "/v1/messages" {
		t.Fatalf("expected /v1/messages, got %q", gotPath)
	}
	if gotHeaders.Get("x-api-key") != "sk-ds-secret" {
		t.Fatalf("missing x-api-key header: %v", gotHeaders)
	}
	if gotHeaders.Get("anthropic-version") != "2023-06-01" {
		t.Fatalf("missing anthropic-version header: %v", gotHeaders)
	}
	if _, hasTemp := gotPayload["temperature"]; hasTemp {
		t.Fatal("temperature MUST be omitted when thinking is enabled")
	}
	thinkingObj, _ := gotPayload["thinking"].(map[string]any)
	outCfg, _ := gotPayload["output_config"].(map[string]any)
	if thinkingObj["type"] != "enabled" || outCfg["effort"] != "max" {
		t.Fatalf("unexpected DeepSeek thinking config: thinking=%v output_config=%v", thinkingObj, outCfg)
	}

	// Verify deterministic tool sorting + cache_control on last tool & system
	tools, _ := gotPayload["tools"].([]any)
	if len(tools) != 2 {
		t.Fatalf("expected 2 tools, got %v", tools)
	}
	t0 := tools[0].(map[string]any)
	t1 := tools[1].(map[string]any)
	if t0["name"] != "read" || t1["name"] != "write" {
		t.Fatalf("expected sorted tools [read, write], got [%v, %v]", t0["name"], t1["name"])
	}
	if _, ok := t1["cache_control"]; !ok {
		t.Fatal("expected cache_control on last tool")
	}
	sysBlocks := gotPayload["system"].([]any)
	if _, ok := sysBlocks[0].(map[string]any)["cache_control"]; !ok {
		t.Fatal("expected cache_control on system block")
	}

	// Verify thinking + signature replay on prior assistant turn
	wireMsgs := gotPayload["messages"].([]any)
	asstMsg := wireMsgs[1].(map[string]any)
	asstBlocks := asstMsg["content"].([]any)
	firstBlock := asstBlocks[0].(map[string]any)
	if firstBlock["type"] != "thinking" || firstBlock["thinking"] != "prior thought" || firstBlock["signature"] != "prior_sig" {
		t.Fatalf("expected replayed thinking+signature, got %v", firstBlock)
	}
	if len(eventTypes) < 8 {
		t.Fatalf("expected rich stream lifecycle events, got %v", eventTypes)
	}
}

func TestAnthropicRetryNoRetryOn401And402AndMidStreamRetry(t *testing.T) {
	// 1. Retry on 429 -> 503 -> mid-stream truncation -> 200 success
	var attempts atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := attempts.Add(1)
		switch n {
		case 1:
			w.Header().Set("Retry-After", "0.01")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"error":{"type":"rate_limit_error","message":"slow down"}}`))
		case 2:
			w.Header().Set("Retry-After", "0.01")
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = w.Write([]byte(`{"error":{"type":"overloaded_error","message":"overloaded"}}`))
		case 3:
			// Truncated SSE stream (message_start without message_stop)
			w.Header().Set("Content-Type", "text/event-stream")
			_, _ = w.Write([]byte("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\n"))
		default:
			w.Header().Set("Content-Type", "text/event-stream")
			_, _ = w.Write([]byte(
				"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\n" +
					"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n" +
					"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"recovered\"}}\n\n" +
					"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n" +
					"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n" +
					"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
			))
		}
	}))
	defer srv.Close()

	model := DefaultDeepSeekAnthropicModel()
	model.BaseURL = srv.URL

	var attemptCalls []int
	var retryWaits []int
	msg := NewAnthropicProvider(srv.Client()).Stream(context.Background(), model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{
		APIKey:     "sk-test",
		MaxRetries: 4,
		OnAttemptStart: func(attempt int) {
			attemptCalls = append(attemptCalls, attempt)
		},
		OnRetryWait: func(attempt int, status int, delayMs int64, errMsg string) {
			retryWaits = append(retryWaits, status)
		},
	}).Result()

	if msg.StopReason != StopReasonStop || msg.PlainText() != "recovered" {
		t.Fatalf("expected recovered response, got reason=%q text=%q err=%q", msg.StopReason, msg.PlainText(), msg.ErrorMessage)
	}
	if len(attemptCalls) != 4 || len(retryWaits) != 3 {
		t.Fatalf("expected 4 attempts & 3 waits, got attempts=%v waits=%v", attemptCalls, retryWaits)
	}

	// 2. Never retry 401 or 402
	for _, code := range []int{http.StatusUnauthorized, http.StatusPaymentRequired} {
		var hitCount atomic.Int32
		errSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			hitCount.Add(1)
			w.WriteHeader(code)
			_, _ = w.Write([]byte(`{"error":{"message":"auth or balance error"}}`))
		}))
		m := DefaultDeepSeekAnthropicModel()
		m.BaseURL = errSrv.URL
		res := NewAnthropicProvider(errSrv.Client()).Stream(context.Background(), m, Context{
			Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
		}, &StreamOptions{APIKey: "sk-test", MaxRetries: 3}).Result()
		errSrv.Close()

		if res.StopReason != StopReasonError {
			t.Fatalf("status %d: expected StopReasonError, got %q", code, res.StopReason)
		}
		if hitCount.Load() != 1 {
			t.Fatalf("status %d MUST NOT be retried, got %d hits", code, hitCount.Load())
		}
	}
}

func TestAnthropicSSEIdleWatchdog(t *testing.T) {
	unblock := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		flusher, _ := w.(http.Flusher)
		_, _ = w.Write([]byte("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n"))
		if flusher != nil {
			flusher.Flush()
		}
		select {
		case <-unblock:
		case <-r.Context().Done():
		}
	}))
	defer func() {
		close(unblock)
		srv.Close()
	}()

	model := DefaultDeepSeekAnthropicModel()
	model.BaseURL = srv.URL

	res := NewAnthropicProvider(srv.Client()).Stream(context.Background(), model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{
		APIKey:         "sk-test",
		MaxRetries:     -1, // disable retries to fail fast on watchdog
		SSEIdleTimeout: 60, // 60ms watchdog
	}).Result()

	if res.StopReason != StopReasonError || !strings.Contains(strings.ToLower(res.ErrorMessage), "idle timeout") {
		t.Fatalf("expected SSE idle timeout error, got reason=%q err=%q", res.StopReason, res.ErrorMessage)
	}
}

func TestOpenAICompletionsDeepSeekAndStandardOpenAI(t *testing.T) {
	var (
		mu          sync.Mutex
		lastPayload map[string]any
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		lastPayload = nil
		_ = json.NewDecoder(r.Body).Decode(&lastPayload)
		mu.Unlock()

		w.Header().Set("Content-Type", "text/event-stream")
		chunks := []string{
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"reasoning_content":"step 1 "}}]}` + "\n\n",
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"reasoning_content":"step 2"}}]}` + "\n\n",
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"content":"Working..."}}]}` + "\n\n",
			// Two parallel tool calls coalesced by index
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":"read","arguments":"{\"path\":"}},{"index":1,"id":"call_1","type":"function","function":{"name":"ls","arguments":"{\"dir\":"}}]}}]}` + "\n\n",
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.go\"}"}},{"index":1,"function":{"arguments":"\".\"}"}}]}}]}` + "\n\n",
			`data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1000,"completion_tokens":50,"prompt_cache_hit_tokens":800}}` + "\n\n",
			"data: [DONE]\n\n",
		}
		for _, c := range chunks {
			_, _ = w.Write([]byte(c))
		}
	}))
	defer srv.Close()

	// 1. DeepSeek Completions
	dsModel := DeepSeekCompletionsModel("deepseek-reasoner")
	dsModel.BaseURL = srv.URL

	res := NewOpenAICompletionsProvider(srv.Client()).Stream(context.Background(), dsModel, Context{
		SystemPrompt: "Be concise.",
		Tools:        []Tool{{Name: "read"}, {Name: "ls"}},
		Messages: []Message{
			{Role: "user", Content: []ContentBlock{TextBlock("check")}},
			{
				Role:       "assistant",
				API:        dsModel.API,
				Provider:   dsModel.Provider,
				Model:      dsModel.ID,
				StopReason: StopReasonToolUse,
				Content: []ContentBlock{
					ThinkingBlock("previous reasoning"),
					ToolCallBlock("c_prev", "ls", map[string]any{}),
				},
			},
			{Role: "toolResult", ToolCallID: "c_prev", ToolName: "ls", Content: []ContentBlock{TextBlock("a.go")}},
		},
	}, &StreamOptions{
		APIKey:    "sk-ds",
		Reasoning: ThinkingHigh,
	}).Result()

	if res.StopReason != StopReasonToolUse {
		t.Fatalf("expected toolUse, got %q (err=%q)", res.StopReason, res.ErrorMessage)
	}
	if len(res.Content) != 4 {
		t.Fatalf("expected thinking + text + 2 toolCalls, got %d: %+v", len(res.Content), res.Content)
	}
	if res.Content[0].Thinking != "step 1 step 2" {
		t.Fatalf("unexpected thinking: %+v", res.Content[0])
	}
	if res.Content[1].Text != "Working..." {
		t.Fatalf("unexpected text: %+v", res.Content[1])
	}
	if res.Content[2].Name != "read" || res.Content[2].Arguments["path"] != "a.go" {
		t.Fatalf("unexpected toolCall 0: %+v", res.Content[2])
	}
	if res.Content[3].Name != "ls" || res.Content[3].Arguments["dir"] != "." {
		t.Fatalf("unexpected toolCall 1: %+v", res.Content[3])
	}
	if res.Usage.CacheRead != 800 || res.Usage.Input != 200 || res.Usage.Output != 50 {
		t.Fatalf("unexpected DeepSeek usage: %+v", res.Usage)
	}

	mu.Lock()
	if _, hasMaxTok := lastPayload["max_tokens"]; !hasMaxTok {
		t.Fatalf("expected DeepSeek to use max_tokens, payload=%v", lastPayload)
	}
	dsMsgs := lastPayload["messages"].([]any)
	if dsMsgs[0].(map[string]any)["role"] != "system" {
		t.Fatalf("expected DeepSeek system role, got %v", dsMsgs[0])
	}
	if dsMsgs[2].(map[string]any)["reasoning_content"] != "previous reasoning" {
		t.Fatalf("expected DeepSeek reasoning_content replay, got %v", dsMsgs[2])
	}
	mu.Unlock()

	// 2. Standard OpenAI reasoning model (o3-mini): developer role, max_completion_tokens, prompt_cache_key
	oaiModel := OpenAIModel("o3-mini")
	oaiModel.BaseURL = srv.URL
	_ = NewOpenAICompletionsProvider(srv.Client()).Stream(context.Background(), oaiModel, Context{
		SystemPrompt: "System instructions",
		Messages:     []Message{{Role: "user", Content: []ContentBlock{TextBlock("solve")}}},
	}, &StreamOptions{
		APIKey:    "sk-oai",
		SessionID: "sess-123",
		Reasoning: ThinkingMedium,
	}).Result()

	mu.Lock()
	defer mu.Unlock()
	if _, ok := lastPayload["max_completion_tokens"]; !ok {
		t.Fatalf("expected OpenAI to use max_completion_tokens, payload=%v", lastPayload)
	}
	if lastPayload["prompt_cache_key"] != "sess-123" {
		t.Fatalf("expected prompt_cache_key=sess-123, got %v", lastPayload["prompt_cache_key"])
	}
	if lastPayload["reasoning_effort"] != "medium" {
		t.Fatalf("expected reasoning_effort=medium, got %v", lastPayload["reasoning_effort"])
	}
	oaiMsgs := lastPayload["messages"].([]any)
	if oaiMsgs[0].(map[string]any)["role"] != "developer" {
		t.Fatalf("expected OpenAI reasoning model to use developer role, got %v", oaiMsgs[0])
	}
}

func TestOpenAIResponsesProvider(t *testing.T) {
	var (
		mu         sync.Mutex
		gotPath    string
		gotPayload map[string]any
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		gotPath = r.URL.Path
		_ = json.NewDecoder(r.Body).Decode(&gotPayload)
		mu.Unlock()

		w.Header().Set("Content-Type", "text/event-stream")
		events := []string{
			`data: {"type":"response.created","response":{"id":"resp_1","model":"gpt-4o"}}` + "\n\n",
			`data: {"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}` + "\n\n",
			`data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","delta":"analyzing"}` + "\n\n",
			`data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_123"}}` + "\n\n",
			`data: {"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message"}}` + "\n\n",
			`data: {"type":"response.output_text.delta","output_index":1,"item_id":"msg_1","delta":"Answer: 42"}` + "\n\n",
			`data: {"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message"}}` + "\n\n",
			`data: {"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_9","name":"calc"}}` + "\n\n",
			`data: {"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc_1","delta":"{\"x\":42}"}` + "\n\n",
			`data: {"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_9","name":"calc","arguments":"{\"x\":42}"}}` + "\n\n",
			`data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":500,"output_tokens":30,"input_tokens_details":{"cached_tokens":200}}}}` + "\n\n",
		}
		for _, ev := range events {
			_, _ = w.Write([]byte(ev))
		}
	}))
	defer srv.Close()

	model := OpenAIResponsesModel("o3-mini")
	model.BaseURL = srv.URL

	res := NewOpenAIResponsesProvider(srv.Client()).Stream(context.Background(), model, Context{
		SystemPrompt: "Be exact.",
		Tools:        []Tool{{Name: "calc", Description: "Calculator"}},
		Messages: []Message{
			{Role: "user", Content: []ContentBlock{TextBlock("compute")}},
		},
	}, &StreamOptions{
		APIKey:    "sk-oai",
		Reasoning: ThinkingHigh,
		SessionID: "resp-session",
	}).Result()

	if res.StopReason != StopReasonToolUse {
		t.Fatalf("expected StopReasonToolUse, got %q (err=%q)", res.StopReason, res.ErrorMessage)
	}
	if len(res.Content) != 3 {
		t.Fatalf("expected 3 blocks (thinking, text, toolCall), got %d: %+v", len(res.Content), res.Content)
	}
	if res.Content[0].Thinking != "analyzing" || !strings.Contains(res.Content[0].ThinkingSignature, "enc_123") {
		t.Fatalf("unexpected reasoning block: %+v", res.Content[0])
	}
	if res.Content[1].Text != "Answer: 42" {
		t.Fatalf("unexpected text block: %+v", res.Content[1])
	}
	if res.Content[2].Name != "calc" || res.Content[2].ID != "call_9|fc_1" || res.Content[2].Arguments["x"] != float64(42) {
		t.Fatalf("unexpected toolCall block: %+v", res.Content[2])
	}
	if res.Usage.Input != 300 || res.Usage.CacheRead != 200 || res.Usage.Output != 30 {
		t.Fatalf("unexpected usage: %+v", res.Usage)
	}

	mu.Lock()
	defer mu.Unlock()
	if gotPath != "/responses" {
		t.Fatalf("expected /responses, got %q", gotPath)
	}
	if gotPayload["instructions"] != "Be exact." {
		t.Fatalf("expected instructions field, got %v", gotPayload["instructions"])
	}
	if _, ok := gotPayload["reasoning"]; !ok {
		t.Fatalf("expected reasoning field, got %v", gotPayload)
	}
}

func TestRegistryAndFauxProvider(t *testing.T) {
	// Built-in providers are registered in init()
	for _, api := range []string{APIAnthropicMessages, APIOpenAICompletions, APIOpenAIResponses} {
		if _, ok := GetProvider(api); !ok {
			t.Fatalf("expected built-in provider %q to be registered", api)
		}
	}

	faux := NewFauxProvider().Register()
	defer faux.Unregister()

	faux.QueueText("hello from faux").
		QueueToolCalls(ToolCallBlock("tc_1", "read", map[string]any{"path": "README.md"})).
		QueueFunc(func(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) (Message, error) {
			return Message{
				Role:       "assistant",
				StopReason: StopReasonStop,
				Content:    []ContentBlock{TextBlock(fmt.Sprintf("saw %d msgs", len(llmCtx.Messages)))},
			}, nil
		})

	model := faux.Model()

	// Call 1 via Complete
	m1, err := Complete(context.Background(), model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, nil)
	if err != nil || m1.PlainText() != "hello from faux" {
		t.Fatalf("call 1 failed: msg=%+v err=%v", m1, err)
	}

	// Call 2 via Stream (tool calls)
	es := Stream(context.Background(), model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("read")}}},
	}, nil)
	var sawToolEnd bool
	for ev := range es.Events() {
		if ev.Type == EventToolCallEnd && ev.ToolCall != nil && ev.ToolCall.Name == "read" {
			sawToolEnd = true
		}
	}
	m2 := es.Result()
	if !sawToolEnd || m2.StopReason != StopReasonToolUse {
		t.Fatalf("call 2 unexpected: sawToolEnd=%v msg=%+v", sawToolEnd, m2)
	}

	// Call 3 via QueueFunc
	m3, err := Complete(context.Background(), model, Context{
		Messages: []Message{
			{Role: "user", Content: []ContentBlock{TextBlock("1")}},
			{Role: "user", Content: []ContentBlock{TextBlock("2")}},
		},
	}, nil)
	if err != nil || m3.PlainText() != "saw 2 msgs" {
		t.Fatalf("call 3 failed: msg=%+v err=%v", m3, err)
	}

	if reqs := faux.Requests(); len(reqs) != 3 {
		t.Fatalf("expected 3 recorded requests, got %d", len(reqs))
	}

	// Unregistered API returns error cleanly
	badModel := Model{ID: "x", API: "does-not-exist"}
	_, err = Complete(context.Background(), badModel, Context{}, nil)
	if err == nil {
		t.Fatal("expected error for unregistered API")
	}

	// Cancelled context returns aborted
	cancelCtx, cancel := context.WithCancel(context.Background())
	cancel()
	faux.QueueText("never reached")
	m4, err := Complete(cancelCtx, model, Context{}, nil)
	if err == nil || m4.StopReason != StopReasonAborted {
		t.Fatalf("expected aborted on cancelled ctx, got reason=%q err=%v", m4.StopReason, err)
	}
}

func TestOpenRouterCostAndRetry(t *testing.T) {
	var hits atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if hits.Add(1) == 1 {
			w.Header().Set("Retry-After", "0.01")
			w.WriteHeader(http.StatusBadGateway)
			_, _ = w.Write([]byte("bad gateway"))
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		_, _ = w.Write([]byte(
			`data: {"id":"or1","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":10,"cost":0.0042}}` + "\n\n" +
				"data: [DONE]\n\n",
		))
	}))
	defer srv.Close()

	model := Model{
		ID:       "anthropic/claude-sonnet-4.6",
		API:      APIOpenAICompletions,
		Provider: "openrouter",
		BaseURL:  srv.URL,
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	res := NewOpenAICompletionsProvider(srv.Client()).Stream(ctx, model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{APIKey: "sk-or", MaxRetries: 2}).Result()

	if res.StopReason != StopReasonStop || res.PlainText() != "ok" {
		t.Fatalf("unexpected openrouter result: %+v", res)
	}
	if res.Usage.Cost.TotalFromProvider == nil || !*res.Usage.Cost.TotalFromProvider || !almostEqual(res.Usage.Cost.Total, 0.0042, 1e-9) {
		t.Fatalf("expected provider-reported cost 0.0042, got %+v", res.Usage.Cost)
	}
	if hits.Load() != 2 {
		t.Fatalf("expected 2 attempts (1 retry), got %d", hits.Load())
	}
}

func TestAnthropicCacheNoneAdaptiveBudgetAndToolResultMerge(t *testing.T) {
	// 1. CacheRetentionNone omits all cache_control breakpoints, and consecutive toolResults merge into one user message.
	ds := DefaultDeepSeekAnthropicModel()
	temp := 0.5
	payloadNone := buildAnthropicPayload(ds, Context{
		SystemPrompt: "sys",
		Tools:        []Tool{{Name: "read"}},
		Messages: []Message{
			{Role: "user", Content: []ContentBlock{TextBlock("go")}},
			{
				Role:       "assistant",
				API:        ds.API,
				Provider:   ds.Provider,
				Model:      ds.ID,
				StopReason: StopReasonToolUse,
				Content: []ContentBlock{
					ToolCallBlock("c1", "read", map[string]any{"p": "a"}),
					ToolCallBlock("c2", "read", map[string]any{"p": "b"}),
				},
			},
			{Role: "toolResult", ToolCallID: "c1", ToolName: "read", Content: []ContentBlock{TextBlock("res1")}},
			{Role: "toolResult", ToolCallID: "c2", ToolName: "read", Content: []ContentBlock{TextBlock("res2")}},
		},
	}, &StreamOptions{
		Reasoning:      ThinkingOff,
		Temperature:    &temp,
		CacheRetention: CacheRetentionNone,
	})

	rawNone, _ := json.Marshal(payloadNone)
	if strings.Contains(string(rawNone), "cache_control") {
		t.Fatalf("CacheRetentionNone must emit zero cache_control keys: %s", rawNone)
	}
	if payloadNone["temperature"] != 0.5 {
		t.Fatalf("expected temperature=0.5 when ThinkingOff on deepseek-flash, got %v", payloadNone["temperature"])
	}
	if th, ok := payloadNone["thinking"].(map[string]any); !ok || th["type"] != "disabled" {
		t.Fatalf("expected thinking disabled, got %v", payloadNone["thinking"])
	}
	msgs := payloadNone["messages"].([]map[string]any)
	// user, assistant, merged user(2 tool_result blocks)
	if len(msgs) != 3 {
		t.Fatalf("expected 3 messages with merged tool_results, got %d: %+v", len(msgs), msgs)
	}
	trBlocks := msgs[2]["content"].([]map[string]any)
	if len(trBlocks) != 2 || trBlocks[0]["type"] != "tool_result" || trBlocks[1]["type"] != "tool_result" {
		t.Fatalf("expected 2 merged tool_result blocks, got %+v", trBlocks)
	}

	// 2. Standard Anthropic claude-sonnet-4-6 (budget_tokens + 1h ttl on CacheRetentionLong)
	sonnet := AnthropicModel("claude-sonnet-4-6")
	payloadSonnet := buildAnthropicPayload(sonnet, Context{
		SystemPrompt: "sys",
		Messages:     []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{
		Reasoning:      ThinkingMedium,
		Temperature:    &temp,
		CacheRetention: CacheRetentionLong,
	})
	if _, hasTemp := payloadSonnet["temperature"]; hasTemp {
		t.Fatal("temperature must be omitted on claude-sonnet-4-6 when thinking enabled")
	}
	thSonnet := payloadSonnet["thinking"].(map[string]any)
	if thSonnet["type"] != "enabled" || thSonnet["budget_tokens"] != uint64(8192) {
		t.Fatalf("unexpected sonnet thinking config: %+v", thSonnet)
	}
	sysBlocks := payloadSonnet["system"].([]map[string]any)
	cc := sysBlocks[0]["cache_control"].(map[string]any)
	if cc["type"] != "ephemeral" || cc["ttl"] != "1h" {
		t.Fatalf("expected 1h ephemeral cache_control, got %+v", cc)
	}

	// 3. Standard Anthropic claude-opus-4-7 (adaptive thinking)
	opus47 := AnthropicModel("claude-opus-4-7")
	payloadOpus := buildAnthropicPayload(opus47, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{Reasoning: ThinkingHigh})
	thOpus := payloadOpus["thinking"].(map[string]any)
	outOpus := payloadOpus["output_config"].(map[string]any)
	if thOpus["type"] != "adaptive" || outOpus["effort"] != "high" {
		t.Fatalf("unexpected opus-4-7 adaptive config: thinking=%v output_config=%v", thOpus, outOpus)
	}
}

func TestAnthropicRetryAfterMsAndContextCancel(t *testing.T) {
	var hits atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if hits.Add(1) == 1 {
			w.Header().Set("Retry-After-Ms", "20")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"error":{"message":"retry quickly"}}`))
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		_, _ = w.Write([]byte(
			"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n" +
				"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n" +
				"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"fast\"}}\n\n" +
				"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n" +
				"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n" +
				"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
		))
	}))
	defer srv.Close()

	model := DefaultDeepSeekAnthropicModel()
	model.BaseURL = srv.URL

	var observedDelay int64 = -1
	start := time.Now()
	res := NewAnthropicProvider(srv.Client()).Stream(context.Background(), model, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{
		APIKey:     "sk-test",
		MaxRetries: 2,
		OnRetryWait: func(attempt int, status int, delayMs int64, errMsg string) {
			observedDelay = delayMs
		},
	}).Result()

	if res.StopReason != StopReasonStop || res.PlainText() != "fast" {
		t.Fatalf("unexpected result: %+v", res)
	}
	if observedDelay != 20 || time.Since(start) > 2*time.Second {
		t.Fatalf("Retry-After-Ms should delay ~20ms (not 20s), observedDelay=%dms elapsed=%v", observedDelay, time.Since(start))
	}

	// Context cancellation mid-stream
	blockCh := make(chan struct{})
	cancelSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		flusher, _ := w.(http.Flusher)
		_, _ = w.Write([]byte("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n"))
		if flusher != nil {
			flusher.Flush()
		}
		select {
		case <-blockCh:
		case <-r.Context().Done():
		}
	}))
	defer func() {
		close(blockCh)
		cancelSrv.Close()
	}()

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Millisecond)
	defer cancel()
	m2 := DefaultDeepSeekAnthropicModel()
	m2.BaseURL = cancelSrv.URL
	aborted := NewAnthropicProvider(cancelSrv.Client()).Stream(ctx, m2, Context{
		Messages: []Message{{Role: "user", Content: []ContentBlock{TextBlock("hi")}}},
	}, &StreamOptions{APIKey: "sk-test", MaxRetries: 2}).Result()

	if aborted.StopReason != StopReasonAborted {
		t.Fatalf("expected StopReasonAborted on ctx cancel, got %q (err=%q)", aborted.StopReason, aborted.ErrorMessage)
	}
}

