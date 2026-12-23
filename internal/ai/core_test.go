package ai

import (
	"errors"
	"io"
	"math"
	"net/http"
	"strings"
	"testing"
	"time"
)

func almostEqual(a, b, tol float64) bool {
	return math.Abs(a-b) <= tol
}

func TestModelsAndPresets(t *testing.T) {
	ds := DefaultDeepSeekAnthropicModel()
	if ds.ID != DeepSeekAnthropicDefaultModel {
		t.Fatalf("expected %q, got %q", DeepSeekAnthropicDefaultModel, ds.ID)
	}
	if ds.API != APIAnthropicMessages || ds.Provider != ProviderDeepSeek {
		t.Fatalf("unexpected api/provider: %s / %s", ds.API, ds.Provider)
	}
	if ds.ContextWindow != 400_000 || ds.MaxTokens != 128_000 || !ds.Reasoning {
		t.Fatalf("expected 400K/128K/reasoning=true, got %d/%d/%v", ds.ContextWindow, ds.MaxTokens, ds.Reasoning)
	}

	dsReasoner := DeepSeekAnthropicModel("deepseek-reasoner")
	if dsReasoner.ContextWindow != 400_000 || dsReasoner.MaxTokens != 128_000 || !dsReasoner.Reasoning {
		t.Fatalf("unexpected reasoner limits: %+v", dsReasoner)
	}
	dsChat := DeepSeekAnthropicModel("deepseek-chat")
	if dsChat.ContextWindow != 400_000 || dsChat.MaxTokens != 128_000 || !dsChat.Reasoning {
		t.Fatalf("unexpected chat limits: %+v", dsChat)
	}

	dsResp := DeepSeekResponsesModel()
	if dsResp.API != APIOpenAIResponses || dsResp.Provider != ProviderDeepSeek || !dsResp.Reasoning {
		t.Fatalf("unexpected DeepSeekResponsesModel: %+v", dsResp)
	}

	oai := OpenAIModel("o3-mini")
	if oai.API != APIOpenAICompletions || oai.Provider != ProviderOpenAI || !oai.Reasoning {
		t.Fatalf("unexpected o3-mini preset: %+v", oai)
	}
	anth := AnthropicModel("claude-sonnet-4-6")
	if anth.API != APIAnthropicMessages || anth.Provider != ProviderAnthropic || !anth.Reasoning {
		t.Fatalf("unexpected claude preset: %+v", anth)
	}

	if _, ok := FindModel(ProviderAnthropic, "claude-opus-4-7"); !ok {
		t.Fatal("expected FindModel to locate claude-opus-4-7")
	}
}

func TestGetEnvAPIKey(t *testing.T) {
	t.Setenv("DEEPSEEK_API_KEY", "sk-ds-test")
	t.Setenv("OPENAI_API_KEY", "sk-oai-test")
	t.Setenv("ANTHROPIC_OAUTH_TOKEN", "")
	t.Setenv("ANTHROPIC_API_KEY", "sk-ant-test")
	t.Setenv("ANTHROPIC_AUTH_TOKEN", "sk-ant-fallback")

	if got := GetEnvAPIKey("deepseek"); got != "sk-ds-test" {
		t.Fatalf("expected sk-ds-test, got %q", got)
	}
	if got := GetEnvAPIKey("OPENAI"); got != "sk-oai-test" {
		t.Fatalf("expected sk-oai-test, got %q", got)
	}
	if got := GetEnvAPIKey("anthropic"); got != "sk-ant-test" {
		t.Fatalf("expected sk-ant-test, got %q", got)
	}
	if got := GetEnvAPIKey("unknown-provider"); got != "" {
		t.Fatalf("expected empty for unknown provider, got %q", got)
	}
}

