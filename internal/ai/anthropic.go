package ai

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"
)

const (
	anthropicAPIVersion          = "2023-06-01"
	anthropicMaxCacheBreakpoints = 4
)

// AnthropicProvider implements the Anthropic Messages API (including DeepSeek's
// Anthropic-compatible 400K/128K endpoint).
type AnthropicProvider struct {
	client *http.Client
}

// NewAnthropicProvider creates an AnthropicProvider using the provided HTTP client
// or a default pooled HTTP client when omitted/nil.
func NewAnthropicProvider(client ...*http.Client) *AnthropicProvider {
	var c *http.Client
	if len(client) > 0 && client[0] != nil {
		c = client[0]
	} else {
		c = defaultHTTPClient()
	}
	return &AnthropicProvider{client: c}
}

// API returns the wire API identifier handled by AnthropicProvider.
func (p *AnthropicProvider) API() string {
	return APIAnthropicMessages
}

func isDeepSeekAnthropicModel(model Model) bool {
	if strings.EqualFold(model.Provider, ProviderDeepSeek) {
		return true
	}
	if strings.Contains(strings.ToLower(model.BaseURL), "deepseek") {
		return true
	}
	return strings.HasPrefix(strings.ToLower(model.ID), "deepseek")
}

func isAnthropicOAuthToken(apiKey string) bool {
	return strings.HasPrefix(apiKey, "sk-ant-oat")
}

func isAnthropicAdaptiveModel(model Model) bool {
	id := strings.ToLower(model.ID)
	return strings.Contains(id, "opus-4-7") || strings.Contains(id, "opus-4-8")
}

func anthropicEndpointURL(baseURL string) string {
	base := strings.TrimRight(strings.TrimSpace(baseURL), "/")
	if base == "" {
		base = AnthropicBaseURL
	}
	if strings.HasSuffix(base, "/v1/messages") || strings.HasSuffix(base, "/messages") {
		return base
	}
	if strings.HasSuffix(base, "/v1") {
		return base + "/messages"
	}
	return base + "/v1/messages"
}

func mapDeepSeekAnthropicEffort(level ThinkingLevel) string {
	switch level {
	case ThinkingMinimal, ThinkingLow:
		return "low"
	case ThinkingMax:
		return "max"
	default:
		return "high"
	}
}

func mapAnthropicEffort(level ThinkingLevel) string {
	switch level {
	case ThinkingMinimal, ThinkingLow:
		return "low"
	case ThinkingMedium:
		return "medium"
	case ThinkingMax:
		return "max"
	default:
		return "high"
	}
}

func anthropicThinkingBudget(level ThinkingLevel, maxTokens uint64) uint64 {
	var budget uint64
	switch level {
	case ThinkingMinimal:
		budget = 1024
	case ThinkingLow:
		budget = 2048
	case ThinkingMedium:
		budget = 8192
	default:
		budget = 16384
	}
	if maxTokens > 1024 && budget >= maxTokens {
		budget = maxTokens - 1024
	}
	if budget < 1024 {
		budget = 1024
	}
	return budget
}

func normalizeAnthropicToolID(id string) string {
	var b strings.Builder
	b.Grow(len(id))
	for _, r := range id {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '_' || r == '-' {
			b.WriteRune(r)
		} else {
			b.WriteByte('_')
		}
		if b.Len() >= 64 {
			break
		}
	}
	if b.Len() == 0 {
		return "tool_call"
	}
	return b.String()
}

