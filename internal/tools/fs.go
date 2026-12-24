package tools

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	defaultLsLimit   = 500
	defaultFindLimit = 1000
	defaultGrepLimit = 100
)

// --- Shared argument helpers ---

func stringArg(args map[string]any, key string) (string, bool) {
	if args == nil {
		return "", false
	}
	v, ok := args[key]
	if !ok || v == nil {
		return "", false
	}
	s, ok := v.(string)
	return s, ok
}

func boolArg(args map[string]any, key string) (bool, bool) {
	if args == nil {
		return false, false
	}
	v, ok := args[key]
	if !ok || v == nil {
		return false, false
	}
	b, ok := v.(bool)
	return b, ok
}

func floatArg(args map[string]any, key string) (float64, bool) {
	if args == nil {
		return 0, false
	}
	v, ok := args[key]
	if !ok || v == nil {
		return 0, false
	}
	switch n := v.(type) {
	case float64:
		if math.IsNaN(n) || math.IsInf(n, 0) {
			return 0, false
		}
		return n, true
	case float32:
		f := float64(n)
		if math.IsNaN(f) || math.IsInf(f, 0) {
			return 0, false
		}
		return f, true
	case int:
		return float64(n), true
	case int64:
		return float64(n), true
	case int32:
		return float64(n), true
	case uint:
		return float64(n), true
	case uint64:
		return float64(n), true
	case json.Number:
		f, err := n.Float64()
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return 0, false
		}
		return f, true
	default:
		return 0, false
	}
}

func checkCtxAborted(ctx context.Context) error {
	if ctx != nil && ctx.Err() != nil {
		return errors.New("Operation aborted")
	}
	return nil
}

func findExistingCandidate(candidates []PathCandidate) (PathCandidate, error) {
	if len(candidates) == 0 {
		return PathCandidate{}, errors.New("empty path candidates")
	}
	if len(candidates) == 1 {
		if _, err := os.Lstat(candidates[0].AbsolutePath); err != nil {
			return PathCandidate{}, err
		}
		return candidates[0], nil
	}
	var firstNotFound error
	for _, c := range candidates {
		_, err := os.Lstat(c.AbsolutePath)
		if err == nil {
			return c, nil
		}
		if os.IsNotExist(err) {
			if firstNotFound == nil {
				firstNotFound = err
			}
			continue
		}
		return PathCandidate{}, err
	}
	if firstNotFound != nil {
		return PathCandidate{}, firstNotFound
	}
	return PathCandidate{}, fmt.Errorf("ENOENT: no such file or directory, open '%s'", candidates[0].AbsolutePath)
}

// --- READ TOOL ---

// ReadToolDetails holds optional truncation details returned by read.
type ReadToolDetails struct {
	Truncation *TruncationResult `json:"truncation,omitempty"`
}

// ReadTool reads text files with pagination/head truncation and detects images via magic bytes.
type ReadTool struct {
	cwd         string
	description string
}

// NewReadTool creates a ReadTool anchored at cwd.
func NewReadTool(cwd string) *ReadTool {
	desc := fmt.Sprintf(
		"Read the contents of a file. Supports text files and images (jpg, png, gif, webp). Images are sent as attachments. For text files, output is truncated to %d lines or %dKB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.",
		DefaultMaxLines, DefaultMaxBytes/1024,
	)
	return &ReadTool{cwd: cwd, description: desc}
}

// CreateReadTool constructs a ReadTool as an agent.Tool.
func CreateReadTool(cwd string) agent.Tool {
	return NewReadTool(cwd)
}

func (t *ReadTool) Name() string                         { return "read" }
func (t *ReadTool) Label() string                        { return "read" }
func (t *ReadTool) Description() string                  { return t.description }
func (t *ReadTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (t *ReadTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"path": map[string]any{
				"type":        "string",
				"description": "Path to the file to read (relative or absolute)",
			},
			"offset": map[string]any{
				"type":        "number",
				"description": "Line number to start reading from (1-indexed)",
			},
			"limit": map[string]any{
				"type":        "number",
				"description": "Maximum number of lines to read",
			},
		},
		"required": []string{"path"},
	}
}

func detectImageMimeType(data []byte) string {
	if len(data) >= 8 && bytes.HasPrefix(data, []byte{0x89, 'P', 'N', 'G', 0x0D, 0x0A, 0x1A, 0x0A}) {
		return "image/png"
	}
	if len(data) >= 3 && bytes.HasPrefix(data, []byte{0xFF, 0xD8, 0xFF}) {
		return "image/jpeg"
	}
	if len(data) >= 6 && (bytes.HasPrefix(data, []byte("GIF87a")) || bytes.HasPrefix(data, []byte("GIF89a"))) {
		return "image/gif"
	}
	if len(data) >= 12 && bytes.HasPrefix(data, []byte("RIFF")) && bytes.Equal(data[8:12], []byte("WEBP")) {
		return "image/webp"
	}
	return ""
}

func (t *ReadTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	rawPath, ok := stringArg(args, "path")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `path`")
	}
	offsetVal, hasOffset := floatArg(args, "offset")
	limitVal, hasLimit := floatArg(args, "limit")

	candidates := ReadCandidates(t.cwd, rawPath)
	chosen, err := findExistingCandidate(candidates)
	if err != nil {
		return agent.ToolResult{}, err
	}
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	rawBytes, err := os.ReadFile(chosen.AbsolutePath)
	if err != nil {
		return agent.ToolResult{}, err
	}
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	if mimeType := detectImageMimeType(rawBytes); mimeType != "" {
		encoded := base64.StdEncoding.EncodeToString(rawBytes)
		note := fmt.Sprintf("Read image file [%s]", mimeType)
		structured := map[string]any{
			"type":     "image",
			"data":     encoded,
			"mimeType": mimeType,
			"note":     note,
		}
		return agent.ToolResult{
			Content: []ai.ContentBlock{
				ai.TextBlock(note),
				{Type: "image", Data: encoded, MimeType: mimeType},
			},
			Details:           map[string]any{},
			StructuredContent: structured,
		}, nil
	}

	text := string(rawBytes)
	allLines := strings.Split(text, "\n")
	totalFileLines := len(allLines)

	startLine := 0
	if hasOffset && offsetVal >= 1 {
		startLine = int(math.Floor(offsetVal)) - 1
	}
	startLineDisplay := startLine + 1

	if startLine >= totalFileLines {
		displayOffset := startLineDisplay
		if hasOffset {
			displayOffset = int(offsetVal)
		}
		return agent.ToolResult{}, fmt.Errorf("Offset %d is beyond end of file (%d lines total)", displayOffset, totalFileLines)
	}

	endLine := totalFileLines
	if hasLimit {
		if limitVal >= 0 {
			endLine = min(startLine+int(math.Floor(limitVal)), totalFileLines)
		} else {
			endLine = startLine
		}
	}

	selected := strings.Join(allLines[startLine:endLine], "\n")
	trunc := TruncateHead(selected, DefaultMaxLines, DefaultMaxBytes)

	var details any = map[string]any{}
	var outputText string

	if trunc.FirstLineExceedsLimit {
		firstLineBytes := len(allLines[startLine])
		details = ReadToolDetails{Truncation: &trunc}
		outputText = fmt.Sprintf(
			"[Line %d is %s, exceeds %s limit. Use bash: sed -n '%dp' %s | head -c %d]",
			startLineDisplay, FormatSize(firstLineBytes), FormatSize(DefaultMaxBytes),
			startLineDisplay, chosen.Spelling, DefaultMaxBytes,
		)
	} else if trunc.Truncated {
		endLineDisplay := startLineDisplay + trunc.OutputLines - 1
		nextOffset := endLineDisplay + 1
		var notice string
		if trunc.TruncatedBy == TruncatedByLines {
			notice = fmt.Sprintf("[Showing lines %d-%d of %d. Use offset=%d to continue.]",
				startLineDisplay, endLineDisplay, totalFileLines, nextOffset)
		} else {
			notice = fmt.Sprintf("[Showing lines %d-%d of %d (%s limit). Use offset=%d to continue.]",
				startLineDisplay, endLineDisplay, totalFileLines, FormatSize(DefaultMaxBytes), nextOffset)
		}
		details = ReadToolDetails{Truncation: &trunc}
		outputText = trunc.Content + "\n\n" + notice
	} else if hasLimit {
		userLimitedLines := endLine - startLine
		if startLine+userLimitedLines < totalFileLines {
			remaining := totalFileLines - (startLine + userLimitedLines)
			nextOffset := startLine + userLimitedLines + 1
			outputText = fmt.Sprintf("%s\n\n[%d more lines in file. Use offset=%d to continue.]",
				trunc.Content, remaining, nextOffset)
		} else {
			outputText = trunc.Content
		}
	} else {
		outputText = trunc.Content
	}

	return agent.ToolResult{
		Content:           []ai.ContentBlock{ai.TextBlock(outputText)},
		Details:           details,
		StructuredContent: outputText,
	}, nil
}

