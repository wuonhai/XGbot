package ai

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strings"
	"time"
)

const openAIPromptCacheKeyMaxLen = 64

// OpenAICompletionsProvider implements the OpenAI Chat Completions streaming API
// (supporting standard OpenAI, DeepSeek, and OpenRouter).
type OpenAICompletionsProvider struct {
	client *http.Client
}

// NewOpenAICompletionsProvider creates an OpenAICompletionsProvider.
func NewOpenAICompletionsProvider(client ...*http.Client) *OpenAICompletionsProvider {
	var c *http.Client
	if len(client) > 0 && client[0] != nil {
		c = client[0]
	} else {
		c = defaultHTTPClient()
	}
	return &OpenAICompletionsProvider{client: c}
}

// API returns the wire API identifier handled by OpenAICompletionsProvider.
func (p *OpenAICompletionsProvider) API() string {
	return APIOpenAICompletions
}

type openAICompat struct {
	isDeepSeek             bool
	isOpenRouter           bool
	isOpenAI               bool
	supportsDeveloperRole  bool
	useMaxCompletionTokens bool
	requiresReasoningField bool
	supportsPromptCacheKey bool
}

func detectOpenAICompat(model Model) openAICompat {
	prov := strings.ToLower(model.Provider)
	base := strings.ToLower(model.BaseURL)
	isDeepSeek := prov == ProviderDeepSeek || strings.Contains(base, "deepseek")
	isOpenRouter := prov == "openrouter" || strings.Contains(base, "openrouter.ai")
	isOpenAI := prov == ProviderOpenAI || strings.Contains(base, "api.openai.com")

	return openAICompat{
		isDeepSeek:             isDeepSeek,
		isOpenRouter:           isOpenRouter,
		isOpenAI:               isOpenAI,
		supportsDeveloperRole:  isOpenAI && !isDeepSeek && !isOpenRouter,
		useMaxCompletionTokens: isOpenAI && !isDeepSeek && !isOpenRouter,
		requiresReasoningField: isDeepSeek,
		supportsPromptCacheKey: isOpenAI && !isDeepSeek && !isOpenRouter,
	}
}

func openAICompletionsURL(baseURL string) string {
	base := strings.TrimRight(strings.TrimSpace(baseURL), "/")
	if base == "" {
		base = OpenAIBaseURL
	}
	if strings.HasSuffix(base, "/chat/completions") {
		return base
	}
	return base + "/chat/completions"
}

func clampPromptCacheKey(sessionID string) string {
	s := strings.TrimSpace(sessionID)
	if s == "" {
		return ""
	}
	runes := []rune(s)
	if len(runes) > openAIPromptCacheKeyMaxLen {
		return string(runes[:openAIPromptCacheKeyMaxLen])
	}
	return s
}

func mapOpenAIReasoningEffort(level ThinkingLevel) string {
	switch level {
	case ThinkingMinimal:
		return "minimal"
	case ThinkingLow:
		return "low"
	case ThinkingMedium:
		return "medium"
	case ThinkingHigh, ThinkingXhigh, ThinkingMax:
		return "high"
	default:
		return ""
	}
}

