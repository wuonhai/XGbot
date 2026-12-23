package tools

import (
	"fmt"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

const (
	DefaultMaxLines   = 2000
	DefaultMaxBytes   = 50 * 1024
	GrepMaxLineLength = 500
)

// TruncatedBy indicates which limit triggered truncation.
type TruncatedBy string

const (
	TruncatedByLines TruncatedBy = "lines"
	TruncatedByBytes TruncatedBy = "bytes"
)

// TruncationResult captures truncated output and metadata matching Pi's wire schema.
type TruncationResult struct {
	Content               string      `json:"content"`
	Truncated             bool        `json:"truncated"`
	TruncatedBy           TruncatedBy `json:"truncatedBy,omitempty"`
	TotalLines            int         `json:"totalLines"`
	TotalBytes            int         `json:"totalBytes"`
	OutputLines           int         `json:"outputLines"`
	OutputBytes           int         `json:"outputBytes"`
	LastLinePartial       bool        `json:"lastLinePartial"`
	FirstLineExceedsLimit bool        `json:"firstLineExceedsLimit"`
	MaxLines              int         `json:"maxLines"`
	MaxBytes              int         `json:"maxBytes"`
}

// FormatSize formats byte counts as B, KB, or MB.
func FormatSize(bytes int) string {
	if bytes < 0 {
		bytes = 0
	}
	if bytes < 1024 {
		return fmt.Sprintf("%dB", bytes)
	}
	if bytes < 1024*1024 {
		return fmt.Sprintf("%.1fKB", float64(bytes)/1024.0)
	}
	return fmt.Sprintf("%.1fMB", float64(bytes)/(1024.0*1024.0))
}

func splitLinesForCounting(content string) []string {
	if content == "" {
		return nil
	}
	lines := strings.Split(content, "\n")
	if strings.HasSuffix(content, "\n") {
		lines = lines[:len(lines)-1]
	}
	return lines
}

func isBlankLine(line string) bool {
	return strings.TrimSpace(line) == ""
}

// TruncateHead keeps the first maxLines lines or maxBytes bytes (whichever is hit first).
// Never returns partial lines; if the first line alone exceeds maxBytes, returns empty
// content with FirstLineExceedsLimit=true.
// Zero or negative maxLines/maxBytes use DefaultMaxLines/DefaultMaxBytes.
func TruncateHead(text string, maxLines, maxBytes int) TruncationResult {
	if maxLines <= 0 {
		maxLines = DefaultMaxLines
	}
	if maxBytes <= 0 {
		maxBytes = DefaultMaxBytes
	}

	totalBytes := len(text)
	lines := splitLinesForCounting(text)
	totalLines := len(lines)

	if totalLines <= maxLines && totalBytes <= maxBytes {
		return TruncationResult{
			Content:     text,
			Truncated:   false,
			TotalLines:  totalLines,
			TotalBytes:  totalBytes,
			OutputLines: totalLines,
			OutputBytes: totalBytes,
			MaxLines:    maxLines,
			MaxBytes:    maxBytes,
		}
	}

	if len(lines) > 0 && len(lines[0]) > maxBytes {
		return TruncationResult{
			Content:               "",
			Truncated:             true,
			TruncatedBy:           TruncatedByBytes,
			TotalLines:            totalLines,
			TotalBytes:            totalBytes,
			OutputLines:           0,
			OutputBytes:           0,
			FirstLineExceedsLimit: true,
			MaxLines:              maxLines,
			MaxBytes:              maxBytes,
		}
	}

	outLines := make([]string, 0, min(totalLines, maxLines))
	outBytes := 0
	truncatedBy := TruncatedByLines

	for i, line := range lines {
		if i >= maxLines {
			break
		}
		sep := 0
		if i > 0 {
			sep = 1
		}
		lineBytes := len(line) + sep
		if outBytes+lineBytes > maxBytes {
			truncatedBy = TruncatedByBytes
			break
		}
		outLines = append(outLines, line)
		outBytes += lineBytes
	}

	if len(outLines) >= maxLines && outBytes <= maxBytes {
		truncatedBy = TruncatedByLines
	}

	outContent := strings.Join(outLines, "\n")
	return TruncationResult{
		Content:     outContent,
		Truncated:   true,
		TruncatedBy: truncatedBy,
		TotalLines:  totalLines,
		TotalBytes:  totalBytes,
		OutputLines: len(outLines),
		OutputBytes: len(outContent),
		MaxLines:    maxLines,
		MaxBytes:    maxBytes,
	}
}

// TruncateTail keeps the last maxLines lines or maxBytes bytes (whichever is hit first).
// May return a UTF-8-safe partial first output line if the last non-blank line exceeds maxBytes.
// Zero or negative maxLines/maxBytes use DefaultMaxLines/DefaultMaxBytes.
func TruncateTail(text string, maxLines, maxBytes int) TruncationResult {
	if maxLines <= 0 {
		maxLines = DefaultMaxLines
	}
	if maxBytes <= 0 {
		maxBytes = DefaultMaxBytes
	}

	totalBytes := len(text)
	lines := splitLinesForCounting(text)
	totalLines := len(lines)

	if totalLines <= maxLines && totalBytes <= maxBytes {
		return TruncationResult{
			Content:     text,
			Truncated:   false,
			TotalLines:  totalLines,
			TotalBytes:  totalBytes,
			OutputLines: totalLines,
			OutputBytes: totalBytes,
			MaxLines:    maxLines,
			MaxBytes:    maxBytes,
		}
	}

	revLines := make([]string, 0, min(totalLines, maxLines))
	outBytes := 0
	truncatedBy := TruncatedByLines
	lastLinePartial := false

	for i := len(lines) - 1; i >= 0; i-- {
		if len(revLines) >= maxLines {
			break
		}
		line := lines[i]
		sep := 0
		if len(revLines) > 0 {
			sep = 1
		}
		lineBytes := len(line) + sep

		if outBytes+lineBytes > maxBytes {
			truncatedBy = TruncatedByBytes
			remaining := maxBytes - (outBytes + sep)
			if remaining < 0 {
				remaining = 0
			}
			allBlank := true
			for _, l := range revLines {
				if !isBlankLine(l) {
					allBlank = false
					break
				}
			}
			if len(revLines) == 0 || (!isBlankLine(line) && allBlank && remaining > 0) {
				partial := truncateStrToBytesFromEnd(line, remaining)
				revLines = append(revLines, partial)
				outBytes += len(partial) + sep
				lastLinePartial = true
			}
			break
		}

		revLines = append(revLines, line)
		outBytes += lineBytes
	}

	if len(revLines) >= maxLines && outBytes <= maxBytes {
		truncatedBy = TruncatedByLines
	}

	for l, r := 0, len(revLines)-1; l < r; l, r = l+1, r-1 {
		revLines[l], revLines[r] = revLines[r], revLines[l]
	}

	outContent := strings.Join(revLines, "\n")
	return TruncationResult{
		Content:         outContent,
		Truncated:       true,
		TruncatedBy:     truncatedBy,
		TotalLines:      totalLines,
		TotalBytes:      totalBytes,
		OutputLines:     len(revLines),
		OutputBytes:     len(outContent),
		LastLinePartial: lastLinePartial,
		MaxLines:        maxLines,
		MaxBytes:        maxBytes,
	}
}

func truncateStrToBytesFromEnd(s string, maxBytes int) string {
	if maxBytes <= 0 {
		return ""
	}
	if len(s) <= maxBytes {
		return s
	}
	start := len(s) - maxBytes
	for start < len(s) && !utf8.RuneStart(s[start]) {
		start++
	}
	return s[start:]
}

func utf16Len(r rune) int {
	if r >= 0x10000 {
		return 2
	}
	return 1
}

// SliceHead returns at most the first maxUnits UTF-16 code units of text on a valid UTF-8 boundary.
func SliceHead(text string, maxUnits int) string {
	if maxUnits <= 0 {
		return ""
	}
	units := 0
	end := 0
	for i, r := range text {
		u := utf16Len(r)
		if units+u > maxUnits {
			return text[:i]
		}
		units += u
		end = i + utf8.RuneLen(r)
	}
	return text[:end]
}

// SliceTail returns at most the last maxUnits UTF-16 code units of text on a valid UTF-8 boundary.
func SliceTail(text string, maxUnits int) string {
	if maxUnits <= 0 {
		return ""
	}
	units := 0
	start := len(text)
	for start > 0 {
		r, size := utf8.DecodeLastRuneInString(text[:start])
		u := utf16Len(r)
		if units+u > maxUnits {
			break
		}
		units += u
		start -= size
	}
	return text[start:]
}

// TruncateLine truncates a single line to maxChars UTF-16 code units without splitting
// UTF-8 runes or UTF-16 surrogate pairs, appending "... [truncated]" when truncated.
func TruncateLine(line string, maxChars int) (string, bool) {
	total := 0
	for _, r := range line {
		total += len(utf16.Encode([]rune{r}))
	}
	if total <= maxChars {
		return line, false
	}
	return SliceHead(line, maxChars) + "... [truncated]", true
}