// --- WRITE TOOL ---

// WriteTool writes UTF-8 files with parent directory creation and mutation queue serialization.
type WriteTool struct {
	cwd   string
	queue *FileMutationQueue
}

// NewWriteTool creates a WriteTool anchored at cwd using the shared mutation queue.
func NewWriteTool(cwd string) *WriteTool {
	return &WriteTool{cwd: cwd, queue: defaultMutationQueue}
}

// CreateWriteTool constructs a WriteTool as an agent.Tool.
func CreateWriteTool(cwd string) agent.Tool {
	return NewWriteTool(cwd)
}

func (t *WriteTool) Name() string  { return "write" }
func (t *WriteTool) Label() string { return "write" }
func (t *WriteTool) Description() string {
	return "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories."
}
func (t *WriteTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *WriteTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"path": map[string]any{
				"type":        "string",
				"description": "Path to the file to write (relative or absolute)",
			},
			"content": map[string]any{
				"type":        "string",
				"description": "Content to write to the file",
			},
		},
		"required": []string{"path", "content"},
	}
}

func (t *WriteTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	rawPath, ok := stringArg(args, "path")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `path`")
	}
	content, ok := stringArg(args, "content")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `content`")
	}

	absPath := ResolveToCWD(t.cwd, rawPath)
	parentDir := filepath.Dir(absPath)
	q := t.queue
	if q == nil {
		q = defaultMutationQueue
	}

	var result agent.ToolResult
	err := q.WithQueue(absPath, func() error {
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}
		if parentDir != "" && parentDir != "." {
			if err := os.MkdirAll(parentDir, 0o755); err != nil {
				return fmt.Errorf("Failed to create directory %s: %w", parentDir, err)
			}
		}
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}
		if err := os.WriteFile(absPath, []byte(content), 0o644); err != nil {
			return fmt.Errorf("Failed to write file %s: %w", absPath, err)
		}
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}
		result = agent.TextToolResult(fmt.Sprintf("Successfully wrote to %s", rawPath), false)
		return nil
	})
	return result, err
}

// --- EDIT TOOL ---

// Edit represents a single targeted text replacement.
type Edit struct {
	OldText string `json:"oldText"`
	NewText string `json:"newText"`
}

// TextReplacement describes a byte-offset replacement in LF-normalized content.
type TextReplacement struct {
	MatchIndex  int
	MatchLength int
	NewText     string
}

// FuzzyMatchResult captures exact or fuzzy match placement.
type FuzzyMatchResult struct {
	Found                 bool
	Index                 int
	MatchLength           int
	UsedFuzzyMatch        bool
	ContentForReplacement string
}

// AppliedEditsResult holds the result of applying edits onto LF-normalized content.
type AppliedEditsResult struct {
	BaseContent  string
	NewContent   string
	Replacements []TextReplacement
}

// EditDiff holds the Pi display diff and standard unified patch returned in edit Details.
// Compatible with web/tools.mjs editBody (`details.diff`).
type EditDiff struct {
	Diff             string `json:"diff"`
	Patch            string `json:"patch"`
	FirstChangedLine *int   `json:"firstChangedLine,omitempty"`
}

func splitBOM(text string) (string, string) {
	if rest, ok := strings.CutPrefix(text, "\uFEFF"); ok {
		return "\uFEFF", rest
	}
	return "", text
}

// NormalizeToLF converts CRLF and lone CR line endings to LF.
func NormalizeToLF(text string) string {
	s := strings.ReplaceAll(text, "\r\n", "\n")
	return strings.ReplaceAll(s, "\r", "\n")
}

// NormalizeForFuzzyMatch normalizes trailing whitespace per line, smart quotes,
// unicode dashes/hyphens, and special unicode spaces.
func NormalizeForFuzzyMatch(text string) string {
	lines := strings.Split(text, "\n")
	for i, line := range lines {
		lines[i] = strings.TrimRightFunc(line, unicode.IsSpace)
	}
	joined := strings.Join(lines, "\n")

	var b strings.Builder
	b.Grow(len(joined))
	for _, r := range joined {
		switch {
		case r == '\u2018' || r == '\u2019' || r == '\u201A' || r == '\u201B':
			b.WriteByte('\'')
		case r == '\u201C' || r == '\u201D' || r == '\u201E' || r == '\u201F':
			b.WriteByte('"')
		case r == '\u2010' || r == '\u2011' || r == '\u2012' || r == '\u2013' || r == '\u2014' || r == '\u2015' || r == '\u2212':
			b.WriteByte('-')
		case isUnicodeSpace(r):
			b.WriteByte(' ')
		default:
			b.WriteRune(r)
		}
	}
	return b.String()
}

// FuzzyFindText locates oldText in content, preferring exact match and falling back to fuzzy match.
func FuzzyFindText(content, oldText string) FuzzyMatchResult {
	if idx := strings.Index(content, oldText); idx >= 0 {
		return FuzzyMatchResult{
			Found:                 true,
			Index:                 idx,
			MatchLength:           len(oldText),
			UsedFuzzyMatch:        false,
			ContentForReplacement: content,
		}
	}

	fuzzyContent := NormalizeForFuzzyMatch(content)
	fuzzyOld := NormalizeForFuzzyMatch(oldText)
	if idx := strings.Index(fuzzyContent, fuzzyOld); idx >= 0 {
		return FuzzyMatchResult{
			Found:                 true,
			Index:                 idx,
			MatchLength:           len(fuzzyOld),
			UsedFuzzyMatch:        true,
			ContentForReplacement: fuzzyContent,
		}
	}

	return FuzzyMatchResult{
		Found:                 false,
		ContentForReplacement: content,
	}
}

func countFuzzyOccurrences(content, oldText string) int {
	fuzzyContent := NormalizeForFuzzyMatch(content)
	fuzzyOld := NormalizeForFuzzyMatch(oldText)
	if fuzzyOld == "" {
		return 0
	}
	return strings.Count(fuzzyContent, fuzzyOld)
}

type lineSpan struct {
	start int
	end   int
}

func getLineSpans(content string) []lineSpan {
	var spans []lineSpan
	start := 0
	for i := 0; i < len(content); i++ {
		if content[i] == '\n' {
			end := i + 1
			spans = append(spans, lineSpan{start: start, end: end})
			start = end
		}
	}
	if start < len(content) {
		spans = append(spans, lineSpan{start: start, end: len(content)})
	}
	return spans
}

func getReplacementLineRange(lines []lineSpan, rep TextReplacement) (int, int, error) {
	repStart := rep.MatchIndex
	repEnd := rep.MatchIndex + rep.MatchLength

	startLine := -1
	for i, l := range lines {
		if repStart >= l.start && repStart < l.end {
			startLine = i
			break
		}
	}
	if startLine < 0 {
		return 0, 0, errors.New("Replacement range is outside the base content.")
	}
	endLine := startLine
	for endLine < len(lines) && lines[endLine].end < repEnd {
		endLine++
	}
	if endLine >= len(lines) {
		return 0, 0, errors.New("Replacement range is outside the base content.")
	}
	return startLine, endLine + 1, nil
}

func applyReplacementsSlice(content string, replacements []TextReplacement, offset int) string {
	// replacements must be sorted ascending by MatchIndex and non-overlapping.
	var b strings.Builder
	pos := 0
	for _, rep := range replacements {
		start := rep.MatchIndex - offset
		end := start + rep.MatchLength
		b.WriteString(content[pos:start])
		b.WriteString(rep.NewText)
		pos = end
	}
	b.WriteString(content[pos:])
	return b.String()
}

func widenReplacementsToLines(originalContent, baseContent string, replacements []TextReplacement) ([]TextReplacement, error) {
	origLines := getLineSpans(originalContent)
	baseLines := getLineSpans(baseContent)
	if len(origLines) != len(baseLines) {
		return nil, errors.New("Cannot preserve unchanged lines because the base content has a different line count.")
	}

	type lineGroup struct {
		startLine    int
		endLine      int
		replacements []TextReplacement
	}

	sorted := make([]TextReplacement, len(replacements))
	copy(sorted, replacements)
	sort.Slice(sorted, func(i, j int) bool {
		return sorted[i].MatchIndex < sorted[j].MatchIndex
	})

	var groups []lineGroup
	for _, rep := range sorted {
		sl, el, err := getReplacementLineRange(baseLines, rep)
		if err != nil {
			return nil, err
		}
		if len(groups) > 0 && sl < groups[len(groups)-1].endLine {
			last := &groups[len(groups)-1]
			if el > last.endLine {
				last.endLine = el
			}
			last.replacements = append(last.replacements, rep)
			continue
		}
		groups = append(groups, lineGroup{
			startLine:    sl,
			endLine:      el,
			replacements: []TextReplacement{rep},
		})
	}

	out := make([]TextReplacement, 0, len(groups))
	for _, g := range groups {
		baseStart := baseLines[g.startLine].start
		baseEnd := baseLines[g.endLine-1].end
		origStart := origLines[g.startLine].start
		origEnd := origLines[g.endLine-1].end
		out = append(out, TextReplacement{
			MatchIndex:  origStart,
			MatchLength: origEnd - origStart,
			NewText:     applyReplacementsSlice(baseContent[baseStart:baseEnd], g.replacements, baseStart),
		})
	}
	return out, nil
}