func buildOpenAICompletionsPayload(model Model, llmCtx Context, opts *StreamOptions) map[string]any {
	compat := detectOpenAICompat(model)
	transformed := TransformMessages(llmCtx.Messages, model)

	instructionRole := "system"
	if model.Reasoning && compat.supportsDeveloperRole {
		instructionRole = "developer"
	}

	messages := make([]map[string]any, 0, len(transformed)+1)
	if sys := strings.TrimSpace(llmCtx.SystemPrompt); sys != "" {
		messages = append(messages, map[string]any{
			"role":    instructionRole,
			"content": SanitizeSurrogates(llmCtx.SystemPrompt),
		})
	}

	for _, msg := range transformed {
		switch msg.Role {
		case "system":
			text := strings.TrimSpace(msg.PlainText())
			if text != "" {
				messages = append(messages, map[string]any{
					"role":    instructionRole,
					"content": SanitizeSurrogates(text),
				})
			}

		case "user":
			hasImage := false
			for _, b := range msg.Content {
				if b.Type == "image" {
					hasImage = true
					break
				}
			}
			if !hasImage {
				messages = append(messages, map[string]any{
					"role":    "user",
					"content": SanitizeSurrogates(msg.PlainText()),
				})
			} else {
				parts := make([]map[string]any, 0, len(msg.Content))
				for _, b := range msg.Content {
					switch b.Type {
					case "text":
						parts = append(parts, map[string]any{
							"type": "text",
							"text": SanitizeSurrogates(b.Text),
						})
					case "image":
						parts = append(parts, map[string]any{
							"type": "image_url",
							"image_url": map[string]any{
								"url": fmt.Sprintf("data:%s;base64,%s", b.MimeType, b.Data),
							},
						})
					}
				}
				messages = append(messages, map[string]any{
					"role":    "user",
					"content": parts,
				})
			}

		case "assistant":
			var textParts []string
			var thinkingParts []string
			var toolCalls []map[string]any

			for _, b := range msg.Content {
				switch b.Type {
				case "text":
					if b.Text != "" {
						textParts = append(textParts, SanitizeSurrogates(b.Text))
					}
				case "thinking":
					if b.Thinking != "" {
						thinkingParts = append(thinkingParts, SanitizeSurrogates(b.Thinking))
					}
				case "toolCall":
					argsBytes, _ := json.Marshal(b.Arguments)
					if len(argsBytes) == 0 || string(argsBytes) == "null" {
						argsBytes = []byte("{}")
					}
					toolCalls = append(toolCalls, map[string]any{
						"id":   b.ID,
						"type": "function",
						"function": map[string]any{
							"name":      b.Name,
							"arguments": string(argsBytes),
						},
					})
				}
			}

			asstObj := map[string]any{"role": "assistant"}
			if len(textParts) > 0 {
				asstObj["content"] = strings.Join(textParts, "\n")
			} else if len(toolCalls) == 0 {
				asstObj["content"] = ""
			} else {
				asstObj["content"] = nil
			}
			if len(toolCalls) > 0 {
				asstObj["tool_calls"] = toolCalls
			}
			if len(thinkingParts) > 0 {
				asstObj["reasoning_content"] = strings.Join(thinkingParts, "\n")
			} else if compat.requiresReasoningField && model.Reasoning && len(toolCalls) > 0 {
				// DeepSeek reasoning endpoints require reasoning_content on assistant tool-call turns.
				asstObj["reasoning_content"] = ""
			}
			messages = append(messages, asstObj)

		case "toolResult":
			messages = append(messages, map[string]any{
				"role":         "tool",
				"tool_call_id": msg.ToolCallID,
				"content":      SanitizeSurrogates(msg.PlainText()),
			})
		}
	}

	payload := map[string]any{
		"model":          model.ID,
		"messages":       messages,
		"stream":         true,
		"stream_options": map[string]any{"include_usage": true},
	}

	desiredMax := model.MaxTokens
	if opts != nil && opts.MaxTokens != nil && *opts.MaxTokens > 0 {
		desiredMax = *opts.MaxTokens
	}
	if desiredMax > 0 {
		maxTokens := ClampMaxTokensToContext(model, llmCtx, desiredMax)
		if compat.useMaxCompletionTokens {
			payload["max_completion_tokens"] = maxTokens
		} else {
			payload["max_tokens"] = maxTokens
		}
	}

	if opts != nil && opts.Temperature != nil {
		payload["temperature"] = *opts.Temperature
	}

	retention := CacheRetentionShort
	if opts != nil && opts.CacheRetention != "" {
		retention = opts.CacheRetention
	}
	if retention != CacheRetentionNone && compat.supportsPromptCacheKey && opts != nil {
		if key := clampPromptCacheKey(opts.SessionID); key != "" {
			payload["prompt_cache_key"] = key
		}
	}

	sortedTools := SortTools(llmCtx.Tools)
	if len(sortedTools) > 0 {
		toolDefs := make([]map[string]any, 0, len(sortedTools))
		for _, t := range sortedTools {
			params := t.Parameters
			if params == nil {
				params = map[string]any{"type": "object", "properties": map[string]any{}}
			}
			toolDefs = append(toolDefs, map[string]any{
				"type": "function",
				"function": map[string]any{
					"name":        t.Name,
					"description": SanitizeSurrogates(t.Description),
					"parameters":  params,
				},
			})
		}
		payload["tools"] = toolDefs
	}

	if opts != nil && opts.ToolChoice != "" {
		payload["tool_choice"] = string(opts.ToolChoice)
	}

	// Reasoning effort / thinking configuration
	if model.Reasoning && opts != nil && opts.Reasoning != "" {
		if compat.isDeepSeek {
			if opts.Reasoning == ThinkingOff {
				payload["thinking"] = map[string]any{"type": "disabled"}
			} else {
				payload["thinking"] = map[string]any{"type": "enabled"}
			}
		} else if compat.isOpenRouter {
			if opts.Reasoning == ThinkingOff {
				payload["reasoning"] = map[string]any{"effort": "none"}
			} else if eff := mapOpenAIReasoningEffort(opts.Reasoning); eff != "" {
				payload["reasoning"] = map[string]any{"effort": eff}
			}
		} else {
			if opts.Reasoning != ThinkingOff {
				if eff := mapOpenAIReasoningEffort(opts.Reasoning); eff != "" {
					payload["reasoning_effort"] = eff
				}
			}
		}
	}

	return payload
}

