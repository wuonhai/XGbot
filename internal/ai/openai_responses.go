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

// OpenAIResponsesProvider implements the OpenAI Responses API (`/responses`).
type OpenAIResponsesProvider struct {
	client *http.Client
}

// NewOpenAIResponsesProvider creates an OpenAIResponsesProvider.
func NewOpenAIResponsesProvider(client ...*http.Client) *OpenAIResponsesProvider {
	var c *http.Client
	if len(client) > 0 && client[0] != nil {
		c = client[0]
	} else {
		c = defaultHTTPClient()
	}
	return &OpenAIResponsesProvider{client: c}
}

// API returns the wire API identifier handled by OpenAIResponsesProvider.
func (p *OpenAIResponsesProvider) API() string {
	return APIOpenAIResponses
}

func openAIResponsesURL(baseURL string) string {
	base := strings.TrimRight(strings.TrimSpace(baseURL), "/")
	if base == "" {
		base = OpenAIBaseURL
	}
	if strings.HasSuffix(base, "/responses") {
		return base
	}
	return base + "/responses"
}

func buildOpenAIResponsesPayload(model Model, llmCtx Context, opts *StreamOptions) map[string]any {
	transformed := TransformMessages(llmCtx.Messages, model)
	inputItems := convertResponsesInputItems(transformed)

	payload := map[string]any{
		"model":  model.ID,
		"input":  inputItems,
		"stream": true,
		"store":  false,
	}

	if sys := strings.TrimSpace(llmCtx.SystemPrompt); sys != "" {
		payload["instructions"] = SanitizeSurrogates(llmCtx.SystemPrompt)
	}

	retention := CacheRetentionShort
	if opts != nil && opts.CacheRetention != "" {
		retention = opts.CacheRetention
	}
	if retention != CacheRetentionNone && opts != nil {
		if key := clampPromptCacheKey(opts.SessionID); key != "" {
			payload["prompt_cache_key"] = key
		}
	}

	desiredMax := model.MaxTokens
	if opts != nil && opts.MaxTokens != nil && *opts.MaxTokens > 0 {
		desiredMax = *opts.MaxTokens
	}
	if desiredMax > 0 {
		maxTokens := ClampMaxTokensToContext(model, llmCtx, desiredMax)
		if maxTokens < 16 {
			maxTokens = 16
		}
		payload["max_output_tokens"] = maxTokens
	}

	if opts != nil && opts.Temperature != nil {
		payload["temperature"] = *opts.Temperature
	}

	sortedTools := SortTools(llmCtx.Tools)
	if len(sortedTools) > 0 {
		tools := make([]map[string]any, 0, len(sortedTools))
		for _, t := range sortedTools {
			params := t.Parameters
			if params == nil {
				params = map[string]any{"type": "object", "properties": map[string]any{}}
			}
			tools = append(tools, map[string]any{
				"type":        "function",
				"name":        t.Name,
				"description": SanitizeSurrogates(t.Description),
				"parameters":  params,
			})
		}
		payload["tools"] = tools
	}

	if opts != nil && opts.ToolChoice != "" {
		payload["tool_choice"] = string(opts.ToolChoice)
	}

	if model.Reasoning && opts != nil && opts.Reasoning != "" {
		if opts.Reasoning == ThinkingOff {
			payload["reasoning"] = map[string]any{"effort": "none"}
		} else if eff := mapOpenAIReasoningEffort(opts.Reasoning); eff != "" {
			payload["reasoning"] = map[string]any{
				"effort":  eff,
				"summary": "auto",
			}
			payload["include"] = []string{"reasoning.encrypted_content"}
		}
	}

	return payload
}

