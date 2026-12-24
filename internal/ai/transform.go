package ai

import (
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

const (
	nonVisionUserImagePlaceholder = "(image omitted: model does not support images)"
	nonVisionToolImagePlaceholder = "(tool image omitted: model does not support images)"
)

func isHighSurrogate(code uint16) bool { return code >= 0xD800 && code <= 0xDBFF }
func isLowSurrogate(code uint16) bool  { return code >= 0xDC00 && code <= 0xDFFF }

func parseHex4Bytes(b []byte) (uint16, bool) {
	if len(b) < 4 {
		return 0, false
	}
	v, err := strconv.ParseUint(string(b[:4]), 16, 16)
	if err != nil {
		return 0, false
	}
	return uint16(v), true
}

// SanitizeSurrogates strips unpaired escaped UTF-16 surrogate sequences (\uD800-\uDFFF)
// while preserving valid surrogate pairs, even-escaped backslashes, and valid UTF-8 text.
// Any invalid UTF-8 byte sequences are also cleaned to valid UTF-8.
func SanitizeSurrogates(text string) string {
	if !utf8.ValidString(text) {
		text = strings.ToValidUTF8(text, "")
	}
	if !strings.Contains(text, `\u`) {
		return text
	}

	b := []byte(text)
	var out strings.Builder
	out.Grow(len(b))

	for i := 0; i < len(b); {
		if b[i] == '\\' {
			startSlashes := i
			for i < len(b) && b[i] == '\\' {
				i++
			}
			slashCount := i - startSlashes
			if slashCount%2 == 1 && i+5 <= len(b) && b[i] == 'u' {
				if code, ok := parseHex4Bytes(b[i+1 : i+5]); ok {
					if isHighSurrogate(code) {
						nextPos := i + 5
						if nextPos+6 <= len(b) && b[nextPos] == '\\' && b[nextPos+1] == 'u' {
							if low, ok2 := parseHex4Bytes(b[nextPos+2 : nextPos+6]); ok2 && isLowSurrogate(low) {
								out.Write(b[startSlashes : nextPos+6])
								i = nextPos + 6
								continue
							}
						}
						// Unpaired high surrogate: keep any even prefix backslashes, drop \uXXXX
						out.Write(b[startSlashes : i-1])
						i += 5
						continue
					}
					if isLowSurrogate(code) {
						// Unpaired low surrogate: keep any even prefix backslashes, drop \uXXXX
						out.Write(b[startSlashes : i-1])
						i += 5
						continue
					}
				}
			}
			out.Write(b[startSlashes:i])
			continue
		}

		r, size := utf8.DecodeRune(b[i:])
		out.WriteRune(r)
		i += size
	}
	return out.String()
}

func sanitizeAnyStrings(v any) any {
	switch tv := v.(type) {
	case string:
		return SanitizeSurrogates(tv)
	case map[string]any:
		out := make(map[string]any, len(tv))
		for k, val := range tv {
			out[SanitizeSurrogates(k)] = sanitizeAnyStrings(val)
		}
		return out
	case []any:
		out := make([]any, len(tv))
		for i, elem := range tv {
			out[i] = sanitizeAnyStrings(elem)
		}
		return out
	default:
		return v
	}
}

func modelSupportsImages(m Model) bool {
	if len(m.Input) == 0 {
		return true
	}
	for _, mod := range m.Input {
		if strings.EqualFold(mod, "image") {
			return true
		}
	}
	return false
}

func downgradeImages(blocks []ContentBlock, placeholder string) []ContentBlock {
	out := make([]ContentBlock, 0, len(blocks))
	prevPlaceholder := false
	for _, b := range blocks {
		if b.Type == "image" {
			if !prevPlaceholder {
				out = append(out, TextBlock(placeholder))
			}
			prevPlaceholder = true
			continue
		}
		if b.Type == "text" {
			prevPlaceholder = b.Text == placeholder
		} else {
			prevPlaceholder = false
		}
		out = append(out, b)
	}
	return out
}

// TransformMessages normalizes a conversation transcript for the target model:
//   - strips cross-model thinking blocks and model-specific signatures
//   - strips unpaired UTF-16 surrogate sequences
//   - downgrades images when target does not support image input
//   - drops errored or aborted assistant turns
//   - synthesizes error toolResult messages for orphaned tool calls
//   - defers intervening system messages until pending tool results complete
func TransformMessages(messages []Message, target Model) []Message {
	supportsImages := modelSupportsImages(target)

	// Pass 1: clone, sanitize surrogates, downgrade unsupported images, strip cross-model thinking/signatures.
	firstPass := make([]Message, 0, len(messages))
	for _, orig := range messages {
		msg := orig.Clone()

		switch msg.Role {
		case "user", "system":
			if !supportsImages {
				msg.Content = downgradeImages(msg.Content, nonVisionUserImagePlaceholder)
			}
			for i := range msg.Content {
				if msg.Content[i].Type == "text" {
					msg.Content[i].Text = SanitizeSurrogates(msg.Content[i].Text)
				}
			}
		case "toolResult":
			if !supportsImages {
				msg.Content = downgradeImages(msg.Content, nonVisionToolImagePlaceholder)
			}
			for i := range msg.Content {
				if msg.Content[i].Type == "text" {
					msg.Content[i].Text = SanitizeSurrogates(msg.Content[i].Text)
				}
			}
		case "assistant":
			isSameModel := msg.Provider == target.Provider && msg.API == target.API && msg.Model == target.ID
			filtered := make([]ContentBlock, 0, len(msg.Content))
			for _, b := range msg.Content {
				switch b.Type {
				case "thinking":
					if !isSameModel {
						continue
					}
					b.Thinking = SanitizeSurrogates(b.Thinking)
					if b.Redacted || b.ThinkingSignature != "" || strings.TrimSpace(b.Thinking) != "" {
						filtered = append(filtered, b)
					}
				case "text":
					b.Text = SanitizeSurrogates(b.Text)
					if !isSameModel {
						b.TextSignature = ""
					}
					filtered = append(filtered, b)
				case "toolCall":
					if !isSameModel {
						b.ThoughtSignature = ""
					}
					if b.Arguments != nil {
						if sanitized, ok := sanitizeAnyStrings(b.Arguments).(map[string]any); ok {
							b.Arguments = sanitized
						}
					}
					filtered = append(filtered, b)
				default:
					filtered = append(filtered, b)
				}
			}
			msg.Content = filtered
		}

		firstPass = append(firstPass, msg)
	}

	// Pass 2: drop errored/aborted assistants, synthesize orphaned tool results, hold intervening system messages.
	result := make([]Message, 0, len(firstPass))
	var pendingCalls []ContentBlock
	existingResults := make(map[string]struct{})
	var heldSystem []Message

	closePending := func() {
		if len(pendingCalls) > 0 {
			now := time.Now().UnixMilli()
			for _, tc := range pendingCalls {
				if _, ok := existingResults[tc.ID]; !ok {
					result = append(result, Message{
						Role:       "toolResult",
						ToolCallID: tc.ID,
						ToolName:   tc.Name,
						Content:    []ContentBlock{TextBlock("No result provided")},
						IsError:    true,
						Timestamp:  now,
					})
				}
			}
			pendingCalls = pendingCalls[:0]
			clear(existingResults)
		}
		if len(heldSystem) > 0 {
			result = append(result, heldSystem...)
			heldSystem = heldSystem[:0]
		}
	}

	for _, msg := range firstPass {
		switch msg.Role {
		case "assistant":
			closePending()
			if msg.StopReason == StopReasonError || msg.StopReason == StopReasonAborted {
				continue
			}
			tcs := msg.ToolCalls()
			if len(tcs) > 0 {
				pendingCalls = append(pendingCalls[:0], tcs...)
				clear(existingResults)
			}
			result = append(result, msg)
		case "toolResult":
			existingResults[msg.ToolCallID] = struct{}{}
			result = append(result, msg)
		case "system":
			if len(pendingCalls) > 0 {
				heldSystem = append(heldSystem, msg)
			} else {
				result = append(result, msg)
			}
		default: // "user" or other
			closePending()
			result = append(result, msg)
		}
	}

	closePending()
	return result
}

// SortTools returns a deterministically lexicographically sorted copy of tools by Name
// (tie-broken by Description) for stable prompt KV-cache prefixes.
func SortTools(tools []Tool) []Tool {
	if len(tools) == 0 {
		return nil
	}
	out := make([]Tool, len(tools))
	copy(out, tools)
	slices.SortStableFunc(out, func(a, b Tool) int {
		if c := strings.Compare(a.Name, b.Name); c != 0 {
			return c
		}
		return strings.Compare(a.Description, b.Description)
	})
	return out
}