// ApplyEditsToNormalizedContent applies one or more targeted edits to LF-normalized text.
func ApplyEditsToNormalizedContent(normalizedContent string, edits []Edit, displayPath string) (AppliedEditsResult, error) {
	normEdits := make([]Edit, len(edits))
	for i, e := range edits {
		normEdits[i] = Edit{
			OldText: NormalizeToLF(e.OldText),
			NewText: NormalizeToLF(e.NewText),
		}
	}

	totalEdits := len(normEdits)
	for i, e := range normEdits {
		if e.OldText == "" {
			if totalEdits == 1 {
				return AppliedEditsResult{}, fmt.Errorf("oldText must not be empty in %s.", displayPath)
			}
			return AppliedEditsResult{}, fmt.Errorf("edits[%d].oldText must not be empty in %s.", i, displayPath)
		}
	}

	usedFuzzy := false
	for _, e := range normEdits {
		if FuzzyFindText(normalizedContent, e.OldText).UsedFuzzyMatch {
			usedFuzzy = true
			break
		}
	}

	replacementBase := normalizedContent
	if usedFuzzy {
		replacementBase = NormalizeForFuzzyMatch(normalizedContent)
	}

	type matchedEdit struct {
		editIndex   int
		replacement TextReplacement
	}
	matched := make([]matchedEdit, 0, totalEdits)

	for i, e := range normEdits {
		res := FuzzyFindText(replacementBase, e.OldText)
		if !res.Found {
			if totalEdits == 1 {
				return AppliedEditsResult{}, fmt.Errorf("Could not find the exact text in %s. The old text must match exactly including all whitespace and newlines.", displayPath)
			}
			return AppliedEditsResult{}, fmt.Errorf("Could not find edits[%d] in %s. The oldText must match exactly including all whitespace and newlines.", i, displayPath)
		}

		occurrences := countFuzzyOccurrences(replacementBase, e.OldText)
		if occurrences > 1 {
			if totalEdits == 1 {
				return AppliedEditsResult{}, fmt.Errorf("Found %d occurrences of the text in %s. The text must be unique. Please provide more context to make it unique.", occurrences, displayPath)
			}
			return AppliedEditsResult{}, fmt.Errorf("Found %d occurrences of edits[%d] in %s. Each oldText must be unique. Please provide more context to make it unique.", occurrences, i, displayPath)
		}

		matched = append(matched, matchedEdit{
			editIndex: i,
			replacement: TextReplacement{
				MatchIndex:  res.Index,
				MatchLength: res.MatchLength,
				NewText:     e.NewText,
			},
		})
	}

	sort.Slice(matched, func(i, j int) bool {
		return matched[i].replacement.MatchIndex < matched[j].replacement.MatchIndex
	})
	for i := 1; i < len(matched); i++ {
		prev := matched[i-1]
		curr := matched[i]
		if prev.replacement.MatchIndex+prev.replacement.MatchLength > curr.replacement.MatchIndex {
			return AppliedEditsResult{}, fmt.Errorf("edits[%d] and edits[%d] overlap in %s. Merge them into one edit or target disjoint regions.",
				prev.editIndex, curr.editIndex, displayPath)
		}
	}

	rawReps := make([]TextReplacement, len(matched))
	for i, m := range matched {
		rawReps[i] = m.replacement
	}

	reps := rawReps
	if usedFuzzy {
		var err error
		reps, err = widenReplacementsToLines(normalizedContent, replacementBase, rawReps)
		if err != nil {
			return AppliedEditsResult{}, err
		}
	}

	newContent := applyReplacementsSlice(normalizedContent, reps, 0)
	if newContent == normalizedContent {
		if totalEdits == 1 {
			return AppliedEditsResult{}, fmt.Errorf("No changes made to %s. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected.", displayPath)
		}
		return AppliedEditsResult{}, fmt.Errorf("No changes made to %s. The replacements produced identical content.", displayPath)
	}

	return AppliedEditsResult{
		BaseContent:  normalizedContent,
		NewContent:   newContent,
		Replacements: reps,
	}, nil
}

func getLineEndingAt(content string, offset int) string {
	if offset > len(content) {
		offset = len(content)
	}
	lf := -1
	if rel := strings.IndexByte(content[offset:], '\n'); rel >= 0 {
		lf = offset + rel
	} else if prev := strings.LastIndexByte(content[:offset], '\n'); prev >= 0 {
		lf = prev
	}
	if lf < 0 {
		if strings.ContainsRune(content, '\r') {
			return "\r"
		}
		return "\n"
	}
	if lf > 0 && content[lf-1] == '\r' {
		return "\r\n"
	}
	return "\n"
}

// ApplyReplacementsToOriginal maps LF-normalized replacements back onto originalContent,
// preserving untouched CRLF/LF/CR endings and matching inserted newlines to local line endings.
func ApplyReplacementsToOriginal(originalContent string, replacements []TextReplacement) string {
	crlfBefore := 0
	nextCRLF := strings.Index(originalContent, "\r\n")

	toOriginal := func(offset int) int {
		for nextCRLF >= 0 && nextCRLF-crlfBefore < offset {
			crlfBefore++
			if rel := strings.Index(originalContent[nextCRLF+2:], "\r\n"); rel >= 0 {
				nextCRLF = nextCRLF + 2 + rel
			} else {
				nextCRLF = -1
			}
		}
		return offset + crlfBefore
	}

	var b strings.Builder
	b.Grow(len(originalContent))
	endsWithCR := false
	push := func(part string) {
		if part == "" {
			return
		}
		if endsWithCR && strings.HasPrefix(part, "\n") {
			b.WriteByte('\n')
		}
		b.WriteString(part)
		endsWithCR = strings.HasSuffix(part, "\r")
	}

	pos := 0
	for _, rep := range replacements {
		start := toOriginal(rep.MatchIndex)
		push(originalContent[pos:start])
		ending := getLineEndingAt(originalContent, start)
		if ending == "\n" {
			push(rep.NewText)
		} else {
			push(strings.ReplaceAll(rep.NewText, "\n", ending))
		}
		pos = toOriginal(rep.MatchIndex + rep.MatchLength)
	}
	push(originalContent[pos:])
	return b.String()
}

// --- Pure-Go Myers line diff & unified patch generator ---

type diffTag int

const (
	diffEqual diffTag = iota
	diffDelete
	diffInsert
)

type diffOp struct {
	tag  diffTag
	line string
}

func splitDiffLines(text string) []string {
	if text == "" {
		return nil
	}
	lines := strings.Split(text, "\n")
	if strings.HasSuffix(text, "\n") {
		lines = lines[:len(lines)-1]
	}
	return lines
}

// computeLineDiff runs Myers O(ND) diff on line slices (trimming common prefix/suffix first).
func computeLineDiff(a, b []string) []diffOp {
	prefix := 0
	for prefix < len(a) && prefix < len(b) && a[prefix] == b[prefix] {
		prefix++
	}
	suffix := 0
	for suffix < len(a)-prefix && suffix < len(b)-prefix && a[len(a)-1-suffix] == b[len(b)-1-suffix] {
		suffix++
	}

	midA := a[prefix : len(a)-suffix]
	midB := b[prefix : len(b)-suffix]

	var midOps []diffOp
	if len(midA) == 0 {
		for _, l := range midB {
			midOps = append(midOps, diffOp{tag: diffInsert, line: l})
		}
	} else if len(midB) == 0 {
		for _, l := range midA {
			midOps = append(midOps, diffOp{tag: diffDelete, line: l})
		}
	} else {
		midOps = myersDiff(midA, midB)
	}

	ops := make([]diffOp, 0, prefix+len(midOps)+suffix)
	for i := 0; i < prefix; i++ {
		ops = append(ops, diffOp{tag: diffEqual, line: a[i]})
	}
	ops = append(ops, midOps...)
	for i := len(a) - suffix; i < len(a); i++ {
		ops = append(ops, diffOp{tag: diffEqual, line: a[i]})
	}
	return ops
}