func mapOpenAIFinishReason(reason string) (StopReason, string) {
	switch reason {
	case "", "stop", "end":
		return StopReasonStop, ""
	case "length":
		return StopReasonLength, ""
	case "tool_calls", "function_call":
		return StopReasonToolUse, ""
	case "content_filter":
		return StopReasonError, "Provider finish_reason: content_filter"
	default:
		return StopReasonError, fmt.Sprintf("Provider finish_reason: %s", reason)
	}
}

func parseOpenAIUsage(raw map[string]any, model Model, isOpenRouter bool) *Usage {
	promptTokens, _ := jsonUint64(raw["prompt_tokens"])
	completionTokens, _ := jsonUint64(raw["completion_tokens"])

	var cacheRead, cacheWrite uint64
	if details, ok := raw["prompt_tokens_details"].(map[string]any); ok {
		if v, ok2 := jsonUint64(details["cached_tokens"]); ok2 {
			cacheRead = v
		}
		if v, ok2 := jsonUint64(details["cache_write_tokens"]); ok2 {
			cacheWrite = v
		}
	}
	if cacheRead == 0 {
		if v, ok := jsonUint64(raw["prompt_cache_hit_tokens"]); ok {
			cacheRead = v
		} else if v, ok := jsonUint64(raw["cached_tokens"]); ok {
			cacheRead = v
		}
	}

	var input uint64
	if promptTokens > cacheRead+cacheWrite {
		input = promptTokens - cacheRead - cacheWrite
	}

	u := &Usage{
		Input:       input,
		Output:      completionTokens,
		CacheRead:   cacheRead,
		CacheWrite:  cacheWrite,
		TotalTokens: input + completionTokens + cacheRead + cacheWrite,
	}
	CalculateCost(model, u)

	if isOpenRouter {
		if totalCost, ok := raw["cost"].(float64); ok && totalCost >= 0 {
			fromProv := true
			u.Cost.Total = totalCost
			u.Cost.TotalFromProvider = &fromProv
		}
	}
	return u
}

