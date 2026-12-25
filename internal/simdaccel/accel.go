package simdaccel

import "unsafe"

// RedactedToken is the canonical mask emitted when redacting detected secrets.
const RedactedToken = "[REDACTED_SECRET]"

// stringBytes returns a zero-copy read-only byte view of s.
// Callers MUST NOT mutate the returned slice.
func stringBytes(s string) []byte {
	if len(s) == 0 {
		return nil
	}
	return unsafe.Slice(unsafe.StringData(s), len(s))
}

// findSecretTriggerScalar is the portable scalar reference for secret trigger scanning.
// Every generic secret pattern contains one of: '-', '_', 'A' (AKIA/AIza), 'B'/'b' (Bearer/bearer).
func findSecretTriggerScalar(b []byte) int {
	for i, c := range b {
		if c == '-' || c == '_' || c == 'A' || c == 'B' || c == 'b' {
			return i
		}
	}
	return -1
}

// isAllASCIIScalar is the portable scalar reference for pure-ASCII checking.
func isAllASCIIScalar(b []byte) bool {
	for _, c := range b {
		if c >= 0x80 {
			return false
		}
	}
	return true
}

// countUTF8RunesScalar counts UTF-8 code points by counting non-continuation bytes.
func countUTF8RunesScalar(b []byte) int {
	n := 0
	for _, c := range b {
		if (c & 0xC0) != 0x80 {
			n++
		}
	}
	return n
}

// countNonASCIIBytesScalar counts bytes with the high bit set (>= 0x80).
func countNonASCIIBytesScalar(b []byte) int {
	n := 0
	for _, c := range b {
		if c >= 0x80 {
			n++
		}
	}
	return n
}

// indexByteScalar finds the first occurrence of c in b, or -1.
func indexByteScalar(b []byte, c byte) int {
	for i, v := range b {
		if v == c {
			return i
		}
	}
	return -1
}

// lastIndexByteScalar finds the last occurrence of c in b, or -1.
func lastIndexByteScalar(b []byte, c byte) int {
	for i := len(b) - 1; i >= 0; i-- {
		if b[i] == c {
			return i
		}
	}
	return -1
}

// indexLiteralScalar is the portable scalar reference for literal substring search.
func indexLiteralScalar(haystack, needle []byte) int {
	n := len(needle)
	if n == 0 {
		return 0
	}
	if n > len(haystack) {
		return -1
	}
	if n == 1 {
		return indexByteScalar(haystack, needle[0])
	}
	first := needle[0]
	last := needle[n-1]
	limit := len(haystack) - n
	for i := 0; i <= limit; i++ {
		if haystack[i] == first && haystack[i+n-1] == last {
			match := true
			for j := 1; j < n-1; j++ {
				if haystack[i+j] != needle[j] {
					match = false
					break
				}
			}
			if match {
				return i
			}
		}
	}
	return -1
}
