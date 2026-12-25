package simdaccel

import "bytes"

var (
	sseDataPrefix  = []byte("data:")
	sseDoneToken   = []byte("[DONE]")
	contentKey     = []byte(`"content":"`)
	contentSpKey   = []byte(`"content": "`)
	reasoningKey   = []byte(`"reasoning_content":"`)
	reasoningSpKey = []byte(`"reasoning_content": "`)
	fenceTriple    = []byte("```")
)

// IndexByte finds the first occurrence of c in b using AVX2 SIMD.
func IndexByte(b []byte, c byte) int { return indexByte(b, c) }

// LastIndexByte finds the last occurrence of c in b using AVX2 SIMD.
func LastIndexByte(b []byte, c byte) int { return lastIndexByte(b, c) }

// ParseSSEDataLine extracts the trimmed payload of an SSE `data: ...` line with 0 allocations.
func ParseSSEDataLine(line []byte) (payload []byte, isDone bool, ok bool) {
	line = bytes.TrimSpace(line)
	if len(line) < 5 || !bytes.HasPrefix(line, sseDataPrefix) {
		return nil, false, false
	}
	p := bytes.TrimSpace(line[5:])
	if bytes.Equal(p, sseDoneToken) {
		return nil, true, true
	}
	return p, false, true
}

// extractJSONStringValue scans from the opening content byte (after `"`) until the unescaped closing `"`.
// Returns raw JSON-escaped slice (0 allocations).
func extractJSONStringValue(b []byte, start int) ([]byte, bool) {
	i := start
	for i < len(b) {
		rel := indexByte(b[i:], '"')
		if rel < 0 {
			return nil, false
		}
		q := i + rel
		// Count preceding backslashes to distinguish escaped \" from real closing quote.
		bs := 0
		for k := q - 1; k >= start && b[k] == '\\'; k-- {
			bs++
		}
		if bs%2 == 0 {
			return b[start:q], true
		}
		i = q + 1
	}
	return nil, false
}

// ExtractOpenAIDelta fast-scans an OpenAI/DeepSeek SSE JSON chunk for `content` and
// `reasoning_content` raw string values using AVX2 substring + quote scanning with 0 allocations.
func ExtractOpenAIDelta(chunk []byte) (content []byte, reasoning []byte, ok bool) {
	if idx := indexLiteral(chunk, contentKey); idx >= 0 {
		if val, found := extractJSONStringValue(chunk, idx+len(contentKey)); found {
			content = val
			ok = true
		}
	} else if idx := indexLiteral(chunk, contentSpKey); idx >= 0 {
		if val, found := extractJSONStringValue(chunk, idx+len(contentSpKey)); found {
			content = val
			ok = true
		}
	}
	if idx := indexLiteral(chunk, reasoningKey); idx >= 0 {
		if val, found := extractJSONStringValue(chunk, idx+len(reasoningKey)); found {
			reasoning = val
			ok = true
		}
	} else if idx := indexLiteral(chunk, reasoningSpKey); idx >= 0 {
		if val, found := extractJSONStringValue(chunk, idx+len(reasoningSpKey)); found {
			reasoning = val
			ok = true
		}
	}
	return content, reasoning, ok
}

// FindLastFencedJSON scans BACKWARDS using AVX2 LastIndexByte to locate the final
// ```json ... ``` (or ``` ... ```) fenced JSON object. Scanning backwards defeats prompt
// injection planted earlier in untrusted Worker outputs. Zero heap allocations.
func FindLastFencedJSON(text []byte) ([]byte, bool) {
	endSearch := len(text)
	for endSearch >= 6 {
		// Find closing ``` backwards via AVX2.
		closeTick := lastIndexByte(text[:endSearch], '`')
		if closeTick < 2 {
			return nil, false
		}
		if text[closeTick-1] != '`' || text[closeTick-2] != '`' {
			endSearch = closeTick
			continue
		}
		closeStart := closeTick - 2

		// Find matching opening ``` backwards before closeStart.
		openSearch := closeStart
		for openSearch >= 3 {
			openTick := lastIndexByte(text[:openSearch], '`')
			if openTick < 2 {
				return nil, false
			}
			if text[openTick-1] != '`' || text[openTick-2] != '`' {
				openSearch = openTick
				continue
			}
			// Opening fence is text[openTick-2 : openTick+1]. Skip optional language tag until newline.
			bodyStart := openTick + 1
			nl := indexByte(text[bodyStart:closeStart], '\n')
			if nl >= 0 {
				bodyStart += nl + 1
			}
			body := bytes.TrimSpace(text[bodyStart:closeStart])
			if len(body) >= 2 && body[0] == '{' && body[len(body)-1] == '}' {
				return body, true
			}
			// Not a JSON object; continue scanning backwards past this opening fence.
			endSearch = openTick - 2
			break
		}
		if openSearch < 3 {
			return nil, false
		}
	}
	return nil, false
}

// FindLastFencedJSONString is a zero-copy string wrapper around FindLastFencedJSON.
func FindLastFencedJSONString(text string) (string, bool) {
	b, ok := FindLastFencedJSON(stringBytes(text))
	if !ok {
		return "", false
	}
	return string(b), true
}
