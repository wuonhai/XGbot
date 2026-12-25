package simdaccel

// IndexLiteral returns the index of the first instance of needle in haystack using
// Go 1.28 AVX2 first+last byte SIMD filtering, or -1 if needle is not present.
func IndexLiteral(haystack, needle []byte) int {
	return indexLiteral(haystack, needle)
}

// ContainsLiteral reports whether haystack contains needle using AVX2 SIMD.
func ContainsLiteral(haystack, needle []byte) bool {
	return indexLiteral(haystack, needle) >= 0
}

// CountLiteralLines counts how many newline-delimited lines in haystack contain needle.
// Zero heap allocations.
func CountLiteralLines(haystack, needle []byte) int {
	if len(needle) == 0 || len(haystack) == 0 {
		return 0
	}
	count := 0
	pos := 0
	for pos < len(haystack) {
		rel := indexLiteral(haystack[pos:], needle)
		if rel < 0 {
			break
		}
		count++
		// Advance to the next newline after the match so multiple hits on one line count once.
		matchEnd := pos + rel + len(needle)
		if matchEnd >= len(haystack) {
			break
		}
		nl := indexByte(haystack[matchEnd:], '\n')
		if nl < 0 {
			break
		}
		pos = matchEnd + nl + 1
	}
	return count
}