func myersDiff(a, b []string) []diffOp {
	n, m := len(a), len(b)
	maxD := n + m
	// Safety cap for extreme diffs: fall back to delete-all + insert-all if edit distance > 4000.
	const limitD = 4000
	if maxD > limitD {
		maxD = limitD
	}
	offset := maxD
	v := make([]int, 2*maxD+1)
	trace := make([][]int, 0, min(maxD+1, 256))

	foundD := -1
	for d := 0; d <= maxD; d++ {
		snap := make([]int, len(v))
		copy(snap, v)
		trace = append(trace, snap)
		for k := -d; k <= d; k += 2 {
			var x int
			if k == -d || (k != d && v[offset+k-1] < v[offset+k+1]) {
				x = v[offset+k+1]
			} else {
				x = v[offset+k-1] + 1
			}
			y := x - k
			for x < n && y < m && a[x] == b[y] {
				x++
				y++
			}
			v[offset+k] = x
			if x >= n && y >= m {
				foundD = d
				break
			}
		}
		if foundD >= 0 {
			break
		}
	}

	if foundD < 0 {
		ops := make([]diffOp, 0, n+m)
		for _, l := range a {
			ops = append(ops, diffOp{tag: diffDelete, line: l})
		}
		for _, l := range b {
			ops = append(ops, diffOp{tag: diffInsert, line: l})
		}
		return ops
	}

	// Backtrack
	var rev []diffOp
	x, y := n, m
	for d := foundD; d > 0; d-- {
		vPrev := trace[d]
		k := x - y
		var prevK int
		if k == -d || (k != d && vPrev[offset+k-1] < vPrev[offset+k+1]) {
			prevK = k + 1
		} else {
			prevK = k - 1
		}
		prevX := vPrev[offset+prevK]
		prevY := prevX - prevK

		for x > prevX && y > prevY {
			x--
			y--
			rev = append(rev, diffOp{tag: diffEqual, line: a[x]})
		}
		if x == prevX {
			y--
			rev = append(rev, diffOp{tag: diffInsert, line: b[y]})
		} else {
			x--
			rev = append(rev, diffOp{tag: diffDelete, line: a[x]})
		}
	}
	for x > 0 && y > 0 {
		x--
		y--
		rev = append(rev, diffOp{tag: diffEqual, line: a[x]})
	}

	for l, r := 0, len(rev)-1; l < r; l, r = l+1, r-1 {
		rev[l], rev[r] = rev[r], rev[l]
	}
	return rev
}

// GenerateDiffString produces Pi's padded display diff and first changed 1-indexed line.
func GenerateDiffString(oldContent, newContent string, contextLines int) (string, *int) {
	oldLines := splitDiffLines(oldContent)
	newLines := splitDiffLines(newContent)
	ops := computeLineDiff(oldLines, newLines)

	maxLineCount := max(len(oldLines), len(newLines), 1)
	width := len(strconv.Itoa(maxLineCount))

	type part struct {
		tag   diffTag
		lines []string
	}
	var parts []part
	for _, op := range ops {
		if len(parts) > 0 && parts[len(parts)-1].tag == op.tag {
			parts[len(parts)-1].lines = append(parts[len(parts)-1].lines, op.line)
		} else {
			parts = append(parts, part{tag: op.tag, lines: []string{op.line}})
		}
	}

	var output []string
	oldLineNum := 1
	newLineNum := 1
	lastWasChange := false
	var firstChanged *int

	for i, p := range parts {
		switch p.tag {
		case diffInsert, diffDelete:
			if firstChanged == nil {
				line := newLineNum
				firstChanged = &line
			}
			for _, line := range p.lines {
				if p.tag == diffInsert {
					output = append(output, fmt.Sprintf("+%*d %s", width, newLineNum, line))
					newLineNum++
				} else {
					output = append(output, fmt.Sprintf("-%*d %s", width, oldLineNum, line))
					oldLineNum++
				}
			}
			lastWasChange = true
		case diffEqual:
			nextIsChange := i+1 < len(parts) && parts[i+1].tag != diffEqual
			raw := p.lines
			if lastWasChange && nextIsChange {
				if len(raw) <= contextLines*2 {
					for _, line := range raw {
						output = append(output, fmt.Sprintf(" %*d %s", width, oldLineNum, line))
						oldLineNum++
						newLineNum++
					}
				} else {
					leading := raw[:contextLines]
					trailing := raw[len(raw)-contextLines:]
					skipped := len(raw) - len(leading) - len(trailing)
					for _, line := range leading {
						output = append(output, fmt.Sprintf(" %*d %s", width, oldLineNum, line))
						oldLineNum++
						newLineNum++
					}
					output = append(output, fmt.Sprintf(" %*s ...", width, ""))
					oldLineNum += skipped
					newLineNum += skipped
					for _, line := range trailing {
						output = append(output, fmt.Sprintf(" %*d %s", width, oldLineNum, line))
						oldLineNum++
						newLineNum++
					}
				}
			} else if lastWasChange {
				shown := min(len(raw), contextLines)
				skipped := len(raw) - shown
				for _, line := range raw[:shown] {
					output = append(output, fmt.Sprintf(" %*d %s", width, oldLineNum, line))
					oldLineNum++
					newLineNum++
				}
				if skipped > 0 {
					output = append(output, fmt.Sprintf(" %*s ...", width, ""))
					oldLineNum += skipped
					newLineNum += skipped
				}
			} else if nextIsChange {
				skipped := max(len(raw)-contextLines, 0)
				if skipped > 0 {
					output = append(output, fmt.Sprintf(" %*s ...", width, ""))
					oldLineNum += skipped
					newLineNum += skipped
				}
				for _, line := range raw[skipped:] {
					output = append(output, fmt.Sprintf(" %*d %s", width, oldLineNum, line))
					oldLineNum++
					newLineNum++
				}
			} else {
				oldLineNum += len(raw)
				newLineNum += len(raw)
			}
			lastWasChange = false
		}
	}
	return strings.Join(output, "\n"), firstChanged
}

// GenerateUnifiedPatch builds a standard unified diff patch with context hunks.
func GenerateUnifiedPatch(displayPath, oldContent, newContent string, contextLines int) string {
	oldLines := splitDiffLines(oldContent)
	newLines := splitDiffLines(newContent)
	ops := computeLineDiff(oldLines, newLines)

	hasChange := false
	for _, op := range ops {
		if op.tag != diffEqual {
			hasChange = true
			break
		}
	}
	if !hasChange {
		return ""
	}

	// Track old/new 1-based line numbers for each op.
	type numberedOp struct {
		op     diffOp
		oldNum int
		newNum int
	}
	nops := make([]numberedOp, len(ops))
	oNum, nNum := 1, 1
	for i, op := range ops {
		nops[i] = numberedOp{op: op, oldNum: oNum, newNum: nNum}
		switch op.tag {
		case diffEqual:
			oNum++
			nNum++
		case diffDelete:
			oNum++
		case diffInsert:
			nNum++
		}
	}

	// Group changed indices into hunks with contextLines radius.
	type hunkRange struct{ start, end int }
	var hunks []hunkRange
	for i, nop := range nops {
		if nop.op.tag == diffEqual {
			continue
		}
		s := max(i-contextLines, 0)
		e := min(i+contextLines+1, len(nops))
		if len(hunks) > 0 && s <= hunks[len(hunks)-1].end {
			if e > hunks[len(hunks)-1].end {
				hunks[len(hunks)-1].end = e
			}
		} else {
			hunks = append(hunks, hunkRange{start: s, end: e})
		}
	}

	var b strings.Builder
	fmt.Fprintf(&b, "--- %s\n+++ %s\n", displayPath, displayPath)
	for _, h := range hunks {
		slice := nops[h.start:h.end]
		oldStart := slice[0].oldNum
		newStart := slice[0].newNum
		oldCount, newCount := 0, 0
		for _, nop := range slice {
			switch nop.op.tag {
			case diffEqual:
				oldCount++
				newCount++
			case diffDelete:
				oldCount++
			case diffInsert:
				newCount++
			}
		}
		if oldCount == 0 {
			oldStart = max(oldStart-1, 0)
		}
		if newCount == 0 {
			newStart = max(newStart-1, 0)
		}
		fmt.Fprintf(&b, "@@ -%d,%d +%d,%d @@\n", oldStart, oldCount, newStart, newCount)
		for _, nop := range slice {
			switch nop.op.tag {
			case diffEqual:
				b.WriteByte(' ')
			case diffDelete:
				b.WriteByte('-')
			case diffInsert:
				b.WriteByte('+')
			}
			b.WriteString(nop.op.line)
			b.WriteByte('\n')
		}
	}
	return b.String()
}

// GenerateEditDiff produces both Pi display diff and unified patch.
func GenerateEditDiff(displayPath, baseContent, newContent string, contextLines int) EditDiff {
	diff, firstChanged := GenerateDiffString(baseContent, newContent, contextLines)
	patch := GenerateUnifiedPatch(displayPath, baseContent, newContent, contextLines)
	return EditDiff{
		Diff:             diff,
		Patch:            patch,
		FirstChangedLine: firstChanged,
	}
}

func parseSingleEditMap(m map[string]any) (Edit, bool) {
	oldText, okOld := stringArg(m, "oldText")
	if !okOld {
		oldText, okOld = stringArg(m, "old_text")
	}
	newText, okNew := stringArg(m, "newText")
	if !okNew {
		newText, okNew = stringArg(m, "new_text")
	}
	if !okOld || !okNew {
		return Edit{}, false
	}
	return Edit{OldText: oldText, NewText: newText}, true
}

