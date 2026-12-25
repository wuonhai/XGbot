package simdaccel

import (
	"bytes"
	"encoding/json"
	"net/url"
	"strings"
	"sync"
)

var (
	redactedTokenBytes       = []byte(RedactedToken)
	bearerRedactedTokenBytes = []byte("Bearer " + RedactedToken)
	redactBufPool            = sync.Pool{
		New: func() any {
			b := make([]byte, 0, 1024)
			return &b
		},
	}
)

func isWordByte(c byte) bool {
	return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_'
}

func isSKTokenByte(c byte) bool {
	return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_' || c == '-'
}

func isBearerTokenByte(c byte) bool {
	return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-'
}

func isAlnum(c byte) bool {
	return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
}

func isUpperAlnum(c byte) bool {
	return (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
}

func isASCIIWhitespace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f' || c == '\v'
}

// matchGenericSecretAt checks whether b has a generic secret token anchored at trigger position idx.
// Returns (start, end, isBearer, matched).
func matchGenericSecretAt(b []byte, idx int) (int, int, bool, bool) {
	c := b[idx]
	switch c {
	case '-':
		// sk-[A-Za-z0-9_-]{16,}\b
		if idx >= 2 && b[idx-2] == 's' && b[idx-1] == 'k' {
			start := idx - 2
			if start == 0 || !isWordByte(b[start-1]) {
				end := idx + 1
				for end < len(b) && isSKTokenByte(b[end]) {
					end++
				}
				if end-(idx+1) >= 16 && (end == len(b) || !isWordByte(b[end])) {
					return start, end, false, true
				}
			}
		}
		// xox[baprs]-[A-Za-z0-9-]{10,}
		if idx >= 4 && b[idx-4] == 'x' && b[idx-3] == 'o' && b[idx-2] == 'x' {
			ch := b[idx-1]
			if ch == 'b' || ch == 'a' || ch == 'p' || ch == 'r' || ch == 's' {
				start := idx - 4
				if start == 0 || !isWordByte(b[start-1]) {
					end := idx + 1
					for end < len(b) && (isAlnum(b[end]) || b[end] == '-') {
						end++
					}
					if end-(idx+1) >= 10 {
						return start, end, false, true
					}
				}
			}
		}
	case '_':
		// gh[pousr]_[A-Za-z0-9]{20,}
		if idx >= 3 && b[idx-3] == 'g' && b[idx-2] == 'h' {
			ch := b[idx-1]
			if ch == 'p' || ch == 'o' || ch == 'u' || ch == 's' || ch == 'r' {
				start := idx - 3
				if start == 0 || !isWordByte(b[start-1]) {
					end := idx + 1
					for end < len(b) && isAlnum(b[end]) {
						end++
					}
					if end-(idx+1) >= 20 {
						return start, end, false, true
					}
				}
			}
		}
		// github_pat_[A-Za-z0-9_]{20,}
		if idx >= 10 && string(b[idx-10:idx+1]) == "github_pat_" {
			start := idx - 10
			if start == 0 || !isWordByte(b[start-1]) {
				end := idx + 1
				for end < len(b) && (isAlnum(b[end]) || b[end] == '_') {
					end++
				}
				if end-(idx+1) >= 20 {
					return start, end, false, true
				}
			}
		}
	case 'A':
		// AKIA[0-9A-Z]{16}
		if idx+20 <= len(b) && b[idx+1] == 'K' && b[idx+2] == 'I' && b[idx+3] == 'A' {
			if idx == 0 || !isWordByte(b[idx-1]) {
				ok := true
				for k := idx + 4; k < idx+20; k++ {
					if !isUpperAlnum(b[k]) {
						ok = false
						break
					}
				}
				if ok && (idx+20 == len(b) || !isWordByte(b[idx+20])) {
					return idx, idx + 20, false, true
				}
			}
		}
		// AIza[0-9A-Za-z_-]{30,}
		if idx+34 <= len(b) && b[idx+1] == 'I' && b[idx+2] == 'z' && b[idx+3] == 'a' {
			if idx == 0 || !isWordByte(b[idx-1]) {
				end := idx + 4
				for end < len(b) && isSKTokenByte(b[end]) {
					end++
				}
				if end-(idx+4) >= 30 {
					return idx, end, false, true
				}
			}
		}
	case 'B', 'b':
		// (?i)(bearer\s+)[A-Za-z0-9._-]{20,}
		if idx+7 < len(b) &&
			(b[idx+1]|0x20) == 'e' &&
			(b[idx+2]|0x20) == 'a' &&
			(b[idx+3]|0x20) == 'r' &&
			(b[idx+4]|0x20) == 'e' &&
			(b[idx+5]|0x20) == 'r' &&
			isASCIIWhitespace(b[idx+6]) {
			tokStart := idx + 7
			for tokStart < len(b) && isASCIIWhitespace(b[tokStart]) {
				tokStart++
			}
			tokEnd := tokStart
			for tokEnd < len(b) && isBearerTokenByte(b[tokEnd]) {
				tokEnd++
			}
			if tokEnd-tokStart >= 20 {
				return idx, tokEnd, true, true
			}
		}
	}
	return 0, 0, false, false
}