func TestCalculateCostTiersAnd1hCacheWrite(t *testing.T) {
	model := Model{
		ID: "tiered-claude",
		Cost: ModelCost{
			Input:        3.0,
			Output:       15.0,
			CacheRead:    0.30,
			CacheWrite:   3.75,
			CacheWrite1h: 6.0,
			Tiers: []ModelCostTier{
				{
					MinPromptTokens: 200_000,
					Input:           6.0,
					Output:          22.5,
					CacheRead:       0.60,
					CacheWrite:      7.50,
					CacheWrite1h:    12.0,
				},
			},
		},
	}

	// Below tier threshold (100K prompt tokens), mix of 5m and 1h cache writes
	u1 := &Usage{
		Input:        50_000,
		Output:       10_000,
		CacheRead:    30_000,
		CacheWrite:   20_000,
		CacheWrite1h: 5_000,
	}
	c1 := CalculateCost(model, u1)
	// input: 0.05 * 3 = 0.15
	// output: 0.01 * 15 = 0.15
	// cacheRead: 0.03 * 0.30 = 0.009
	// cacheWrite: (15_000 * 3.75 + 5_000 * 6.0) / 1e6 = (56250 + 30000)/1e6 = 0.08625
	if !almostEqual(c1.Input, 0.15, 1e-9) ||
		!almostEqual(c1.Output, 0.15, 1e-9) ||
		!almostEqual(c1.CacheRead, 0.009, 1e-9) ||
		!almostEqual(c1.CacheWrite, 0.08625, 1e-9) ||
		!almostEqual(c1.Total, 0.39525, 1e-9) {
		t.Fatalf("unexpected base tier cost: %+v", c1)
	}

	// Above tier threshold (250K prompt tokens)
	u2 := &Usage{
		Input:        100_000,
		Output:       20_000,
		CacheRead:    100_000,
		CacheWrite:   50_000,
		CacheWrite1h: 10_000,
	}
	c2 := CalculateCost(model, u2)
	// input: 0.1 * 6 = 0.60
	// output: 0.02 * 22.5 = 0.45
	// cacheRead: 0.1 * 0.60 = 0.06
	// cacheWrite: (40_000 * 7.5 + 10_000 * 12.0) / 1e6 = 0.42
	if !almostEqual(c2.Input, 0.60, 1e-9) ||
		!almostEqual(c2.Output, 0.45, 1e-9) ||
		!almostEqual(c2.CacheRead, 0.06, 1e-9) ||
		!almostEqual(c2.CacheWrite, 0.42, 1e-9) ||
		!almostEqual(c2.Total, 1.53, 1e-9) {
		t.Fatalf("unexpected high tier cost: %+v", c2)
	}

	// Fallback 1h rate = 2 * input rate when CacheWrite1h == 0
	fallbackModel := Model{Cost: ModelCost{Input: 4.0, CacheWrite: 5.0}}
	u3 := &Usage{CacheWrite: 1_000_000, CacheWrite1h: 1_000_000}
	c3 := CalculateCost(fallbackModel, u3)
	if !almostEqual(c3.CacheWrite, 8.0, 1e-9) {
		t.Fatalf("expected 2x input fallback (8.0), got %f", c3.CacheWrite)
	}
}

type chunkedReader struct {
	data      []byte
	chunkSize int
	pos       int
}

func (c *chunkedReader) Read(p []byte) (int, error) {
	if c.pos >= len(c.data) {
		return 0, io.EOF
	}
	end := min(c.pos+c.chunkSize, len(c.data))
	n := copy(p, c.data[c.pos:end])
	c.pos += n
	return n, nil
}

func TestParseSSEChunkingAndCRLF(t *testing.T) {
	longPayload := strings.Repeat("你", 40_000) // > 120KB UTF-8, exceeds bufio.Scanner 64KB limit
	raw := "\xef\xbb\xbf: keepalive comment\r\n" +
		"event: message_start\r\n" +
		"data: {\"a\":1}\r\n" +
		"\r\n" +
		"event: multi\n" +
		"data: line1\n" +
		"data: line2\n" +
		"\n" +
		"data: " + longPayload + "\r" +
		"\r" +
		"event: tail\r\n" +
		"data: final-no-newline"

	for _, chunkSize := range []int{1, 2, 3, 7, 64, 4096} {
		var events [][2]string
		err := ParseSSE(&chunkedReader{data: []byte(raw), chunkSize: chunkSize}, func(ev, data string) error {
			events = append(events, [2]string{ev, data})
			return nil
		})
		if err != nil {
			t.Fatalf("chunkSize=%d unexpected err: %v", chunkSize, err)
		}
		if len(events) != 4 {
			t.Fatalf("chunkSize=%d expected 4 events, got %d: %+v", chunkSize, len(events), events)
		}
		if events[0] != [2]string{"message_start", `{"a":1}`} {
			t.Fatalf("chunkSize=%d ev0 mismatch: %+v", chunkSize, events[0])
		}
		if events[1] != [2]string{"multi", "line1\nline2"} {
			t.Fatalf("chunkSize=%d ev1 mismatch: %+v", chunkSize, events[1])
		}
		if events[2][0] != "" || events[2][1] != longPayload {
			t.Fatalf("chunkSize=%d ev2 long payload mismatch (len=%d)", chunkSize, len(events[2][1]))
		}
		if events[3] != [2]string{"tail", "final-no-newline"} {
			t.Fatalf("chunkSize=%d ev3 mismatch: %+v", chunkSize, events[3])
		}
	}

	// Callback error stops parsing immediately
	sentinel := errors.New("stop now")
	count := 0
	err := ParseSSE(strings.NewReader("data: one\n\ndata: two\n\n"), func(ev, data string) error {
		count++
		return sentinel
	})
	if !errors.Is(err, sentinel) || count != 1 {
		t.Fatalf("expected sentinel after 1 event, got err=%v count=%d", err, count)
	}
}