func buildAnthropicPayload(model Model, llmCtx Context, opts *StreamOptions) map[string]any {
	isDeepSeek := isDeepSeekAnthropicModel(model)
	lowerID := strings.ToLower(model.ID)
	isReasoner := isDeepSeek && (strings.Contains(lowerID, "reasoner") || strings.Contains(lowerID, "r1"))
	isFlash := isDeepSeek && strings.Contains(lowerID, "flash")

	retention := CacheRetentionShort
	if opts != nil && opts.CacheRetention != "" {
		retention = opts.CacheRetention
	}
	var cacheControl map[string]any
	if retention != CacheRetentionNone {
		cacheControl = map[string]any{"type": "ephemeral"}
		if retention == CacheRetentionLong && !isDeepSeek {
			cacheControl["ttl"] = "1h"
		}
	}

	desiredMax := model.MaxTokens
	if opts != nil && opts.MaxTokens != nil && *opts.MaxTokens > 0 {
		desiredMax = *opts.MaxTokens
	}
	if desiredMax == 0 {
		desiredMax = 4096
	}
	maxTokens := ClampMaxTokensToContext(model, llmCtx, desiredMax)

	transformed := TransformMessages(llmCtx.Messages, model)
	messages := convertAnthropicMessages(transformed, isDeepSeek, cacheControl)

	payload := map[string]any{
		"model":      model.ID,
		"max_tokens": maxTokens,
		"messages":   messages,
		"stream":     true,
	}

	if sysText := strings.TrimSpace(llmCtx.SystemPrompt); sysText != "" {
		sysBlock := map[string]any{
			"type": "text",
			"text": SanitizeSurrogates(llmCtx.SystemPrompt),
		}
		if cacheControl != nil {
			sysBlock["cache_control"] = cloneMap(cacheControl)
		}
		payload["system"] = []map[string]any{sysBlock}
	}

	sortedTools := SortTools(llmCtx.Tools)
	if len(sortedTools) > 0 {
		toolDefs := make([]map[string]any, 0, len(sortedTools))
		for i, t := range sortedTools {
			schema := t.Parameters
			if schema == nil {
				schema = map[string]any{"type": "object", "properties": map[string]any{}}
			}
			td := map[string]any{
				"name":         t.Name,
				"description":  SanitizeSurrogates(t.Description),
				"input_schema": schema,
			}
			if cacheControl != nil && i == len(sortedTools)-1 {
				td["cache_control"] = cloneMap(cacheControl)
			}
			toolDefs = append(toolDefs, td)
		}
		payload["tools"] = toolDefs
	}

	if opts != nil && opts.ToolChoice != "" {
		payload["tool_choice"] = map[string]any{"type": string(opts.ToolChoice)}
	}

	// Thinking / reasoning configuration
	var reasoning ThinkingLevel
	if opts != nil {
		reasoning = opts.Reasoning
	}
	thinkingEnabled := false

	if isDeepSeek {
		if reasoning == ThinkingOff {
			if !isReasoner {
				payload["thinking"] = map[string]any{"type": "disabled"}
			}
		} else if reasoning != "" || isFlash || isReasoner {
			thinkingEnabled = true
			payload["thinking"] = map[string]any{"type": "enabled"}
			payload["output_config"] = map[string]any{"effort": mapDeepSeekAnthropicEffort(reasoning)}
		}
	} else if model.Reasoning {
		if reasoning == ThinkingOff {
			payload["thinking"] = map[string]any{"type": "disabled"}
		} else if reasoning != "" {
			thinkingEnabled = true
			if isAnthropicAdaptiveModel(model) {
				payload["thinking"] = map[string]any{"type": "adaptive"}
				payload["output_config"] = map[string]any{"effort": mapAnthropicEffort(reasoning)}
			} else {
				budget := anthropicThinkingBudget(reasoning, maxTokens)
				payload["thinking"] = map[string]any{
					"type":          "enabled",
					"budget_tokens": budget,
				}
			}
		}
	}

	// Omit temperature when thinking is enabled (Anthropic & DeepSeek requirement).
	if opts != nil && opts.Temperature != nil && !thinkingEnabled && !isReasoner {
		payload["temperature"] = *opts.Temperature
	}

	enforceAnthropicCacheBreakpoints(payload, anthropicMaxCacheBreakpoints)
	return payload
}

