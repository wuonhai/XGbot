package ai

import (
	"encoding/json"
	"math"
	"net/http"
	"regexp"
	"unicode/utf16"
)

const (
	charsPerToken            = 3.5
	estimatedImageChars      = 4800
	contextSafetyTokens      = 4096
	contextSafetyRatio       = 0.15
	minOutputWithRatioMargin = 32_768
)

var overflowPatterns = []*regexp.Regexp{
	regexp.MustCompile(`(?i)prompt (?:is )?too long`),
	regexp.MustCompile(`(?i)prompt exceeds max length`),
	regexp.MustCompile(`(?i)(?:^|[^a-z0-9_])request_too_large(?:$|[^a-z0-9_])`),
	regexp.MustCompile(`(?i)decoded body exceeds \d+ bytes`),
	regexp.MustCompile(`(?i)input is too long for requested model`),
	regexp.MustCompile(`(?i)exceeds the context window`),
	regexp.MustCompile(`(?i)exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))?`),
	regexp.MustCompile(`(?i)context window exceeded`),
	regexp.MustCompile(`(?i)input token count.*exceeds the maximum`),
	regexp.MustCompile(`(?i)maximum prompt length is \d+`),
	regexp.MustCompile(`(?i)reduce the length of the messages`),
	regexp.MustCompile(`(?i)maximum context length is \d+ tokens`),
	regexp.MustCompile(`(?i)exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?`),
	regexp.MustCompile(`(?i)input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)`),
	regexp.MustCompile(`(?i)exceeds the limit of \d+`),
	regexp.MustCompile(`(?i)exceeds the available context size`),
	regexp.MustCompile(`(?i)greater than the context length`),
	regexp.MustCompile(`(?i)context window exceeds limit`),
	regexp.MustCompile(`(?i)exceeded model token limit`),
	regexp.MustCompile(`(?i)too large for model with \d+ maximum context length`),
	regexp.MustCompile(`(?i)prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?`),
	regexp.MustCompile(`(?i)model_context_window_exceeded`),
	regexp.MustCompile(`(?i)prompt too long; exceeded (?:max )?context length`),
	regexp.MustCompile(`(?i)range of input length should be`),
	regexp.MustCompile(`(?i)context[_ ]length[_ ]exceeded`),
	regexp.MustCompile(`(?i)too many tokens`),
	regexp.MustCompile(`(?i)token limit exceeded`),
	regexp.MustCompile(`(?i)^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))`),
}

var nonOverflowPatterns = []*regexp.Regexp{
	regexp.MustCompile(`(?i)^(Throttling error|Service unavailable):`),
	regexp.MustCompile(`(?i)rate limit`),
	regexp.MustCompile(`(?i)too many requests`),
}

func utf16Len(s string) int {
	n := 0
	for _, r := range s {
		r1, r2 := utf16.EncodeRune(r)
		if r1 == '\uFFFD' && r2 == '\uFFFD' {
			n++
		} else {
			n += 2
		}
	}
	return n
}

// EstimateTextTokens estimates token count for a text string using UTF-16 code units / 3.5.
func EstimateTextTokens(text string) uint64 {
	if text == "" {
		return 0
	}
	return uint64(math.Ceil(float64(utf16Len(text)) / charsPerToken))
}

// EstimateMessageTokens estimates token usage for a single Message.
func EstimateMessageTokens(m Message) uint64 {
	chars := 0
	for _, b := range m.Content {
		switch b.Type {
		case "text":
			chars += utf16Len(b.Text)
		case "thinking":
			chars += utf16Len(b.Thinking)
		case "image":
			chars += estimatedImageChars
		case "toolCall":
			chars += utf16Len(b.Name)
			if len(b.Arguments) > 0 {
				if raw, err := json.Marshal(b.Arguments); err == nil {
					chars += utf16Len(string(raw))
				}
			} else {
				chars += 2 // "{}"
			}
		}
	}
	if chars == 0 {
		return 0
	}
	return uint64(math.Ceil(float64(chars) / charsPerToken))
}

func usageContextTokens(u *Usage) uint64 {
	if u == nil {
		return 0
	}
	if u.TotalTokens > 0 {
		return u.TotalTokens
	}
	return u.Input + u.Output + u.CacheRead + u.CacheWrite
}

// EstimateContextTokens estimates total tokens in an LLM Context.
// When an assistant message carries real provider Usage, it anchors on the latest valid
// usage and adds estimated tokens for trailing messages; otherwise it estimates SystemPrompt,
// Tools, and all Messages.
func EstimateContextTokens(ctx Context) uint64 {
	var (
		hasPrefixTS  bool
		latestPrefTS int64
		lastUsageIdx = -1
		lastUsageTok uint64
	)

	for i, msg := range ctx.Messages {
		if msg.Role == "assistant" {
			usageApplies := !hasPrefixTS || msg.Timestamp >= latestPrefTS
			toks := usageContextTokens(msg.Usage)
			if usageApplies && msg.StopReason != StopReasonAborted && msg.StopReason != StopReasonError && toks > 0 {
				lastUsageIdx = i
				lastUsageTok = toks
			}
		}
		if !hasPrefixTS || msg.Timestamp > latestPrefTS {
			latestPrefTS = msg.Timestamp
			hasPrefixTS = true
		}
	}

	if lastUsageIdx >= 0 {
		total := lastUsageTok
		for _, msg := range ctx.Messages[lastUsageIdx+1:] {
			total += EstimateMessageTokens(msg)
		}
		return total
	}

	var total uint64
	if ctx.SystemPrompt != "" {
		total += EstimateTextTokens(ctx.SystemPrompt)
	}
	if len(ctx.Tools) > 0 {
		if raw, err := json.Marshal(ctx.Tools); err == nil {
			total += EstimateTextTokens(string(raw))
		}
	}
	for _, msg := range ctx.Messages {
		total += EstimateMessageTokens(msg)
	}
	return total
}

// IsContextOverflow reports whether an error message and/or HTTP status indicates
// that the request exceeded the model's context window.
func IsContextOverflow(errMsg string, status int) bool {
	if status == http.StatusRequestEntityTooLarge {
		return true
	}
	if errMsg == "" {
		return false
	}
	for _, p := range nonOverflowPatterns {
		if p.MatchString(errMsg) {
			return false
		}
	}
	for _, p := range overflowPatterns {
		if p.MatchString(errMsg) {
			return true
		}
	}
	return false
}

// ClampMaxTokensToContext clamps desired max output tokens to fit within model.ContextWindow
// given the estimated context size and safety margins.
func ClampMaxTokensToContext(model Model, ctx Context, desired uint64) uint64 {
	if desired == 0 {
		if model.MaxTokens > 0 {
			desired = model.MaxTokens
		} else {
			desired = 1
		}
	}
	if model.ContextWindow == 0 {
		return desired
	}

	window := int64(model.ContextWindow)
	input := int64(EstimateContextTokens(ctx))
	ratioMargin := int64(math.Ceil(float64(input) * contextSafetyRatio))
	margin := int64(contextSafetyTokens)
	if ratioMargin > margin {
		margin = ratioMargin
	}
	room := window - input - margin
	if room < minOutputWithRatioMargin {
		alt := window - input - contextSafetyTokens
		if alt < minOutputWithRatioMargin {
			room = alt
		} else {
			room = minOutputWithRatioMargin
		}
	}
	if room < 1 {
		room = 1
	}
	clamped := uint64(room)
	if desired < clamped {
		return desired
	}
	return clamped
}