func convertResponsesInputItems(messages []Message) []map[string]any {
	items := make([]map[string]any, 0, len(messages))

	for i, msg := range messages {
		switch msg.Role {
		case "system":
			if text := strings.TrimSpace(msg.PlainText()); text != "" {
				items = append(items, map[string]any{
					"role":    "developer",
					"content": SanitizeSurrogates(text),
				})
			}

		case "user":
			parts := make([]map[string]any, 0, len(msg.Content))
			for _, b := range msg.Content {
				switch b.Type {
				case "text":
					parts = append(parts, map[string]any{
						"type": "input_text",
						"text": SanitizeSurrogates(b.Text),
					})
				case "image":
					parts = append(parts, map[string]any{
						"type":      "input_image",
						"detail":    "auto",
						"image_url": fmt.Sprintf("data:%s;base64,%s", b.MimeType, b.Data),
					})
				}
			}
			if len(parts) > 0 {
				items = append(items, map[string]any{
					"role":    "user",
					"content": parts,
				})
			}

		case "assistant":
			textIdx := 0
			for _, b := range msg.Content {
				switch b.Type {
				case "thinking":
					if b.ThinkingSignature != "" {
						var reasoningItem map[string]any
						if err := json.Unmarshal([]byte(b.ThinkingSignature), &reasoningItem); err == nil && reasoningItem != nil {
							items = append(items, reasoningItem)
						}
					}
				case "text":
					msgID := b.TextSignature
					if msgID == "" {
						msgID = fmt.Sprintf("msg_%d_%d", i, textIdx)
					}
					textIdx++
					items = append(items, map[string]any{
						"type":   "message",
						"role":   "assistant",
						"id":     msgID,
						"status": "completed",
						"content": []map[string]any{
							{
								"type":        "output_text",
								"text":        SanitizeSurrogates(b.Text),
								"annotations": []any{},
							},
						},
					})
				case "toolCall":
					callID := b.ID
					var itemID string
					if parts := strings.SplitN(b.ID, "|", 2); len(parts) == 2 {
						callID = parts[0]
						itemID = parts[1]
					}
					argsBytes, _ := json.Marshal(b.Arguments)
					if len(argsBytes) == 0 || string(argsBytes) == "null" {
						argsBytes = []byte("{}")
					}
					fc := map[string]any{
						"type":      "function_call",
						"call_id":   callID,
						"name":      b.Name,
						"arguments": string(argsBytes),
						"status":    "completed",
					}
					if itemID != "" {
						fc["id"] = itemID
					}
					items = append(items, fc)
				}
			}

		case "toolResult":
			callID := msg.ToolCallID
			if parts := strings.SplitN(callID, "|", 2); len(parts) == 2 {
				callID = parts[0]
			}
			items = append(items, map[string]any{
				"type":    "function_call_output",
				"call_id": callID,
				"output":  SanitizeSurrogates(msg.PlainText()),
			})
		}
	}

	return items
}

func parseResponsesUsage(raw map[string]any, model Model) *Usage {
	inputTokens, _ := jsonUint64(raw["input_tokens"])
	outputTokens, _ := jsonUint64(raw["output_tokens"])
	var cacheRead uint64
	if details, ok := raw["input_tokens_details"].(map[string]any); ok {
		if v, ok2 := jsonUint64(details["cached_tokens"]); ok2 {
			cacheRead = v
		}
	}
	var uncachedInput uint64
	if inputTokens > cacheRead {
		uncachedInput = inputTokens - cacheRead
	}
	u := &Usage{
		Input:       uncachedInput,
		Output:      outputTokens,
		CacheRead:   cacheRead,
		TotalTokens: uncachedInput + outputTokens + cacheRead,
	}
	CalculateCost(model, u)
	return u
}

type openResponsesSlot struct {
	kind         string // "text" | "thinking" | "toolCall"
	contentIndex int
	rawArgs      strings.Builder
}