func parseOpenAIHTTPError(status int, body string) string {
	var parsed struct {
		Error struct {
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal([]byte(body), &parsed); err == nil && parsed.Error.Message != "" {
		return fmt.Sprintf("OpenAI API error (%d): %s", status, parsed.Error.Message)
	}
	trimmed := strings.TrimSpace(body)
	if len(trimmed) > 4000 {
		trimmed = trimmed[:4000] + "... [truncated]"
	}
	if trimmed == "" {
		return fmt.Sprintf("OpenAI API error (%d)", status)
	}
	return fmt.Sprintf("OpenAI API error (%d): %s", status, trimmed)
}

type activeOpenAIToolCall struct {
	streamIndex  int
	contentIndex int
	rawArgs      strings.Builder
}

// Stream executes an OpenAI Chat Completions streaming request with retries and SSE idle watchdog.
func (p *OpenAICompletionsProvider) Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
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
			stream.Push(StreamEvent{Type: EventError, Reason: reason, Message: &cp})
			stream.End(&cp)
		}

		apiKey, hasAuth := resolveProviderAPIKey(model, opts)
		if !hasAuth {
			fail(StopReasonError, fmt.Sprintf("No API key for provider: %s", model.Provider))
			return
		}

		compat := detectOpenAICompat(model)
		payload := buildOpenAICompletionsPayload(model, llmCtx, opts)
		if opts != nil && opts.OnPayload != nil {
			opts.OnPayload(payload)
		}
		bodyBytes, err := json.Marshal(payload)
		if err != nil {
			fail(StopReasonError, fmt.Sprintf("failed to marshal OpenAI payload: %v", err))
			return
		}

		url := openAICompletionsURL(model.BaseURL)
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
			if apiKey != "" {
				req.Header.Set("Authorization", "Bearer "+apiKey)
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
					delay := RetryDelay(attempt, "", compat.isDeepSeek)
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
				errMsg := parseOpenAIHTTPError(resp.StatusCode, bodyStr)

				if attempt <= maxRetries && IsRetryableStatus(resp.StatusCode) && !nonRetryableLimitPattern.MatchString(bodyStr) {
					delay := RetryDelay(attempt, extractRetryAfterHeader(resp.Header), compat.isDeepSeek)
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

			streamErr := p.consumeOpenAICompletionsSSE(ctx, resp.Body, idleTimeout, model, compat.isOpenRouter, &output, stream)
			_ = resp.Body.Close()

			if streamErr != nil {
				if ctx.Err() != nil {
					fail(StopReasonAborted, ctx.Err().Error())
					return
				}
				if attempt <= maxRetries && IsRetryableError(streamErr) {
					delay := RetryDelay(attempt, "", compat.isDeepSeek)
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

func (p *OpenAICompletionsProvider) consumeOpenAICompletionsSSE(
	ctx context.Context,
	body io.ReadCloser,
	idleTimeout time.Duration,
	model Model,
	isOpenRouter bool,
	output *Message,
	stream *EventStream,
) error {
	textIdx := -1
	thinkingIdx := -1
	toolCallsByIdx := make(map[int]*activeOpenAIToolCall)
	sawDone := false
	sawFinishReason := false

	closeThinking := func() {
		if thinkingIdx >= 0 {
			idx := thinkingIdx
			thinkingIdx = -1
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventThinkingEnd, ContentIndex: idx, Content: output.Content[idx].Thinking, Partial: &cp})
		}
	}
	closeText := func() {
		if textIdx >= 0 {
			idx := textIdx
			textIdx = -1
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventTextEnd, ContentIndex: idx, Content: output.Content[idx].Text, Partial: &cp})
		}
	}

	reader := &idleTimeoutReader{ctx: ctx, rc: body, timeout: idleTimeout}
	err := ParseSSE(reader, func(eventName, data string) error {
		trimmed := strings.TrimSpace(data)
		if trimmed == "" {
			return nil
		}
		if trimmed == "[DONE]" {
			sawDone = true
			return nil
		}

		var chunk map[string]any
		if err := json.Unmarshal([]byte(trimmed), &chunk); err != nil {
			repaired := RepairJSON(trimmed)
			if err2 := json.Unmarshal([]byte(repaired), &chunk); err2 != nil {
				return fmt.Errorf("failed to parse OpenAI SSE chunk: %w", err)
			}
		}

		if errObj, ok := chunk["error"].(map[string]any); ok {
			if msg, ok2 := errObj["message"].(string); ok2 && msg != "" {
				return errors.New(msg)
			}
			return errors.New(trimmed)
		}

		if rm, ok := chunk["model"].(string); ok && rm != "" && rm != model.ID {
			output.ResponseModel = rm
		}
		if u, ok := chunk["usage"].(map[string]any); ok {
			output.Usage = parseOpenAIUsage(u, model, isOpenRouter)
		}

		choices, _ := chunk["choices"].([]any)
		if len(choices) == 0 {
			return nil
		}
		choice, ok := choices[0].(map[string]any)
		if !ok {
			return nil
		}

		if delta, ok := choice["delta"].(map[string]any); ok {
			// Reasoning / thinking deltas (DeepSeek reasoning_content, OpenRouter reasoning/reasoning_text)
			var reasoningDelta string
			for _, field := range []string{"reasoning_content", "reasoning", "reasoning_text"} {
				if s, ok := delta[field].(string); ok && s != "" {
					reasoningDelta = s
					break
				}
			}
			if reasoningDelta != "" {
				if thinkingIdx < 0 {
					closeText()
					thinkingIdx = len(output.Content)
					output.Content = append(output.Content, ThinkingBlock(""))
					cp := output.Clone()
					stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: thinkingIdx, Partial: &cp})
				}
				output.Content[thinkingIdx].Thinking += reasoningDelta
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingDelta, ContentIndex: thinkingIdx, Delta: reasoningDelta, Partial: &cp})
			}

			// Text deltas
			if textDelta, ok := delta["content"].(string); ok && textDelta != "" {
				if textIdx < 0 {
					closeThinking()
					textIdx = len(output.Content)
					output.Content = append(output.Content, TextBlock(""))
					cp := output.Clone()
					stream.Push(StreamEvent{Type: EventTextStart, ContentIndex: textIdx, Partial: &cp})
				}
				output.Content[textIdx].Text += textDelta
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextDelta, ContentIndex: textIdx, Delta: textDelta, Partial: &cp})
			}

			// Incremental tool_calls coalesced by index
			if tcList, ok := delta["tool_calls"].([]any); ok {
				for _, rawTC := range tcList {
					tcObj, ok := rawTC.(map[string]any)
					if !ok {
						continue
					}
					tcStreamIdx := int(jsonNumber(tcObj["index"]))
					active, exists := toolCallsByIdx[tcStreamIdx]
					if !exists {
						closeThinking()
						closeText()
						id, _ := tcObj["id"].(string)
						var name string
						if fn, ok := tcObj["function"].(map[string]any); ok {
							name, _ = fn["name"].(string)
						}
						contentIdx := len(output.Content)
						output.Content = append(output.Content, ToolCallBlock(id, name, map[string]any{}))
						active = &activeOpenAIToolCall{
							streamIndex:  tcStreamIdx,
							contentIndex: contentIdx,
						}
						toolCallsByIdx[tcStreamIdx] = active
						cp := output.Clone()
						stream.Push(StreamEvent{Type: EventToolCallStart, ContentIndex: contentIdx, Partial: &cp})
					} else {
						if id, ok := tcObj["id"].(string); ok && id != "" && output.Content[active.contentIndex].ID == "" {
							output.Content[active.contentIndex].ID = id
						}
						if fn, ok := tcObj["function"].(map[string]any); ok {
							if name, ok2 := fn["name"].(string); ok2 && name != "" {
								output.Content[active.contentIndex].Name += name
							}
						}
					}

					if fn, ok := tcObj["function"].(map[string]any); ok {
						if argDelta, ok2 := fn["arguments"].(string); ok2 && argDelta != "" {
							active.rawArgs.WriteString(argDelta)
							output.Content[active.contentIndex].Arguments = ParseStreamingJSON(active.rawArgs.String())
							cp := output.Clone()
							stream.Push(StreamEvent{
								Type:         EventToolCallDelta,
								ContentIndex: active.contentIndex,
								Delta:        argDelta,
								Partial:      &cp,
							})
						}
					}
				}
			}
		}

		if fr, ok := choice["finish_reason"].(string); ok && fr != "" {
			sawFinishReason = true
			mapped, errMsg := mapOpenAIFinishReason(fr)
			output.StopReason = mapped
			if errMsg != "" {
				output.ErrorMessage = errMsg
			}
		}

		return nil
	})
	if err != nil {
		return err
	}

	// Close any open blocks in deterministic order.
	closeThinking()
	closeText()
	if len(toolCallsByIdx) > 0 {
		indices := make([]int, 0, len(toolCallsByIdx))
		for k := range toolCallsByIdx {
			indices = append(indices, k)
		}
		sort.Ints(indices)
		for _, k := range indices {
			active := toolCallsByIdx[k]
			idx := active.contentIndex
			if raw := active.rawArgs.String(); raw != "" {
				if parsed, parseErr := ParseToolCallArguments(raw); parseErr == nil {
					output.Content[idx].Arguments = parsed
				} else {
					output.Content[idx].Arguments = ParseStreamingJSON(raw)
				}
			}
			tcCopy := output.Content[idx]
			tcCopy.Arguments = CloneMap(tcCopy.Arguments)
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventToolCallEnd, ContentIndex: idx, ToolCall: &tcCopy, Partial: &cp})
		}
	}

	if !sawDone && !sawFinishReason && len(output.Content) == 0 {
		return errors.New("stream ended without a stop reason")
	}
	return nil
}