func parseEditsFromArgs(args map[string]any) ([]Edit, error) {
	var edits []Edit

	if rawEdits, exists := args["edits"]; exists && rawEdits != nil {
		// Unwrap stringified JSON if provided
		if s, ok := rawEdits.(string); ok {
			var decoded any
			if err := json.Unmarshal([]byte(s), &decoded); err == nil {
				rawEdits = decoded
			}
		}
		switch v := rawEdits.(type) {
		case []Edit:
			edits = append(edits, v...)
		case []map[string]any:
			for _, item := range v {
				e, ok := parseSingleEditMap(item)
				if !ok {
					return nil, errors.New("Edit tool input is invalid. Each edit requires string oldText and newText.")
				}
				edits = append(edits, e)
			}
		case []any:
			for _, item := range v {
				m, ok := item.(map[string]any)
				if !ok {
					return nil, errors.New("Edit tool input is invalid. Each edit must be an object with oldText and newText.")
				}
				e, ok := parseSingleEditMap(m)
				if !ok {
					return nil, errors.New("Edit tool input is invalid. Each edit requires string oldText and newText.")
				}
				edits = append(edits, e)
			}
		case map[string]any:
			e, ok := parseSingleEditMap(v)
			if !ok {
				return nil, errors.New("Edit tool input is invalid. Single edit object requires oldText and newText.")
			}
			edits = append(edits, e)
		default:
			return nil, errors.New("Edit tool input is invalid. Failed to parse edits.")
		}
	}

	if legacy, ok := parseSingleEditMap(args); ok {
		edits = append(edits, legacy)
	}

	if len(edits) == 0 {
		return nil, errors.New("Edit tool input is invalid. edits must contain at least one replacement.")
	}
	return edits, nil
}

// EditTool performs exact/fuzzy multi-block edits preserving CRLF/BOM with unified diff output.
type EditTool struct {
	cwd   string
	queue *FileMutationQueue
}

// NewEditTool creates an EditTool anchored at cwd using the shared mutation queue.
func NewEditTool(cwd string) *EditTool {
	return &EditTool{cwd: cwd, queue: defaultMutationQueue}
}

// CreateEditTool constructs an EditTool as an agent.Tool.
func CreateEditTool(cwd string) agent.Tool {
	return NewEditTool(cwd)
}

func (t *EditTool) Name() string  { return "edit" }
func (t *EditTool) Label() string { return "edit" }
func (t *EditTool) Description() string {
	return "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes."
}
func (t *EditTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *EditTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"path": map[string]any{
				"type":        "string",
				"description": "Path to the file to edit (relative or absolute)",
			},
			"edits": map[string]any{
				"type":        "array",
				"description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits.",
				"items": map[string]any{
					"type": "object",
					"properties": map[string]any{
						"oldText": map[string]any{
							"type":        "string",
							"description": "Exact text for one targeted replacement. It must be unique in the original file.",
						},
						"newText": map[string]any{
							"type":        "string",
							"description": "Replacement text for this targeted edit.",
						},
					},
					"required": []string{"oldText", "newText"},
				},
			},
		},
		"required": []string{"path", "edits"},
	}
}

func (t *EditTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	rawPath, ok := stringArg(args, "path")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `path`")
	}
	edits, err := parseEditsFromArgs(args)
	if err != nil {
		return agent.ToolResult{}, err
	}

	candidates := ReadCandidates(t.cwd, rawPath)
	queuePaths := make([]string, len(candidates))
	for i, c := range candidates {
		queuePaths[i] = c.AbsolutePath
	}

	q := t.queue
	if q == nil {
		q = defaultMutationQueue
	}

	var result agent.ToolResult
	err = q.WithQueues(queuePaths, func() error {
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}
		chosen, err := findExistingCandidate(candidates)
		if err != nil {
			reason := err.Error()
			if os.IsNotExist(err) {
				reason = "Error code: ENOENT"
			} else if os.IsPermission(err) {
				reason = "Error code: EACCES"
			}
			return fmt.Errorf("Could not edit file: %s. %s.", candidates[0].Spelling, reason)
		}
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}

		rawBytes, err := os.ReadFile(chosen.AbsolutePath)
		if err != nil {
			return fmt.Errorf("Failed to read file %s: %w", chosen.Spelling, err)
		}
		if !utf8.Valid(rawBytes) {
			return fmt.Errorf("File %s is not valid UTF-8", chosen.Spelling)
		}
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}

		rawContent := string(rawBytes)
		bom, content := splitBOM(rawContent)
		normalized := NormalizeToLF(content)

		applied, err := ApplyEditsToNormalizedContent(normalized, edits, chosen.Spelling)
		if err != nil {
			return err
		}

		editDiff := GenerateEditDiff(chosen.Spelling, applied.BaseContent, applied.NewContent, 4)
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}

		finalBody := applied.NewContent
		if content != normalized {
			finalBody = ApplyReplacementsToOriginal(content, applied.Replacements)
		}
		finalContent := bom + finalBody

		info, statErr := os.Stat(chosen.AbsolutePath)
		perm := os.FileMode(0o644)
		if statErr == nil {
			perm = info.Mode().Perm()
		}
		if err := os.WriteFile(chosen.AbsolutePath, []byte(finalContent), perm); err != nil {
			return fmt.Errorf("Failed to write file %s: %w", chosen.Spelling, err)
		}
		if err := checkCtxAborted(ctx); err != nil {
			return err
		}

		result = agent.ToolResult{
			Content: []ai.ContentBlock{
				ai.TextBlock(fmt.Sprintf("Successfully replaced %d block(s) in %s.", len(edits), chosen.Spelling)),
			},
			Details: editDiff,
		}
		return nil
	})
	return result, err
}

// --- LS TOOL ---

// LsToolDetails captures optional truncation/limit details for ls.
type LsToolDetails struct {
	Truncation        *TruncationResult `json:"truncation,omitempty"`
	EntryLimitReached *int              `json:"entryLimitReached,omitempty"`
}

// LsTool lists directory contents sorted case-insensitively with dotfiles and '/' suffix on dirs.
type LsTool struct {
	cwd         string
	description string
}

// NewLsTool creates an LsTool anchored at cwd.
func NewLsTool(cwd string) *LsTool {
	desc := fmt.Sprintf(
		"List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to %d entries or %dKB (whichever is hit first).",
		defaultLsLimit, DefaultMaxBytes/1024,
	)
	return &LsTool{cwd: cwd, description: desc}
}

// CreateLsTool constructs an LsTool as an agent.Tool.
func CreateLsTool(cwd string) agent.Tool {
	return NewLsTool(cwd)
}

func (t *LsTool) Name() string                         { return "ls" }
func (t *LsTool) Label() string                        { return "ls" }
func (t *LsTool) Description() string                  { return t.description }
func (t *LsTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (t *LsTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"path": map[string]any{
				"type":        "string",
				"description": "Directory to list (default: current directory)",
			},
			"limit": map[string]any{
				"type":        "number",
				"description": "Maximum number of entries to return (default: 500)",
			},
		},
	}
}

func (t *LsTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	dirArg, ok := stringArg(args, "path")
	if !ok || dirArg == "" {
		dirArg = "."
	}
	effectiveLimit := defaultLsLimit
	if l, ok := floatArg(args, "limit"); ok {
		effectiveLimit = max(int(math.Floor(l)), 1)
	}

	candidates := ReadCandidates(t.cwd, dirArg)
	chosen, err := findExistingCandidate(candidates)
	if err != nil {
		if os.IsNotExist(err) {
			return agent.ToolResult{}, fmt.Errorf("Path not found: %s", candidates[0].AbsolutePath)
		}
		return agent.ToolResult{}, fmt.Errorf("Could not check %s: %w", candidates[0].AbsolutePath, err)
	}

	info, err := os.Stat(chosen.AbsolutePath)
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Could not stat %s: %w", chosen.AbsolutePath, err)
	}
	if !info.IsDir() {
		return agent.ToolResult{}, fmt.Errorf("Not a directory: %s", chosen.AbsolutePath)
	}

	entries, err := os.ReadDir(chosen.AbsolutePath)
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Cannot read directory: %w", err)
	}

	names := make([]string, len(entries))
	for i, e := range entries {
		names[i] = e.Name()
	}
	sort.Slice(names, func(i, j int) bool {
		li := strings.ToLower(names[i])
		lj := strings.ToLower(names[j])
		if li != lj {
			return li < lj
		}
		return names[i] < names[j]
	})

	results := make([]string, 0, min(len(names), effectiveLimit))
	limitReached := false
	for _, name := range names {
		if err := checkCtxAborted(ctx); err != nil {
			return agent.ToolResult{}, err
		}
		if len(results) >= effectiveLimit {
			limitReached = true
			break
		}
		full := filepath.Join(chosen.AbsolutePath, name)
		st, err := os.Stat(full)
		if err != nil {
			continue
		}
		if st.IsDir() {
			results = append(results, name+"/")
		} else {
			results = append(results, name)
		}
	}

	if len(results) == 0 {
		return agent.TextToolResult("(empty directory)", false), nil
	}

	rawOutput := strings.Join(results, "\n")
	trunc := TruncateHead(rawOutput, math.MaxInt, DefaultMaxBytes)
	output := trunc.Content

	var details LsToolDetails
	var notices []string
	if limitReached {
		notices = append(notices, fmt.Sprintf("%d entries limit reached. Use limit=%d for more", effectiveLimit, effectiveLimit*2))
		lim := effectiveLimit
		details.EntryLimitReached = &lim
	}
	if trunc.Truncated {
		notices = append(notices, fmt.Sprintf("%s limit reached", FormatSize(DefaultMaxBytes)))
		tCopy := trunc
		details.Truncation = &tCopy
	}
	if len(notices) > 0 {
		output += fmt.Sprintf("\n\n[%s]", strings.Join(notices, ". "))
	}

	var detailsAny any = map[string]any{}
	if details.Truncation != nil || details.EntryLimitReached != nil {
		detailsAny = details
	}
	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(output)},
		Details: detailsAny,
	}, nil
}