// Stream executes an OpenAI Responses API streaming request with retries and SSE idle watchdog.
func (p *OpenAIResponsesProvider) Stream(ctx context.Context, model Model, llmCtx Context, opts *StreamOptions) *EventStream {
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

		isDeepSeek := strings.EqualFold(model.Provider, ProviderDeepSeek) || strings.Contains(strings.ToLower(model.BaseURL), "deepseek")
		payload := buildOpenAIResponsesPayload(model, llmCtx, opts)
		if opts != nil && opts.OnPayload != nil {
			opts.OnPayload(payload)
		}
		bodyBytes, err := json.Marshal(payload)
		if err != nil {
			fail(StopReasonError, fmt.Sprintf("failed to marshal OpenAI Responses payload: %v", err))
			return
		}

		url := openAIResponsesURL(model.BaseURL)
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
				errMsg := parseOpenAIHTTPError(resp.StatusCode, bodyStr)

				if attempt <= maxRetries && IsRetryableStatus(resp.StatusCode) && !nonRetryableLimitPattern.MatchString(bodyStr) {
					delay := RetryDelay(attempt, extractRetryAfterHeader(resp.Header), isDeepSeek)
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

			streamErr := p.consumeResponsesSSE(ctx, resp.Body, idleTimeout, model, &output, stream)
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

func (p *OpenAIResponsesProvider) consumeResponsesSSE(
	ctx context.Context,
	body io.ReadCloser,
	idleTimeout time.Duration,
	model Model,
	output *Message,
	stream *EventStream,
) error {
	slotsByOutputIdx := make(map[int]*openResponsesSlot)
	slotsByItemID := make(map[string]*openResponsesSlot)
	var currentSlot *openResponsesSlot
	sawTerminal := false

	findSlot := func(ev map[string]any) *openResponsesSlot {
		if itemID, ok := ev["item_id"].(string); ok && itemID != "" {
			if s, ok2 := slotsByItemID[itemID]; ok2 {
				return s
			}
		}
		if _, hasOutIdx := ev["output_index"]; hasOutIdx {
			outIdx := int(jsonNumber(ev["output_index"]))
			if s, ok := slotsByOutputIdx[outIdx]; ok {
				return s
			}
		}
		return currentSlot
	}

	reader := &idleTimeoutReader{ctx: ctx, rc: body, timeout: idleTimeout}
	err := ParseSSE(reader, func(eventName, data string) error {
		trimmed := strings.TrimSpace(data)
		if trimmed == "" || trimmed == "[DONE]" {
			return nil
		}

		var ev map[string]any
		if err := json.Unmarshal([]byte(trimmed), &ev); err != nil {
			repaired := RepairJSON(trimmed)
			if err2 := json.Unmarshal([]byte(repaired), &ev); err2 != nil {
				return fmt.Errorf("failed to parse OpenAI Responses SSE: %w", err)
			}
		}

		evType, _ := ev["type"].(string)
		if evType == "" {
			evType = eventName
		}

		switch evType {
		case "error":
			if msg, ok := ev["message"].(string); ok && msg != "" {
				return errors.New(msg)
			}
			return errors.New(trimmed)

		case "response.created":
			if respObj, ok := ev["response"].(map[string]any); ok {
				if rm, ok2 := respObj["model"].(string); ok2 && rm != "" && rm != model.ID {
					output.ResponseModel = rm
				}
			}

		case "response.output_item.added":
			item, ok := ev["item"].(map[string]any)
			if !ok {
				return nil
			}
			outIdx := int(jsonNumber(ev["output_index"]))
			itemID, _ := item["id"].(string)
			itemType, _ := item["type"].(string)

			switch itemType {
			case "reasoning":
				idx := len(output.Content)
				output.Content = append(output.Content, ThinkingBlock(""))
				slot := &openResponsesSlot{kind: "thinking", contentIndex: idx}
				slotsByOutputIdx[outIdx] = slot
				if itemID != "" {
					slotsByItemID[itemID] = slot
				}
				currentSlot = slot
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: idx, Partial: &cp})

			case "message":
				idx := len(output.Content)
				output.Content = append(output.Content, ContentBlock{Type: "text", TextSignature: itemID})
				slot := &openResponsesSlot{kind: "text", contentIndex: idx}
				slotsByOutputIdx[outIdx] = slot
				if itemID != "" {
					slotsByItemID[itemID] = slot
				}
				currentSlot = slot
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextStart, ContentIndex: idx, Partial: &cp})

			case "function_call":
				callID, _ := item["call_id"].(string)
				name, _ := item["name"].(string)
				combinedID := callID
				if itemID != "" && callID != "" {
					combinedID = callID + "|" + itemID
				} else if combinedID == "" {
					combinedID = itemID
				}
				idx := len(output.Content)
				output.Content = append(output.Content, ToolCallBlock(combinedID, name, map[string]any{}))
				slot := &openResponsesSlot{kind: "toolCall", contentIndex: idx}
				if initArgs, ok := item["arguments"].(string); ok && initArgs != "" {
					slot.rawArgs.WriteString(initArgs)
					output.Content[idx].Arguments = ParseStreamingJSON(initArgs)
				}
				slotsByOutputIdx[outIdx] = slot
				if itemID != "" {
					slotsByItemID[itemID] = slot
				}
				currentSlot = slot
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallStart, ContentIndex: idx, Partial: &cp})
			}

		case "response.reasoning_summary_text.delta", "response.reasoning_text.delta":
			delta, _ := ev["delta"].(string)
			if delta == "" {
				return nil
			}
			slot := findSlot(ev)
			if slot == nil || slot.kind != "thinking" {
				idx := len(output.Content)
				output.Content = append(output.Content, ThinkingBlock(""))
				slot = &openResponsesSlot{kind: "thinking", contentIndex: idx}
				currentSlot = slot
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingStart, ContentIndex: idx, Partial: &cp})
			}
			output.Content[slot.contentIndex].Thinking += delta
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventThinkingDelta, ContentIndex: slot.contentIndex, Delta: delta, Partial: &cp})

		case "response.output_text.delta", "response.refusal.delta":
			delta, _ := ev["delta"].(string)
			if delta == "" {
				return nil
			}
			slot := findSlot(ev)
			if slot == nil || slot.kind != "text" {
				idx := len(output.Content)
				output.Content = append(output.Content, TextBlock(""))
				slot = &openResponsesSlot{kind: "text", contentIndex: idx}
				currentSlot = slot
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextStart, ContentIndex: idx, Partial: &cp})
			}
			output.Content[slot.contentIndex].Text += delta
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventTextDelta, ContentIndex: slot.contentIndex, Delta: delta, Partial: &cp})

		case "response.function_call_arguments.delta":
			delta, _ := ev["delta"].(string)
			if delta == "" {
				return nil
			}
			slot := findSlot(ev)
			if slot == nil || slot.kind != "toolCall" {
				return nil
			}
			slot.rawArgs.WriteString(delta)
			output.Content[slot.contentIndex].Arguments = ParseStreamingJSON(slot.rawArgs.String())
			cp := output.Clone()
			stream.Push(StreamEvent{Type: EventToolCallDelta, ContentIndex: slot.contentIndex, Delta: delta, Partial: &cp})

		case "response.function_call_arguments.done":
			fullArgs, _ := ev["arguments"].(string)
			slot := findSlot(ev)
			if slot != nil && slot.kind == "toolCall" && fullArgs != "" {
				slot.rawArgs.Reset()
				slot.rawArgs.WriteString(fullArgs)
				if parsed, parseErr := ParseToolCallArguments(fullArgs); parseErr == nil {
					output.Content[slot.contentIndex].Arguments = parsed
				} else {
					output.Content[slot.contentIndex].Arguments = ParseStreamingJSON(fullArgs)
				}
			}

		case "response.output_item.done":
			outIdx := int(jsonNumber(ev["output_index"]))
			item, _ := ev["item"].(map[string]any)
			slot := findSlot(ev)
			if slot == nil {
				return nil
			}
			delete(slotsByOutputIdx, outIdx)
			if item != nil {
				if itemID, ok := item["id"].(string); ok && itemID != "" {
					delete(slotsByItemID, itemID)
				}
			}
			idx := slot.contentIndex
			switch slot.kind {
			case "thinking":
				if item != nil {
					if rawItem, err := json.Marshal(item); err == nil {
						output.Content[idx].ThinkingSignature = string(rawItem)
					}
					if output.Content[idx].Thinking == "" {
						if summary, ok := item["summary"].([]any); ok {
							var parts []string
							for _, s := range summary {
								if sm, ok2 := s.(map[string]any); ok2 {
									if txt, ok3 := sm["text"].(string); ok3 && txt != "" {
										parts = append(parts, txt)
									}
								}
							}
							output.Content[idx].Thinking = strings.Join(parts, "\n\n")
						}
					}
				}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventThinkingEnd, ContentIndex: idx, Content: output.Content[idx].Thinking, Partial: &cp})

			case "text":
				if output.Content[idx].Text == "" && item != nil {
					if contentArr, ok := item["content"].([]any); ok {
						var parts []string
						for _, c := range contentArr {
							if cm, ok2 := c.(map[string]any); ok2 {
								if txt, ok3 := cm["text"].(string); ok3 && txt != "" {
									parts = append(parts, txt)
								}
							}
						}
						output.Content[idx].Text = strings.Join(parts, "")
					}
				}
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventTextEnd, ContentIndex: idx, Content: output.Content[idx].Text, Partial: &cp})

			case "toolCall":
				raw := slot.rawArgs.String()
				if raw == "" && item != nil {
					raw, _ = item["arguments"].(string)
				}
				if raw != "" {
					if parsed, parseErr := ParseToolCallArguments(raw); parseErr == nil {
						output.Content[idx].Arguments = parsed
					} else {
						output.Content[idx].Arguments = ParseStreamingJSON(raw)
					}
				}
				tcCopy := output.Content[idx]
				tcCopy.Arguments = cloneMap(tcCopy.Arguments)
				cp := output.Clone()
				stream.Push(StreamEvent{Type: EventToolCallEnd, ContentIndex: idx, ToolCall: &tcCopy, Partial: &cp})
			}

		case "response.completed", "response.incomplete", "response.failed":
			sawTerminal = true
			respObj, _ := ev["response"].(map[string]any)
			if respObj != nil {
				if rm, ok := respObj["model"].(string); ok && rm != "" && rm != model.ID {
					output.ResponseModel = rm
				}
				if u, ok := respObj["usage"].(map[string]any); ok {
					output.Usage = parseResponsesUsage(u, model)
				}
			}
			switch evType {
			case "response.completed":
				if len(output.ToolCalls()) > 0 {
					output.StopReason = StopReasonToolUse
				} else {
					output.StopReason = StopReasonStop
				}
			case "response.incomplete":
				var reason string
				if respObj != nil {
					if inc, ok := respObj["incomplete_details"].(map[string]any); ok {
						reason, _ = inc["reason"].(string)
					}
				}
				if reason == "max_output_tokens" {
					output.StopReason = StopReasonLength
				} else {
					output.StopReason = StopReasonError
					if reason != "" {
						output.ErrorMessage = "Response incomplete: " + reason
					} else {
						output.ErrorMessage = "Response incomplete"
					}
				}
			case "response.failed":
				output.StopReason = StopReasonError
				errMsg := "OpenAI response failed"
				if respObj != nil {
					if errObj, ok := respObj["error"].(map[string]any); ok {
						if m, ok2 := errObj["message"].(string); ok2 && m != "" {
							errMsg = m
						}
					}
				}
				output.ErrorMessage = errMsg
			}
		}

		return nil
	})
	if err != nil {
		return err
	}
	if !sawTerminal {
		return errors.New("stream ended before a terminal response event")
	}
	return nil
}