func TestStreamingJSONAndToolCallArgs(t *testing.T) {
	cases := []struct {
		name   string
		raw    string
		expect map[string]any
	}{
		{"empty", "", map[string]any{}},
		{"complete", `{"path":"a.go","line":42}`, map[string]any{"path": "a.go", "line": float64(42)}},
		{"unclosed string", `{"path":"src/main`, map[string]any{"path": "src/main"}},
		{"partial escape trailing slash", `{"cmd":"echo hello\`, map[string]any{"cmd": "echo hello"}},
		{"partial unicode escape", `{"text":"hi \u00`, map[string]any{"text": "hi "}},
		{"valid surrogate pair", `{"emoji":"\uD83D\uDE00"}`, map[string]any{"emoji": "😀"}},
		{"partial high surrogate at EOF", `{"emoji":"\uD83D`, map[string]any{"emoji": ""}},
		{"unpaired low surrogate", `{"bad":"\uDC00ok"}`, map[string]any{"bad": "\uFFFDok"}},
		{"nested partial", `{"edits":[{"oldText":"a","newText":"b"},{"oldText":"c`, map[string]any{}},
		{"partial number exp", `{"n":1.5e+`, map[string]any{"n": float64(1.5)}},
		{"partial bool", `{"ok":tru`, map[string]any{"ok": true}},
		{"raw newline in string", "{\"text\":\"a\nb\"}", map[string]any{"text": "a\nb"}},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := ParseStreamingJSON(tc.raw)
			if got == nil {
				t.Fatal("ParseStreamingJSON must never return nil")
			}
			for k, wantV := range tc.expect {
				if got[k] != wantV {
					t.Fatalf("key %q: want %#v, got %#v (full=%#v)", k, wantV, got[k], got)
				}
			}
		})
	}

	// Verify nested partial actually captured first element and second partial element
	nested := ParseStreamingJSON(`{"edits":[{"oldText":"a","newText":"b"},{"oldText":"c`)
	edits, ok := nested["edits"].([]any)
	if !ok || len(edits) != 2 {
		t.Fatalf("expected 2 edits in partial nested object, got %#v", nested)
	}

	// Prefix-by-prefix stress test: must never panic at any truncation point
	full := `{"path":"C:\\Users\\test\\file.txt","content":"line1\nline2 😀 \uD83D\uDE80","nums":[1,2.5,-3e2,true,false,null]}`
	for i := 0; i <= len(full); i++ {
		res := ParseStreamingJSON(full[:i])
		if res == nil {
			t.Fatalf("nil at prefix %d", i)
		}
	}

	// Strict final parser
	if m, err := ParseToolCallArguments(""); err != nil || len(m) != 0 {
		t.Fatalf("empty args should succeed with empty map, got %v, %v", m, err)
	}
	if m, err := ParseToolCallArguments("{\"msg\":\"hello\nworld\"}"); err != nil || m["msg"] != "hello\nworld" {
		t.Fatalf("repaired control char should succeed, got %v, %v", m, err)
	}
	if _, err := ParseToolCallArguments(`[1,2,3]`); err == nil {
		t.Fatal("expected error for JSON array top-level tool arguments")
	}
	if _, err := ParseToolCallArguments(`{"broken":`); err == nil {
		t.Fatal("expected error for truncated JSON in strict parser")
	}
}