func convertAnthropicMessages(messages []Message, allowEmptySig bool, cacheControl map[string]any) []map[string]any {
	out := make([]map[string]any, 0, len(messages))

	for i := 0; i < len(messages); i++ {
		msg := messages[i]
		switch msg.Role {
		case "system":
			text := strings.TrimSpace(msg.PlainText())
			if text == "" {
				continue
			}
			out = append(out, map[string]any{
				"role":    "user",
				"content": []map[string]any{{"type": "text", "text": SanitizeSurrogates(text)}},
			})

		case "user":
			blocks := convertAnthropicUserBlocks(msg.Content)
			if len(blocks) == 0 {
				continue
			}
			out = append(out, map[string]any{
				"role":    "user",
				"content": blocks,
			})

		case "toolResult":
			// Merge consecutive toolResult messages into a single Anthropic user message.
			blocks := make([]map[string]any, 0, 2)
			for i < len(messages) && messages[i].Role == "toolResult" {
				tr := messages[i]
				trContent := convertAnthropicUserBlocks(tr.Content)
				if len(trContent) == 0 {
					trContent = []map[string]any{{"type": "text", "text": ""}}
				}
				block := map[string]any{
					"type":        "tool_result",
					"tool_use_id": normalizeAnthropicToolID(tr.ToolCallID),
					"content":     trContent,
				}
				if tr.IsError {
					block["is_error"] = true
				}
				blocks = append(blocks, block)
				i++
			}
			i-- // outer loop increments i
			out = append(out, map[string]any{
				"role":    "user",
				"content": blocks,
			})

		case "assistant":
			blocks := make([]map[string]any, 0, len(msg.Content))
			for _, b := range msg.Content {
				switch b.Type {
				case "thinking":
					if b.Redacted {
						blocks = append(blocks, map[string]any{
							"type": "redacted_thinking",
							"data": b.ThinkingSignature,
						})
					} else if b.ThinkingSignature != "" {
						blocks = append(blocks, map[string]any{
							"type":      "thinking",
							"thinking":  SanitizeSurrogates(b.Thinking),
							"signature": b.ThinkingSignature,
						})
					} else if strings.TrimSpace(b.Thinking) != "" {
						if allowEmptySig {
							blocks = append(blocks, map[string]any{
								"type":     "thinking",
								"thinking": SanitizeSurrogates(b.Thinking),
							})
						} else {
							blocks = append(blocks, map[string]any{
								"type": "text",
								"text": SanitizeSurrogates(b.Thinking),
							})
						}
					}
				case "text":
					if b.Text != "" {
						blocks = append(blocks, map[string]any{
							"type": "text",
							"text": SanitizeSurrogates(b.Text),
						})
					}
				case "toolCall":
					input := b.Arguments
					if input == nil {
						input = map[string]any{}
					}
					blocks = append(blocks, map[string]any{
						"type":  "tool_use",
						"id":    normalizeAnthropicToolID(b.ID),
						"name":  b.Name,
						"input": input,
					})
				}
			}
			if len(blocks) == 0 {
				continue
			}
			out = append(out, map[string]any{
				"role":    "assistant",
				"content": blocks,
			})
		}
	}

	// Place cache_control breakpoints on up to the 2 most recent user turns.
	if cacheControl != nil {
		marked := 0
		for i := len(out) - 1; i >= 0 && marked < 2; i-- {
			if out[i]["role"] != "user" {
				continue
			}
			blocks, ok := out[i]["content"].([]map[string]any)
			if !ok || len(blocks) == 0 {
				continue
			}
			blocks[len(blocks)-1]["cache_control"] = cloneMap(cacheControl)
			marked++
		}
	}

	return out
}

func convertAnthropicUserBlocks(content []ContentBlock) []map[string]any {
	blocks := make([]map[string]any, 0, len(content))
	for _, b := range content {
		switch b.Type {
		case "text":
			blocks = append(blocks, map[string]any{
				"type": "text",
				"text": SanitizeSurrogates(b.Text),
			})
		case "image":
			blocks = append(blocks, map[string]any{
				"type": "image",
				"source": map[string]any{
					"type":       "base64",
					"media_type": b.MimeType,
					"data":       b.Data,
				},
			})
		}
	}
	return blocks
}

func enforceAnthropicCacheBreakpoints(payload map[string]any, maxBreakpoints int) {
	countInSlice := func(items []map[string]any) int {
		n := 0
		for _, item := range items {
			if _, ok := item["cache_control"]; ok {
				n++
			}
			if sub, ok := item["content"].([]map[string]any); ok {
				for _, b := range sub {
					if _, ok2 := b["cache_control"]; ok2 {
						n++
					}
				}
			}
		}
		return n
	}

	total := 0
	for _, key := range []string{"system", "tools", "messages"} {
		if list, ok := payload[key].([]map[string]any); ok {
			total += countInSlice(list)
		}
	}
	if total <= maxBreakpoints {
		return
	}
	excess := total - maxBreakpoints
	// Trim oldest message breakpoints first, preserving system & tool prefix breakpoints.
	if msgs, ok := payload["messages"].([]map[string]any); ok {
		for _, m := range msgs {
			if excess == 0 {
				break
			}
			if blocks, ok2 := m["content"].([]map[string]any); ok2 {
				for _, b := range blocks {
					if excess == 0 {
						break
					}
					if _, has := b["cache_control"]; has {
						delete(b, "cache_control")
						excess--
					}
				}
			}
		}
	}
	if excess > 0 {
		if tools, ok := payload["tools"].([]map[string]any); ok {
			for _, t := range tools {
				if excess == 0 {
					break
				}
				if _, has := t["cache_control"]; has {
					delete(t, "cache_control")
					excess--
				}
			}
		}
	}
}