// --- Shared .gitignore + glob engine for find and grep ---

var alwaysSkippedDirs = map[string]struct{}{
	".git":         {},
	"node_modules": {},
	"target":       {},
}

type gitignoreRule struct {
	baseRel      string // POSIX path relative to walk root, "" for root
	negated      bool
	dirOnly      bool
	anchored     bool
	re           *regexp.Regexp
	basenameOnly bool
}

type gitignoreMatcher struct {
	rules []gitignoreRule
}

func (g *gitignoreMatcher) cloneWithDir(dirAbs, baseRel string) *gitignoreMatcher {
	data, err := os.ReadFile(filepath.Join(dirAbs, ".gitignore"))
	if err != nil {
		return g
	}
	added := parseGitignore(string(data), baseRel)
	if len(added) == 0 {
		return g
	}
	next := &gitignoreMatcher{
		rules: make([]gitignoreRule, 0, len(g.rules)+len(added)),
	}
	next.rules = append(next.rules, g.rules...)
	next.rules = append(next.rules, added...)
	return next
}

func parseGitignore(content, baseRel string) []gitignoreRule {
	var rules []gitignoreRule
	for _, rawLine := range strings.Split(content, "\n") {
		line := strings.TrimSuffix(rawLine, "\r")
		if line == "" {
			continue
		}
		// Unescaped trailing spaces
		for strings.HasSuffix(line, " ") && !strings.HasSuffix(line, `\ `) {
			line = line[:len(line)-1]
		}
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		negated := false
		if strings.HasPrefix(line, "!") {
			negated = true
			line = line[1:]
		} else if strings.HasPrefix(line, `\#`) || strings.HasPrefix(line, `\!`) {
			line = line[1:]
		}
		if line == "" {
			continue
		}

		dirOnly := false
		if strings.HasSuffix(line, "/") {
			dirOnly = true
			line = strings.TrimRight(line, "/")
		}
		if line == "" {
			continue
		}

		anchored := strings.HasPrefix(line, "/") || strings.Contains(line, "/")
		line = strings.TrimPrefix(line, "/")

		re, err := compileGlobRegex(line, false, true)
		if err != nil {
			continue
		}
		rules = append(rules, gitignoreRule{
			baseRel:      baseRel,
			negated:      negated,
			dirOnly:      dirOnly,
			anchored:     anchored,
			basenameOnly: !anchored,
			re:           re,
		})
	}
	return rules
}

func (g *gitignoreMatcher) isIgnored(relPosix string, isDir bool) bool {
	if g == nil || len(g.rules) == 0 {
		return false
	}
	ignored := false
	for _, r := range g.rules {
		if r.dirOnly && !isDir {
			continue
		}
		sub := relPosix
		if r.baseRel != "" {
			prefix := r.baseRel + "/"
			if !strings.HasPrefix(relPosix, prefix) {
				continue
			}
			sub = relPosix[len(prefix):]
		}
		var target string
		if r.basenameOnly {
			if idx := strings.LastIndexByte(sub, '/'); idx >= 0 {
				target = sub[idx+1:]
			} else {
				target = sub
			}
		} else {
			target = sub
		}
		if r.re.MatchString(target) {
			ignored = !r.negated
		}
	}
	return ignored
}

func loadAncestorGitignore(searchRoot string) *gitignoreMatcher {
	m := &gitignoreMatcher{}
	// Collect ancestor .gitignore files up to the git root (if any) so nested search roots honor repo .gitignore.
	var dirs []string
	cur := searchRoot
	foundGit := false
	for {
		if _, err := os.Stat(filepath.Join(cur, ".git")); err == nil {
			foundGit = true
			if cur != searchRoot {
				dirs = append(dirs, cur)
			}
			break
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			break
		}
		if cur != searchRoot {
			dirs = append(dirs, cur)
		}
		cur = parent
	}
	if foundGit {
		// Apply outermost -> innermost
		for i := len(dirs) - 1; i >= 0; i-- {
			data, err := os.ReadFile(filepath.Join(dirs[i], ".gitignore"))
			if err != nil {
				continue
			}
			relToAncestor, relErr := filepath.Rel(dirs[i], searchRoot)
			if relErr != nil {
				continue
			}
			relPrefix := filepath.ToSlash(relToAncestor) + "/"
			for _, rawLine := range strings.Split(string(data), "\n") {
				line := strings.TrimSuffix(rawLine, "\r")
				trimmed := strings.TrimSpace(line)
				if trimmed == "" || strings.HasPrefix(trimmed, "#") {
					continue
				}
				negated := false
				if strings.HasPrefix(line, "!") {
					negated = true
					line = line[1:]
				}
				cleanLine := strings.TrimPrefix(line, "/")
				isAnchored := strings.HasPrefix(line, "/") || strings.Contains(strings.TrimRight(cleanLine, "/"), "/")
				if !isAnchored {
					m.rules = append(m.rules, parseGitignore(rawLine, "")...)
				} else if subRule, ok := strings.CutPrefix(cleanLine, relPrefix); ok && subRule != "" {
					if negated {
						subRule = "!" + subRule
					} else {
						subRule = "/" + subRule
					}
					m.rules = append(m.rules, parseGitignore(subRule, "")...)
				}
			}
		}
	}
	return m
}

// compileGlobRegex compiles a glob pattern supporting **, *, ?, [...], and {a,b} braces into a regexp.
func compileGlobRegex(pattern string, ignoreCase, literalSep bool) (*regexp.Regexp, error) {
	var b strings.Builder
	if ignoreCase {
		b.WriteString("(?i)")
	}
	b.WriteByte('^')

	for i := 0; i < len(pattern); {
		ch := pattern[i]
		switch ch {
		case '*':
			if i+1 < len(pattern) && pattern[i+1] == '*' {
				if i+2 < len(pattern) && pattern[i+2] == '/' {
					// **/ matches zero or more directories
					b.WriteString("(?:.*/)?")
					i += 3
				} else {
					b.WriteString(".*")
					i += 2
				}
			} else if literalSep {
				b.WriteString("[^/]*")
				i++
			} else {
				b.WriteString(".*")
				i++
			}
		case '?':
			if literalSep {
				b.WriteString("[^/]")
			} else {
				b.WriteByte('.')
			}
			i++
		case '[':
			end := strings.IndexByte(pattern[i+1:], ']')
			if end < 0 {
				b.WriteString(`\[`)
				i++
			} else {
				inner := pattern[i+1 : i+1+end]
				if strings.HasPrefix(inner, "!") {
					inner = "^" + inner[1:]
				}
				b.WriteByte('[')
				b.WriteString(inner)
				b.WriteByte(']')
				i = i + 1 + end + 1
			}
		case '{':
			end := strings.IndexByte(pattern[i+1:], '}')
			if end < 0 {
				b.WriteString(`\{`)
				i++
			} else {
				alts := strings.Split(pattern[i+1:i+1+end], ",")
				b.WriteString("(?:")
				for idx, alt := range alts {
					if idx > 0 {
						b.WriteByte('|')
					}
					b.WriteString(regexp.QuoteMeta(alt))
				}
				b.WriteByte(')')
				i = i + 1 + end + 1
			}
		case '\\':
			if i+1 < len(pattern) {
				b.WriteString(regexp.QuoteMeta(string(pattern[i+1])))
				i += 2
			} else {
				b.WriteString(`\\`)
				i++
			}
		default:
			b.WriteString(regexp.QuoteMeta(string(ch)))
			i++
		}
	}
	b.WriteByte('$')
	return regexp.Compile(b.String())
}