func TestRetryAndOverflowHelpers(t *testing.T) {
	// Status classification
	for _, s := range []int{408, 409, 429, 500, 502, 503, 504, 529} {
		if !IsRetryableStatus(s) {
			t.Fatalf("expected status %d to be retryable", s)
		}
	}
	for _, s := range []int{200, 400, 401, 402, 403, 404, 413, 422} {
		if IsRetryableStatus(s) {
			t.Fatalf("expected status %d NOT to be retryable", s)
		}
	}

	// Error classification
	if !IsRetryableError(io.ErrUnexpectedEOF) {
		t.Fatal("ErrUnexpectedEOF should be retryable")
	}
	if !IsRetryableError(errors.New("SSE stream idle timeout")) {
		t.Fatal("SSE idle timeout should be retryable")
	}
	if !IsRetryableError(errors.New("Anthropic stream ended before message_stop")) {
		t.Fatal("mid-stream truncation should be retryable")
	}
	if IsRetryableError(errors.New("402 Insufficient Balance")) {
		t.Fatal("insufficient balance must NOT be retryable")
	}
	if IsRetryableError(errors.New("invalid_api_key")) {
		t.Fatal("invalid_api_key must NOT be retryable")
	}

	// RetryDelay
	if d := RetryDelay(1, "2.5", true); d != 2500*time.Millisecond {
		t.Fatalf("expected 2.5s from Retry-After, got %v", d)
	}
	if d := RetryDelay(1, "120", true); d != 10*time.Second {
		t.Fatalf("expected DeepSeek Retry-After cap at 10s, got %v", d)
	}
	httpDate := time.Now().Add(3 * time.Second).UTC().Format(http.TimeFormat)
	if d := RetryDelay(1, httpDate, false); d < 1*time.Second || d > 5*time.Second {
		t.Fatalf("expected HTTP-date Retry-After ~3s, got %v", d)
	}
	for i := 0; i < 20; i++ {
		d := RetryDelay(1, "", true)
		if d < 450*time.Millisecond || d > 550*time.Millisecond {
			t.Fatalf("DeepSeek attempt 1 out of 500ms±10%% range: %v", d)
		}
	}

	// Overflow detection
	if !IsContextOverflow("prompt is too long: 410000 tokens > 400000 maximum", 400) {
		t.Fatal("expected prompt too long to be detected as overflow")
	}
	if !IsContextOverflow("", 413) {
		t.Fatal("expected HTTP 413 to be detected as overflow")
	}
	if !IsContextOverflow("This model's maximum context length is 128000 tokens", 400) {
		t.Fatal("expected OpenAI maximum context length to be detected as overflow")
	}
	if IsContextOverflow("Rate limit exceeded: too many requests", 429) {
		t.Fatal("rate limit must NOT be classified as context overflow")
	}

	// Token estimation & clamping
	msg := Message{Role: "user", Content: []ContentBlock{TextBlock(strings.Repeat("a", 3500))}}
	if toks := EstimateMessageTokens(msg); toks != 1000 {
		t.Fatalf("expected 1000 tokens, got %d", toks)
	}

	ctxWithUsage := Context{
		SystemPrompt: "system prompt",
		Messages: []Message{
			msg,
			{
				Role:       "assistant",
				Timestamp:  100,
				StopReason: StopReasonStop,
				Usage:      &Usage{Input: 8000, Output: 2000, TotalTokens: 10_000},
				Content:    []ContentBlock{TextBlock("ok")},
			},
			{
				Role:      "user",
				Timestamp: 200,
				Content:   []ContentBlock{TextBlock(strings.Repeat("b", 700))}, // 200 tokens
			},
		},
	}
	if got := EstimateContextTokens(ctxWithUsage); got != 10_200 {
		t.Fatalf("expected 10200 anchored tokens, got %d", got)
	}

	smallModel := Model{ContextWindow: 10_000, MaxTokens: 8_000}
	nearFullCtx := Context{
		Messages: []Message{
			{
				Role:       "assistant",
				Timestamp:  10,
				StopReason: StopReasonStop,
				Usage:      &Usage{TotalTokens: 5_000},
			},
		},
	}
	clamped := ClampMaxTokensToContext(smallModel, nearFullCtx, 8_000)
	// window=10000, input=5000, safety=4096 -> room=904
	if clamped != 904 {
		t.Fatalf("expected clamped max tokens 904, got %d", clamped)
	}
}

