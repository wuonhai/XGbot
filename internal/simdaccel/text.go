package simdaccel

import "unicode/utf8"

// IsAllASCII reports whether all bytes in b are < 0x80 using AVX2 256-bit vectors.
func IsAllASCII(b []byte) bool { return isAllASCII(b) }

// IsAllASCIIString reports whether all bytes in s are < 0x80 with 0 allocations.
func IsAllASCIIString(s string) bool { return isAllASCII(stringBytes(s)) }

// CountUTF8Runes counts UTF-8 code points using AVX2 continuation-byte counting.
func CountUTF8Runes(b []byte) int { return countUTF8Runes(b) }

// CountUTF8RunesString counts UTF-8 code points in s with 0 allocations.
func CountUTF8RunesString(s string) int { return countUTF8Runes(stringBytes(s)) }

// CountNonASCIIBytes counts bytes >= 0x80 using AVX2 256-bit vectors.
func CountNonASCIIBytes(b []byte) int { return countNonASCIIBytes(b) }

// EstimateTokens computes a fast, allocation-free token estimate tuned for mixed English/CJK text.
// Pure-ASCII inputs take the AVX2 fast path (~4 bytes/token); CJK/non-ASCII bytes (~3 bytes/char)
// are weighted at ~1.5 chars per token.
func EstimateTokens(s string) int {
	n := len(s)
	if n == 0 {
		return 0
	}
	b := stringBytes(s)
	nonASCII := countNonASCIIBytes(b)
	if nonASCII == 0 {
		t := (n + 3) / 4
		if t < 1 {
			return 1
		}
		return t
	}
	asciiBytes := n - nonASCII
	// CJK UTF-8 is 3 bytes/char and ~1.5 chars/token => ~2 bytes/token (nonASCII/2).
	t := (asciiBytes + 3)/4 + (nonASCII + 1)/2
	if t < 1 {
		return 1
	}
	return t
}

func isCJKUnified(r rune) bool {
	return (r >= 0x4E00 && r <= 0x9FFF) ||
		(r >= 0x3400 && r <= 0x4DBF) ||
		(r >= 0xF900 && r <= 0xFAFF)
}

const hexDigits = "0123456789abcdef"

// BuildCJKCharsColumnAppend appends space-separated `uXXXX` ASCII tokens for every CJK rune in src
// into dst. Pure-ASCII 32-byte spans are skipped at AVX2 speed.
func BuildCJKCharsColumnAppend(dst, src []byte) []byte {
	if len(src) == 0 || isAllASCII(src) {
		return dst
	}
	i := 0
	for i < len(src) {
		if src[i] < 0x80 {
			// Skip contiguous ASCII quickly; check 32-byte chunks when available.
			if i+32 <= len(src) && isAllASCII(src[i:i+32]) {
				i += 32
				continue
			}
			i++
			continue
		}
		r, sz := utf8.DecodeRune(src[i:])
		i += sz
		if isCJKUnified(r) {
			if len(dst) > 0 && dst[len(dst)-1] != ' ' {
				dst = append(dst, ' ')
			}
			dst = append(dst,
				'u',
				hexDigits[(r>>12)&0xF],
				hexDigits[(r>>8)&0xF],
				hexDigits[(r>>4)&0xF],
				hexDigits[r&0xF],
			)
		}
	}
	return dst
}

// BuildCJKCharsColumn builds the CJK FTS5 `chars` inverted token string (space-separated `uXXXX`).
func BuildCJKCharsColumn(text string) string {
	src := stringBytes(text)
	if len(src) == 0 || isAllASCII(src) {
		return ""
	}
	buf := make([]byte, 0, len(src)/2)
	buf = BuildCJKCharsColumnAppend(buf, src)
	return string(buf)
}