// walkRespectingGitignore walks root recursively in deterministic sorted order,
// honoring .gitignore files and skipping .git, node_modules, and target.
func walkRespectingGitignore(ctx context.Context, root string, fn func(absPath, relPosix string, isDir bool) (bool, error)) error {
	baseMatcher := loadAncestorGitignore(root)

	var walkDir func(dirAbs, dirRel string, matcher *gitignoreMatcher) (bool, error)
	walkDir = func(dirAbs, dirRel string, matcher *gitignoreMatcher) (bool, error) {
		if err := checkCtxAborted(ctx); err != nil {
			return false, err
		}
		curMatcher := matcher.cloneWithDir(dirAbs, dirRel)
		entries, err := os.ReadDir(dirAbs)
		if err != nil {
			// Skip unreadable subdirectories gracefully (matching ignore::WalkBuilder).
			if dirRel == "" {
				return false, err
			}
			return true, nil
		}
		// os.ReadDir already returns entries sorted by filename.
		for _, entry := range entries {
			if err := checkCtxAborted(ctx); err != nil {
				return false, err
			}
			name := entry.Name()
			isDir := entry.IsDir()
			if !isDir && entry.Type()&fs.ModeSymlink != 0 {
				// Do not follow directory symlinks to avoid infinite cycles.
				isDir = false
			}
			if isDir {
				if _, skip := alwaysSkippedDirs[name]; skip {
					continue
				}
			}

			var relPosix string
			if dirRel == "" {
				relPosix = name
			} else {
				relPosix = dirRel + "/" + name
			}

			if curMatcher.isIgnored(relPosix, isDir) {
				continue
			}

			absPath := filepath.Join(dirAbs, name)
			cont, err := fn(absPath, relPosix, isDir)
			if err != nil {
				return false, err
			}
			if !cont {
				return false, nil
			}
			if isDir {
				cont, err = walkDir(absPath, relPosix, curMatcher)
				if err != nil {
					return false, err
				}
				if !cont {
					return false, nil
				}
			}
		}
		return true, nil
	}

	_, err := walkDir(root, "", baseMatcher)
	return err
}

// --- FIND TOOL ---

// FindToolDetails captures optional truncation/limit details for find.
type FindToolDetails struct {
	Truncation         *TruncationResult `json:"truncation,omitempty"`
	ResultLimitReached *int              `json:"resultLimitReached,omitempty"`
}

// FindTool searches files/directories by glob pattern respecting .gitignore.
type FindTool struct {
	cwd         string
	description string
}

// NewFindTool creates a FindTool anchored at cwd.
func NewFindTool(cwd string) *FindTool {
	desc := fmt.Sprintf(
		"Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to %d results or %dKB (whichever is hit first).",
		defaultFindLimit, DefaultMaxBytes/1024,
	)
	return &FindTool{cwd: cwd, description: desc}
}

// CreateFindTool constructs a FindTool as an agent.Tool.
func CreateFindTool(cwd string) agent.Tool {
	return NewFindTool(cwd)
}

func (t *FindTool) Name() string                         { return "find" }
func (t *FindTool) Label() string                        { return "find" }
func (t *FindTool) Description() string                  { return t.description }
func (t *FindTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (t *FindTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"pattern": map[string]any{
				"type":        "string",
				"description": "Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth",
			},
			"path": map[string]any{
				"type":        "string",
				"description": "Directory to search in (default: current directory)",
			},
			"limit": map[string]any{
				"type":        "number",
				"description": "Maximum number of results (default: 1000)",
			},
		},
		"required": []string{"pattern"},
	}
}