func TestTransformMessagesAndSortTools(t *testing.T) {
	target := DefaultDeepSeekAnthropicModel()

	msgs := []Message{
		{
			Role:    "user",
			Content: []ContentBlock{TextBlock(`hello \uD83D bad and \uD83D\uDE00 good and \\uD83D literal`), ImageBlock("AAAA", "image/png")},
		},
		// Cross-model assistant with thinking + orphaned tool call
		{
			Role:       "assistant",
			API:        APIOpenAICompletions,
			Provider:   ProviderOpenAI,
			Model:      "o3-mini",
			StopReason: StopReasonToolUse,
			Content: []ContentBlock{
				{Type: "thinking", Thinking: "foreign thought", ThinkingSignature: "sig-foreign"},
				{Type: "text", Text: "calling tool", TextSignature: "txt-sig"},
				{Type: "toolCall", ID: "call_orphan", Name: "read", Arguments: map[string]any{"p": `a\uDC00b`}, ThoughtSignature: "tsig"},
			},
		},
		// Intervening system message while tool call is orphaned
		{
			Role:    "system",
			Content: []ContentBlock{TextBlock("mid-convo system")},
		},
		// Same-model assistant with valid thinking
		{
			Role:       "assistant",
			API:        target.API,
			Provider:   target.Provider,
			Model:      target.ID,
			StopReason: StopReasonStop,
			Content: []ContentBlock{
				{Type: "thinking", Thinking: "same model thought", ThinkingSignature: "sig-ok"},
				{Type: "thinking", Thinking: "   "}, // empty thinking dropped
				TextBlock("done"),
			},
		},
		// Errored assistant turn (must be dropped)
		{
			Role:         "assistant",
			API:          target.API,
			Provider:     target.Provider,
			Model:        target.ID,
			StopReason:   StopReasonError,
			ErrorMessage: "boom",
			Content:      []ContentBlock{TextBlock("partial")},
		},
		// Aborted assistant turn (must be dropped)
		{
			Role:       "assistant",
			API:        target.API,
			Provider:   target.Provider,
			Model:      target.ID,
			StopReason: StopReasonAborted,
			Content:    []ContentBlock{TextBlock("aborted")},
		},
	}

	out := TransformMessages(msgs, target)

	// Expected sequence:
	// 0: user (sanitized surrogates, image downgraded because DeepSeekAnthropicModel only has ["text"])
	// 1: foreign assistant (thinking stripped, TextSignature stripped, ThoughtSignature stripped, arg surrogate stripped)
	// 2: synthesized orphan toolResult for call_orphan
	// 3: held system message
	// 4: same-model assistant (1 thinking + 1 text; empty thinking dropped)
	// (errored & aborted assistants dropped)
	if len(out) != 5 {
		t.Fatalf("expected 5 transformed messages, got %d: %+v", len(out), out)
	}

	if got := out[0].Content[0].Text; got != `hello  bad and \uD83D\uDE00 good and \\uD83D literal` {
		t.Fatalf("unexpected surrogate sanitization: %q", got)
	}
	if out[0].Content[1].Type != "text" || !strings.Contains(out[0].Content[1].Text, "image omitted") {
		t.Fatalf("expected non-vision image placeholder, got %+v", out[0].Content[1])
	}

	foreignAsst := out[1]
	if len(foreignAsst.Content) != 2 {
		t.Fatalf("expected foreign thinking stripped (2 blocks left), got %+v", foreignAsst.Content)
	}
	if foreignAsst.Content[0].TextSignature != "" {
		t.Fatalf("expected TextSignature stripped, got %q", foreignAsst.Content[0].TextSignature)
	}
	if foreignAsst.Content[1].ThoughtSignature != "" {
		t.Fatalf("expected ThoughtSignature stripped, got %q", foreignAsst.Content[1].ThoughtSignature)
	}
	if foreignAsst.Content[1].Arguments["p"] != "ab" {
		t.Fatalf("expected lone surrogate stripped in tool args, got %#v", foreignAsst.Content[1].Arguments)
	}

	orphanTR := out[2]
	if orphanTR.Role != "toolResult" || orphanTR.ToolCallID != "call_orphan" || !orphanTR.IsError {
		t.Fatalf("expected synthesized error toolResult, got %+v", orphanTR)
	}

	if out[3].Role != "system" {
		t.Fatalf("expected held system message after orphan toolResult, got %+v", out[3])
	}

	sameAsst := out[4]
	if len(sameAsst.Content) != 2 || sameAsst.Content[0].Type != "thinking" || sameAsst.Content[0].ThinkingSignature != "sig-ok" {
		t.Fatalf("expected same-model thinking preserved and empty dropped, got %+v", sameAsst.Content)
	}

	// SortTools deterministic & non-mutating
	origTools := []Tool{
		{Name: "write", Description: "w"},
		{Name: "bash", Description: "b"},
		{Name: "read", Description: "r"},
	}
	sorted := SortTools(origTools)
	if sorted[0].Name != "bash" || sorted[1].Name != "read" || sorted[2].Name != "write" {
		t.Fatalf("unexpected sorted order: %+v", sorted)
	}
	if origTools[0].Name != "write" {
		t.Fatal("SortTools must not mutate input slice")
	}
}