func resolveProviderAPIKey(model Model, opts *StreamOptions) (string, bool) {
	if opts != nil && strings.TrimSpace(opts.APIKey) != "" {
		return strings.TrimSpace(opts.APIKey), true
	}
	if k := GetEnvAPIKey(model.Provider); k != "" {
		return k, true
	}
	// Check if explicit auth header is already provided.
	for _, hdrs := range []map[string]string{model.Headers, getOptHeaders(opts)} {
		for k, v := range hdrs {
			if strings.TrimSpace(v) == "" {
				continue
			}
			if strings.EqualFold(k, "authorization") || strings.EqualFold(k, "x-api-key") {
				return "", true
			}
		}
	}
	return "", false
}

func getOptHeaders(opts *StreamOptions) map[string]string {
	if opts == nil {
		return nil
	}
	return opts.Headers
}

func mapAnthropicStopReason(reason string, explanation string) (StopReason, string) {
	switch reason {
	case "end_turn", "pause_turn", "stop_sequence":
		return StopReasonStop, ""
	case "max_tokens":
		return StopReasonLength, ""
	case "tool_use":
		return StopReasonToolUse, ""
	case "refusal":
		if explanation == "" {
			explanation = "The model refused to complete the request"
		}
		return StopReasonError, explanation
	case "sensitive":
		return StopReasonError, "Provider stopped with: sensitive"
	default:
		return StopReasonStop, ""
	}
}