func (t *FindTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	pattern, ok := stringArg(args, "pattern")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `pattern`")
	}
	searchDir, ok := stringArg(args, "path")
	if !ok || searchDir == "" {
		searchDir = "."
	}
	effectiveLimit := defaultFindLimit
	if l, ok := floatArg(args, "limit"); ok {
		effectiveLimit = max(int(math.Floor(l)), 1)
	}

	candidates := ReadCandidates(t.cwd, searchDir)
	chosen, err := findExistingCandidate(candidates)
	if err != nil {
		if os.IsNotExist(err) {
			return agent.ToolResult{}, fmt.Errorf("Path not found: %s", candidates[0].AbsolutePath)
		}
		return agent.ToolResult{}, fmt.Errorf("Could not check %s: %w", candidates[0].AbsolutePath, err)
	}

	effectivePattern := pattern
	if runtime.GOOS == "windows" {
		effectivePattern = strings.ReplaceAll(effectivePattern, `\`, "/")
	}
	for strings.HasPrefix(effectivePattern, "./") {
		effectivePattern = strings.TrimPrefix(effectivePattern, "./")
	}
	isPathPattern := strings.Contains(effectivePattern, "/")
	ignoreCase := effectivePattern == strings.ToLower(effectivePattern)
	globPattern := effectivePattern
	if strings.HasSuffix(globPattern, "/**") {
		globPattern += "/*"
	}
	re, err := compileGlobRegex(globPattern, ignoreCase, isPathPattern)
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Error parsing glob `%s`: %w", pattern, err)
	}

	var stored []string
	count := 0
	totalBytes := 0
	limitReached := false

	err = walkRespectingGitignore(ctx, chosen.AbsolutePath, func(_ string, relPosix string, isDir bool) (bool, error) {
		var matched bool
		if isPathPattern {
			matched = re.MatchString(relPosix)
		} else {
			base := relPosix
			if idx := strings.LastIndexByte(relPosix, '/'); idx >= 0 {
				base = relPosix[idx+1:]
			}
			matched = re.MatchString(base)
		}
		if !matched {
			return true, nil
		}
		if count >= effectiveLimit {
			limitReached = true
			return false, nil
		}
		display := relPosix
		if isDir {
			display += "/"
		}
		count++
		if totalBytes <= DefaultMaxBytes+1 {
			stored = append(stored, display)
		}
		totalBytes += len(display) + 1
		return true, nil
	})
	if err != nil {
		return agent.ToolResult{}, err
	}

	if count == 0 {
		return agent.TextToolResult("No files found matching pattern", false), nil
	}

	trunc := TruncateHead(strings.Join(stored, "\n"), math.MaxInt, DefaultMaxBytes)
	trunc.TotalLines = count
	if totalBytes > 0 {
		trunc.TotalBytes = totalBytes - 1
	}

	output := trunc.Content
	var details FindToolDetails
	var notices []string
	if limitReached {
		notices = append(notices, fmt.Sprintf("%d results limit reached. Use limit=%d for more, or refine pattern", effectiveLimit, effectiveLimit*2))
		lim := effectiveLimit
		details.ResultLimitReached = &lim
	}
	if trunc.Truncated {
		notices = append(notices, fmt.Sprintf("%s limit reached", FormatSize(DefaultMaxBytes)))
		tCopy := trunc
		details.Truncation = &tCopy
	}
	if len(notices) > 0 {
		output += fmt.Sprintf("\n\n[%s]", strings.Join(notices, ". "))
	}

	var detailsAny any = map[string]any{}
	if details.Truncation != nil || details.ResultLimitReached != nil {
		detailsAny = details
	}
	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(output)},
		Details: detailsAny,
	}, nil
}

// --- GREP TOOL ---

// GrepToolDetails captures truncation/limit details compatible with web/tools.mjs searchResult.
type GrepToolDetails struct {
	Truncation        *TruncationResult `json:"truncation,omitempty"`
	MatchLimitReached *int              `json:"matchLimitReached,omitempty"`
	LinesTruncated    *bool             `json:"linesTruncated,omitempty"`
}

type globFilter struct {
	negated           bool
	matchBasenameOnly bool
	re                *regexp.Regexp
}

func compileGlobFilter(raw string) (*globFilter, error) {
	s := strings.ReplaceAll(raw, `\`, "/")
	negated := false
	if rest, ok := strings.CutPrefix(s, "!"); ok {
		negated = true
		s = rest
	}
	for strings.HasPrefix(s, "./") {
		s = strings.TrimPrefix(s, "./")
	}
	basenameOnly := !strings.Contains(s, "/")
	re, err := compileGlobRegex(s, false, true)
	if err != nil {
		return nil, fmt.Errorf("Invalid glob pattern `%s`: %w", raw, err)
	}
	return &globFilter{
		negated:           negated,
		matchBasenameOnly: basenameOnly,
		re:                re,
	}, nil
}

func (f *globFilter) matches(relPosix string) bool {
	target := relPosix
	if f.matchBasenameOnly {
		if idx := strings.LastIndexByte(relPosix, '/'); idx >= 0 {
			target = relPosix[idx+1:]
		}
	}
	m := f.re.MatchString(target)
	if f.negated {
		return !m
	}
	return m
}

type grepCollector struct {
	effectiveLimit     int
	contextLines       int
	matchCount         int
	matchLimitReached  bool
	linesTruncated     bool
	outputLines        []string
	outputBytes        int
	outputLineCount    int
	limitHit           bool
	trailingContextEnd int
	lastFile           string
	done               bool
}

func (c *grepCollector) pushLine(relPath string, lineNum int, rawLine string, isMatch bool) {
	c.lastFile = relPath
	sanitized := strings.TrimSuffix(strings.TrimSuffix(rawLine, "\n"), "\r")
	truncText, wasTrunc := TruncateLine(sanitized, GrepMaxLineLength)
	if wasTrunc {
		c.linesTruncated = true
	}
	var formatted string
	if isMatch {
		formatted = fmt.Sprintf("%s:%d: %s", relPath, lineNum, truncText)
	} else {
		formatted = fmt.Sprintf("%s-%d- %s", relPath, lineNum, truncText)
	}
	if c.outputBytes <= DefaultMaxBytes+1 {
		c.outputLines = append(c.outputLines, formatted)
	}
	c.outputBytes += len(formatted) + 1
	c.outputLineCount++
}

func (c *grepCollector) onLine(relPath string, lineNum int, text string, isMatch bool) bool {
	if c.done {
		return false
	}
	if !c.limitHit {
		c.pushLine(relPath, lineNum, text, isMatch)
		if !isMatch {
			return true
		}
		c.matchCount++
		if c.matchCount >= c.effectiveLimit {
			c.limitHit = true
			c.trailingContextEnd = lineNum + c.contextLines
		}
		return true
	}

	inWindow := c.lastFile == relPath && lineNum <= c.trailingContextEnd
	if inWindow {
		c.pushLine(relPath, lineNum, text, false)
	}
	if isMatch {
		c.matchLimitReached = true
	}
	if c.matchLimitReached && !(inWindow && lineNum < c.trailingContextEnd) {
		c.done = true
		return false
	}
	return true
}

func isBinaryData(data []byte) bool {
	sample := data
	if len(sample) > 8192 {
		sample = sample[:8192]
	}
	return bytes.IndexByte(sample, 0) >= 0
}

func grepSearchFile(ctx context.Context, absPath, relPath string, re *regexp.Regexp, c *grepCollector) error {
	if err := checkCtxAborted(ctx); err != nil {
		return err
	}
	data, err := os.ReadFile(absPath)
	if err != nil {
		return nil // skip unreadable file
	}
	if isBinaryData(data) {
		return nil
	}
	text := string(data)
	text = strings.TrimPrefix(text, "\uFEFF")
	lines := strings.Split(text, "\n")
	if strings.HasSuffix(text, "\n") && len(lines) > 0 {
		lines = lines[:len(lines)-1]
	}
	if len(lines) == 0 {
		return nil
	}

	// First pass: find matching line indices (0-based)
	matchFlags := make([]bool, len(lines))
	anyMatch := false
	for i, line := range lines {
		if i&1023 == 0 {
			if err := checkCtxAborted(ctx); err != nil {
				return err
			}
		}
		clean := strings.TrimSuffix(line, "\r")
		if re.MatchString(clean) {
			matchFlags[i] = true
			anyMatch = true
		}
	}
	if !anyMatch {
		return nil
	}

	// Determine which lines should be emitted (matches + context window)
	emitFlags := make([]bool, len(lines))
	for i, matched := range matchFlags {
		if !matched {
			continue
		}
		start := max(i-c.contextLines, 0)
		end := min(i+c.contextLines, len(lines)-1)
		for j := start; j <= end; j++ {
			emitFlags[j] = true
		}
	}

	for i, emit := range emitFlags {
		if !emit {
			continue
		}
		if !c.onLine(relPath, i+1, lines[i], matchFlags[i]) {
			break
		}
	}
	return nil
}

// GrepTool performs fast regex or literal content search honoring .gitignore.
type GrepTool struct {
	cwd         string
	description string
}

// NewGrepTool creates a GrepTool anchored at cwd.
func NewGrepTool(cwd string) *GrepTool {
	desc := fmt.Sprintf(
		"Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to %d matches or %dKB (whichever is hit first). Long lines are truncated to %d chars.",
		defaultGrepLimit, DefaultMaxBytes/1024, GrepMaxLineLength,
	)
	return &GrepTool{cwd: cwd, description: desc}
}

// CreateGrepTool constructs a GrepTool as an agent.Tool.
func CreateGrepTool(cwd string) agent.Tool {
	return NewGrepTool(cwd)
}

func (t *GrepTool) Name() string                         { return "grep" }
func (t *GrepTool) Label() string                        { return "grep" }
func (t *GrepTool) Description() string                  { return t.description }
func (t *GrepTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (t *GrepTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"pattern": map[string]any{
				"type":        "string",
				"description": "Search pattern (regex or literal string)",
			},
			"path": map[string]any{
				"type":        "string",
				"description": "Directory or file to search (default: current directory)",
			},
			"glob": map[string]any{
				"type":        "string",
				"description": "Filter files by glob pattern relative to path, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth",
			},
			"ignoreCase": map[string]any{
				"type":        "boolean",
				"description": "Case-insensitive search (default: false)",
			},
			"literal": map[string]any{
				"type":        "boolean",
				"description": "Treat pattern as literal string instead of regex (default: false)",
			},
			"context": map[string]any{
				"type":        "number",
				"description": "Number of lines to show before and after each match (default: 0)",
			},
			"limit": map[string]any{
				"type":        "number",
				"description": "Maximum number of matches to return (default: 100)",
			},
		},
		"required": []string{"pattern"},
	}
}

func (t *GrepTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	pattern, ok := stringArg(args, "pattern")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `pattern`")
	}
	searchDir, ok := stringArg(args, "path")
	if !ok || searchDir == "" {
		searchDir = "."
	}
	globPattern, hasGlob := stringArg(args, "glob")
	ignoreCase, _ := boolArg(args, "ignoreCase")
	literal, _ := boolArg(args, "literal")
	contextLines := 0
	if c, ok := floatArg(args, "context"); ok && c > 0 {
		contextLines = min(int(math.Floor(c)), 1_000_000)
	}
	effectiveLimit := defaultGrepLimit
	if l, ok := floatArg(args, "limit"); ok {
		effectiveLimit = max(int(math.Floor(l)), 1)
	}

	candidates := ReadCandidates(t.cwd, searchDir)
	chosen, err := findExistingCandidate(candidates)
	if err != nil {
		if os.IsNotExist(err) {
			return agent.ToolResult{}, fmt.Errorf("Path not found: %s", candidates[0].AbsolutePath)
		}
		return agent.ToolResult{}, fmt.Errorf("Could not check %s: %w", candidates[0].AbsolutePath, err)
	}
	info, err := os.Stat(chosen.AbsolutePath)
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Could not check %s: %w", chosen.AbsolutePath, err)
	}

	var filter *globFilter
	if hasGlob && globPattern != "" {
		filter, err = compileGlobFilter(globPattern)
		if err != nil {
			return agent.ToolResult{}, err
		}
	}

	expr := pattern
	if literal {
		expr = regexp.QuoteMeta(expr)
	}
	if ignoreCase {
		expr = "(?i)" + expr
	}
	re, err := regexp.Compile(expr)
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Invalid search pattern: %w", err)
	}

	collector := &grepCollector{
		effectiveLimit: effectiveLimit,
		contextLines:   contextLines,
	}

	if !info.IsDir() {
		rel := filepath.Base(chosen.AbsolutePath)
		if err := grepSearchFile(ctx, chosen.AbsolutePath, rel, re, collector); err != nil {
			return agent.ToolResult{}, err
		}
	} else {
		err = walkRespectingGitignore(ctx, chosen.AbsolutePath, func(absPath, relPosix string, isDir bool) (bool, error) {
			if collector.done {
				return false, nil
			}
			if isDir {
				return true, nil
			}
			if filter != nil && !filter.matches(relPosix) {
				return true, nil
			}
			if err := grepSearchFile(ctx, absPath, relPosix, re, collector); err != nil {
				return false, err
			}
			return !collector.done, nil
		})
		if err != nil {
			return agent.ToolResult{}, err
		}
	}

	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}

	if collector.matchCount == 0 {
		return agent.TextToolResult("No matches found", false), nil
	}

	rawOutput := strings.Join(collector.outputLines, "\n")
	trunc := TruncateHead(rawOutput, math.MaxInt, DefaultMaxBytes)
	trunc.TotalLines = collector.outputLineCount
	if collector.outputBytes > 0 {
		trunc.TotalBytes = collector.outputBytes - 1
	}

	output := trunc.Content
	var details GrepToolDetails
	var notices []string

	if collector.matchLimitReached {
		notices = append(notices, fmt.Sprintf("%d matches limit reached. Use limit=%d for more, or refine pattern", effectiveLimit, effectiveLimit*2))
		lim := effectiveLimit
		details.MatchLimitReached = &lim
	}
	if trunc.Truncated {
		notices = append(notices, fmt.Sprintf("%s limit reached", FormatSize(DefaultMaxBytes)))
		tCopy := trunc
		details.Truncation = &tCopy
	}
	if collector.linesTruncated {
		notices = append(notices, fmt.Sprintf("Some lines truncated to %d chars. Use read tool to see full lines", GrepMaxLineLength))
		lt := true
		details.LinesTruncated = &lt
	}
	if len(notices) > 0 {
		output += fmt.Sprintf("\n\n[%s]", strings.Join(notices, ". "))
	}

	var detailsAny any = map[string]any{}
	if details.Truncation != nil || details.MatchLimitReached != nil || details.LinesTruncated != nil {
		detailsAny = details
	}
	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(output)},
		Details: detailsAny,
	}, nil
}