// RedactGenericAppend scans src using AVX2 SIMD trigger filtering and appends the redacted
// output to dst. Returns (out, changed). Zero heap allocations when dst has enough capacity.
func RedactGenericAppend(dst, src []byte) ([]byte, bool) {
	if len(src) == 0 {
		return dst, false
	}
	cursor := 0
	scan := 0
	changed := false
	for scan < len(src) {
		rel := findSecretTrigger(src[scan:])
		if rel < 0 {
			break
		}
		idx := scan + rel
		start, end, isBearer, ok := matchGenericSecretAt(src, idx)
		if !ok || start < cursor {
			scan = idx + 1
			continue
		}
		changed = true
		dst = append(dst, src[cursor:start]...)
		if isBearer {
			dst = append(dst, bearerRedactedTokenBytes...)
		} else {
			dst = append(dst, redactedTokenBytes...)
		}
		cursor = end
		scan = end
	}
	if !changed {
		return append(dst, src...), false
	}
	dst = append(dst, src[cursor:]...)
	return dst, true
}

// replaceLiteralAppend replaces all occurrences of needle in src with repl, appending to dst.
func replaceLiteralAppend(dst, src, needle, repl []byte) ([]byte, bool) {
	if len(needle) == 0 || len(src) < len(needle) {
		return append(dst, src...), false
	}
	pos := indexLiteral(src, needle)
	if pos < 0 {
		return append(dst, src...), false
	}
	cursor := 0
	for {
		dst = append(dst, src[cursor:cursor+pos]...)
		dst = append(dst, repl...)
		cursor += pos + len(needle)
		if cursor >= len(src) {
			break
		}
		pos = indexLiteral(src[cursor:], needle)
		if pos < 0 {
			dst = append(dst, src[cursor:]...)
			break
		}
	}
	return dst, true
}

// RedactSecretsAppend redacts explicit secrets and generic tokens from src into dst.
// When secrets is empty and dst has sufficient capacity, this performs 0 heap allocations.
func RedactSecretsAppend(dst, src []byte, secrets []string) ([]byte, bool) {
	if len(src) == 0 {
		return dst, false
	}
	if len(secrets) == 0 {
		return RedactGenericAppend(dst, src)
	}

	cur := src
	changed := false
	var tmpA, tmpB []byte
	for _, s := range secrets {
		s = strings.TrimSpace(s)
		if len(s) < 8 {
			continue
		}
		nb := stringBytes(s)
		if indexLiteral(cur, nb) >= 0 {
			tmpA = tmpA[:0]
			tmpA, _ = replaceLiteralAppend(tmpA, cur, nb, redactedTokenBytes)
			cur = tmpA
			tmpA, tmpB = tmpB, tmpA
			changed = true
		}
		if enc, err := json.Marshal(s); err == nil && len(enc) > 2 {
			escaped := enc[1 : len(enc)-1]
			if !bytes.Equal(escaped, nb) && indexLiteral(cur, escaped) >= 0 {
				tmpA = tmpA[:0]
				tmpA, _ = replaceLiteralAppend(tmpA, cur, escaped, redactedTokenBytes)
				cur = tmpA
				tmpA, tmpB = tmpB, tmpA
				changed = true
			}
		}
		if urlEsc := url.QueryEscape(s); urlEsc != s {
			ub := stringBytes(urlEsc)
			if indexLiteral(cur, ub) >= 0 {
				tmpA = tmpA[:0]
				tmpA, _ = replaceLiteralAppend(tmpA, cur, ub, redactedTokenBytes)
				cur = tmpA
				tmpA, tmpB = tmpB, tmpA
				changed = true
			}
		}
	}

	out, genChanged := RedactGenericAppend(dst, cur)
	return out, changed || genChanged
}

// RedactSecrets redacts explicit secrets (plaintext, JSON-escaped, URL-encoded) and generic
// sk-*/ghp_*/AKIA/AIza/xox*-/Bearer tokens using Go 1.28 AVX2 SIMD pre-filtering.
// Clean inputs return text directly with 0 heap allocations.
func RedactSecrets(text string, secrets []string) string {
	if text == "" {
		return text
	}
	src := stringBytes(text)

	// Fast zero-alloc check: if no explicit secrets and no AVX2 trigger byte, return immediately.
	if len(secrets) == 0 {
		if findSecretTrigger(src) < 0 {
			return text
		}
		bufPtr := redactBufPool.Get().(*[]byte)
		buf := (*bufPtr)[:0]
		out, changed := RedactGenericAppend(buf, src)
		var res string
		if changed {
			res = string(out)
		} else {
			res = text
		}
		if cap(out) <= 64*1024 {
			*bufPtr = out[:0]
			redactBufPool.Put(bufPtr)
		}
		return res
	}

	// Check if any explicit secret or generic trigger exists before allocating.
	anyExplicit := false
	for _, s := range secrets {
		s = strings.TrimSpace(s)
		if len(s) < 8 {
			continue
		}
		if indexLiteral(src, stringBytes(s)) >= 0 {
			anyExplicit = true
			break
		}
		if strings.ContainsAny(s, "\"\\\n\r\t<&>+/% ") {
			anyExplicit = true
			break
		}
	}
	if !anyExplicit && findSecretTrigger(src) < 0 {
		return text
	}

	bufPtr := redactBufPool.Get().(*[]byte)
	buf := (*bufPtr)[:0]
	out, changed := RedactSecretsAppend(buf, src, secrets)
	var res string
	if changed {
		res = string(out)
	} else {
		res = text
	}
	if cap(out) <= 64*1024 {
		*bufPtr = out[:0]
		redactBufPool.Put(bufPtr)
	}
	return res
}