func parseAnthropicHTTPError(status int, body string) string {
	var parsed struct {
		Error struct {
			Type    string `json:"type"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal([]byte(body), &parsed); err == nil && parsed.Error.Message != "" {
		return fmt.Sprintf("Anthropic API error (%d): %s", status, parsed.Error.Message)
	}
	trimmed := strings.TrimSpace(body)
	if len(trimmed) > 4000 {
		trimmed = trimmed[:4000] + "... [truncated]"
	}
	if trimmed == "" {
		return fmt.Sprintf("Anthropic API error (%d)", status)
	}
	return fmt.Sprintf("Anthropic API error (%d): %s", status, trimmed)
}

type openAnthropicBlock struct {
	contentIndex  int
	rawJSON       strings.Builder
	sawInputDelta bool
}

// Stream executes an Anthropic Messages API streaming request with retries and SSE idle watchdog.
func (p *AnthropicProvider) Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
	stream := NewEventStream(64)

	go func() {
		startTime := time.Now()
		output := Message{
			Role:      "assistant",
			Content:   []ContentBlock{},
			Timestamp: startTime.UnixMilli(),
			API:       model.API,
			Provider:  model.Provider,
			Model:     model.ID,
			Usage:     &Usage{},
		}
		if opts != nil {
			output.ThinkingLevel = opts.Reasoning
		}

		fail := func(reason StopReason, errMsg string) {
			output.StopReason = reason
			output.ErrorMessage = errMsg
			output.DurationMs = time.Since(startTime).Milliseconds()
			cp := output.Clone()
			stream.Push(StreamEvent{
				Type:    EventError,
				Reason:  reason,
				Message: &cp,
			})
			stream.End(&cp)
		}

		apiKey, hasAuth := resolveProviderAPIKey(model, opts)
		if !hasAuth {
			fail(StopReasonError, fmt.Sprintf("No API key for provider: %s", model.Provider))
			return
		}

		payload := buildAnthropicPayload(model, llmCtx, opts)
		if opts != nil && opts.OnPayload != nil {
			opts.OnPayload(payload)
		}
		bodyBytes, err := json.Marshal(payload)
		if err != nil {
			fail(StopReasonError, fmt.Sprintf("failed to marshal Anthropic payload: %v", err))
			return
		}

		url := anthropicEndpointURL(model.BaseURL)
		isDeepSeek := isDeepSeekAnthropicModel(model)
		maxRetries := resolveMaxRetries(opts)
		idleTimeout := resolveSSEIdleTimeout(opts)
		emittedStart := false

		for attempt := 1; ; attempt++ {
			if ctx.Err() != nil {
				fail(StopReasonAborted, ctx.Err().Error())
				return
			}
			if opts != nil && opts.OnAttemptStart != nil {
				opts.OnAttemptStart(attempt)
			}

			req, reqErr := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(bodyBytes))
			if reqErr != nil {
				fail(StopReasonError, fmt.Sprintf("failed to build request: %v", reqErr))
				return
			}
			req.Header.Set("Content-Type", "application/json")
			req.Header.Set("Accept", "text/event-stream")
			req.Header.Set("anthropic-version", anthropicAPIVersion)
			if apiKey != "" {
				if isAnthropicOAuthToken(apiKey) {
					req.Header.Set("Authorization", "Bearer "+apiKey)
				} else {
					req.Header.Set("x-api-key", apiKey)
				}
			}
			for k, v := range model.Headers {
				req.Header.Set(k, v)
			}
			if opts != nil {
				for k, v := range opts.Headers {
					req.Header.Set(k, v)
				}
			}

			resp, doErr := p.client.Do(req)
			if doErr != nil {
				if ctx.Err() != nil {
					fail(StopReasonAborted, ctx.Err().Error())
					return
				}
				if attempt <= maxRetries && IsRetryableError(doErr) {
					delay := RetryDelay(attempt, "", isDeepSeek)
					if opts != nil && opts.OnRetryWait != nil {
						opts.OnRetryWait(attempt, 0, delay.Milliseconds(), doErr.Error())
					}
					if sleepErr := sleepWithContext(ctx, delay); sleepErr != nil {
						fail(StopReasonAborted, sleepErr.Error())
						return
					}
					continue
				}
				fail(StopReasonError, doErr.Error())
				return
			}

			if resp.StatusCode < 200 || resp.StatusCode >= 300 {
				rawBody, _ := io.ReadAll(io.LimitReader(resp.Body, 64*1024))
				_ = resp.Body.Close()
				bodyStr := string(rawBody)
				errMsg := parseAnthropicHTTPError(resp.StatusCode, bodyStr)

				retryAfter := extractRetryAfterHeader(resp.Header)

				if attempt <= maxRetries && IsRetryableStatus(resp.StatusCode) && !nonRetryableLimitPattern.MatchString(bodyStr) {
					delay := RetryDelay(attempt, retryAfter, isDeepSeek)
					if opts != nil && opts.OnRetryWait != nil {
						opts.OnRetryWait(attempt, resp.StatusCode, delay.Milliseconds(), errMsg)
					}
					if sleepErr := sleepWithContext(ctx, delay); sleepErr != nil {
						fail(StopReasonAborted, sleepErr.Error())
						return
					}
					continue
				}
				fail(StopReasonError, errMsg)
				return
			}

			// Reset output state for this streaming attempt.
			output.Content = []ContentBlock{}
			output.Usage = &Usage{}
			output.StopReason = ""
			output.ErrorMessage = ""
			output.ResponseModel = ""

			if !emittedStart {
				emittedStart = true
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventStart, Partial: &cp})
			}

			streamErr := p.consumeAnthropicSSE(ctx, resp.Body, idleTimeout, model, &output, stream)
			_ = resp.Body.Close()

			if streamErr != nil {
				if ctx.Err() != nil {
					fail(StopReasonAborted, ctx.Err().Error())
					return
				}
				if attempt <= maxRetries && IsRetryableError(streamErr) {
					delay := RetryDelay(attempt, "", isDeepSeek)
					if opts != nil && opts.OnRetryWait != nil {
						opts.OnRetryWait(attempt, 0, delay.Milliseconds(), streamErr.Error())
					}
					if sleepErr := sleepWithContext(ctx, delay); sleepErr != nil {
						fail(StopReasonAborted, sleepErr.Error())
						return
					}
					continue
				}
				fail(StopReasonError, streamErr.Error())
				return
			}

			output.DurationMs = time.Since(startTime).Milliseconds()
			if output.StopReason == "" {
				if len(output.ToolCalls()) > 0 {
					output.StopReason = StopReasonToolUse
				} else {
					output.StopReason = StopReasonStop
				}
			}
			CalculateCost(model, output.Usage)
			cp := output.Clone()
			if output.StopReason == StopReasonError || output.StopReason == StopReasonAborted {
				stream.Push(StreamEvent{Type: EventError, Reason: output.StopReason, Message: &cp})
			} else {
				stream.Push(StreamEvent{Type: EventDone, Reason: output.StopReason, Message: &cp})
			}
			stream.End(&cp)
			return
		}
	}()

	return stream
}

func (p *AnthropicProvider) consumeAnthropicSSE(
	ctx context.Context,
	body io.ReadCloser,
	idleTimeout time.Duration,
	model Model,
	output *Message,
	stream *EventStream,
) error {
	openBlocks := make(map[int]*openAnthropicBlock)
	sawMessageStart := false
	sawMessageStop := false

	reader := &idleTimeoutReader{ctx: ctx, rc: body, timeout: idleTimeout}
	err := ParseSSE(reader, func(eventName, data string) error {
		if eventName == "ping" || strings.TrimSpace(data) == "" {
			return nil
		}
		if eventName == "error" {
			return errors.New(data)
		}

		var ev map[string]any
		if err := json.Unmarshal([]byte(data), &ev); err != nil {
			repaired := RepairJSON(data)
			if err2 := json.Unmarshal([]byte(repaired), &ev); err2 != nil {
				return fmt.Errorf("failed to parse Anthropic SSE %q: %w", eventName, err)
			}
		}

		evType, _ := ev["type"].(string)
		if evType == "" {
			evType = eventName
		}

		switch evType {
		case "error":
			return errors.New(data)

		case "message_start":
			sawMessageStart = true
			if msgObj, ok := ev["message"].(map[string]any); ok {
				if rm, ok := msgObj["model"].(string); ok && rm != "" && rm != model.ID {
					output.ResponseModel = rm
				}
				if u, ok := msgObj["usage"].(map[string]any); ok {
					applyAnthropicUsage(u, output.Usage, model)
				}
			}

		case "content_block_start":
			anthIdx := int(jsonNumber(ev["index"]))
			cb, ok := ev["content_block"].(map[string]any)
			if !ok {
				return nil
			}
			cbType, _ := cb["type"].(string)
			switch cbType {
			case "text":
				initText, _ := cb["text"].(string)
				idx := len(output.Content)
				output.Content = append(output.Content, TextBlock(initText))
				openBlocks[anthIdx] = &openAnthropicBlock{contentIndex: idx}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextStart, ContentIndex: idx, Partial: &cp})

			case "thinking":
				initThinking, _ := cb["thinking"].(string)
				initSig, _ := cb["signature"].(string)
				idx := len(output.Content)
				output.Content = append(output.Content, ContentBlock{
					Type:              "thinking",
					Thinking:          initThinking,
					ThinkingSignature: initSig,
				})
				openBlocks[anthIdx] = &openAnthropicBlock{contentIndex: idx}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: idx, Partial: &cp})

			case "redacted_thinking":
				redactedData, _ := cb["data"].(string)
				idx := len(output.Content)
				output.Content = append(output.Content, ContentBlock{
					Type:              "thinking",
					Thinking:          "[Reasoning redacted]",
					ThinkingSignature: redactedData,
					Redacted:          true,
				})
				openBlocks[anthIdx] = &openAnthropicBlock{contentIndex: idx}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: idx, Partial: &cp})

			case "tool_use":
				id, _ := cb["id"].(string)
				name, _ := cb["name"].(string)
				inputMap, _ := cb["input"].(map[string]any)
				if inputMap == nil {
					inputMap = map[string]any{}
				}
				idx := len(output.Content)
				output.Content = append(output.Content, ToolCallBlock(id, name, inputMap))
				openBlocks[anthIdx] = &openAnthropicBlock{contentIndex: idx}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallStart, ContentIndex: idx, Partial: &cp})
			}

		case "content_block_delta":
			anthIdx := int(jsonNumber(ev["index"]))
			delta, ok := ev["delta"].(map[string]any)
			if !ok {
				return nil
			}
			open, ok := openBlocks[anthIdx]
			if !ok || open.contentIndex >= len(output.Content) {
				return nil
			}
			idx := open.contentIndex
			deltaType, _ := delta["type"].(string)
			switch deltaType {
			case "text_delta":
				if txt, ok := delta["text"].(string); ok {
					output.Content[idx].Text += txt
					cp := output.Clone()
					stream.Push(StreamEvent{Type: EventTextDelta, ContentIndex: idx, Delta: txt, Partial: &cp})
				}
			case "thinking_delta":
				if th, ok := delta["thinking"].(string); ok {
					output.Content[idx].Thinking += th
					cp := output.Clone()
					stream.Push(StreamEvent{Type: EventThinkingDelta, ContentIndex: idx, Delta: th, Partial: &cp})
				}
			case "signature_delta":
				if sig, ok := delta["signature"].(string); ok {
					output.Content[idx].ThinkingSignature += sig
				}
			case "input_json_delta":
				if pj, ok := delta["partial_json"].(string); ok {
					open.sawInputDelta = true
					open.rawJSON.WriteString(pj)
					output.Content[idx].Arguments = ParseStreamingJSON(open.rawJSON.String())
					cp := output.Clone()
					stream.Push(StreamEvent{Type: EventToolCallDelta, ContentIndex: idx, Delta: pj, Partial: &cp})
				}
			}

		case "content_block_stop":
			anthIdx := int(jsonNumber(ev["index"]))
			open, ok := openBlocks[anthIdx]
			if !ok {
				return nil
			}
			delete(openBlocks, anthIdx)
			idx := open.contentIndex
			if idx >= len(output.Content) {
				return nil
			}
			switch output.Content[idx].Type {
			case "text":
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextEnd, ContentIndex: idx, Content: output.Content[idx].Text, Partial: &cp})
			case "thinking":
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingEnd, ContentIndex: idx, Content: output.Content[idx].Thinking, Partial: &cp})
			case "toolCall":
				if open.sawInputDelta {
					if parsed, parseErr := ParseToolCallArguments(open.rawJSON.String()); parseErr == nil {
						output.Content[idx].Arguments = parsed
					} else {
						output.Content[idx].Arguments = ParseStreamingJSON(open.rawJSON.String())
					}
				}
				tcCopy := output.Content[idx]
				tcCopy.Arguments = cloneMap(tcCopy.Arguments)
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallEnd, ContentIndex: idx, ToolCall: &tcCopy, Partial: &cp})
			}

		case "message_delta":
			if delta, ok := ev["delta"].(map[string]any); ok {
				if sr, ok := delta["stop_reason"].(string); ok && sr != "" {
					var expl string
					if sd, ok := delta["stop_details"].(map[string]any); ok {
						expl, _ = sd["explanation"].(string)
					}
					mapped, errMsg := mapAnthropicStopReason(sr, expl)
					output.StopReason = mapped
					if errMsg != "" {
						output.ErrorMessage = errMsg
					}
				}
			}
			if u, ok := ev["usage"].(map[string]any); ok {
				applyAnthropicUsage(u, output.Usage, model)
			}

		case "message_stop":
			sawMessageStop = true
		}

		return nil
	})
	if err != nil {
		return err
	}
	if sawMessageStart && !sawMessageStop {
		return errors.New("Anthropic stream ended before message_stop")
	}
	return nil
}

func applyAnthropicUsage(u map[string]any, usage *Usage, model Model) {
	if usage == nil {
		return
	}
	if v, ok := jsonUint64(u["input_tokens"]); ok {
		usage.Input = v
	}
	if v, ok := jsonUint64(u["output_tokens"]); ok {
		usage.Output = v
	}
	if v, ok := jsonUint64(u["cache_read_input_tokens"]); ok {
		usage.CacheRead = v
	}
	if v, ok := jsonUint64(u["cache_creation_input_tokens"]); ok {
		usage.CacheWrite = v
	}
	if cc, ok := u["cache_creation"].(map[string]any); ok {
		if v, ok2 := jsonUint64(cc["ephemeral_1h_input_tokens"]); ok2 {
			usage.CacheWrite1h = v
		}
	}
	usage.TotalTokens = usage.Input + usage.Output + usage.CacheRead + usage.CacheWrite
	CalculateCost(model, usage)
}

func jsonNumber(v any) float64 {
	if f, ok := v.(float64); ok {
		return f
	}
	return 0
}

func jsonUint64(v any) (uint64, bool) {
	f, ok := v.(float64)
	if !ok || f < 0 {
		return 0, false
	}
	return uint64(f), true
}
