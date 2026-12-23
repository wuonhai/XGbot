package tools

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/agent"
)

func TestReadToolTextPaginationAndImages(t *testing.T) {
	dir := t.TempDir()
	rt := CreateReadTool(dir)
	if rt.ExecutionMode() != agent.ToolExecParallel {
		t.Fatalf("read should be parallel")
	}

	// Create 10-line text file
	var lines []string
	for i := 1; i <= 10; i++ {
		lines = append(lines, fmt.Sprintf("line %d", i))
	}
	txtPath := filepath.Join(dir, "sample.txt")
	if err := os.WriteFile(txtPath, []byte(strings.Join(lines, "\n")), 0o644); err != nil {
		t.Fatal(err)
	}

	// Paginated read: offset=3, limit=4 -> lines 3..6 + continuation hint offset=7
	res, err := rt.Execute(context.Background(), "c1", map[string]any{
		"path":   "sample.txt",
		"offset": 3,
		"limit":  4,
	}, nil)
	if err != nil {
		t.Fatalf("read failed: %v", err)
	}
	got := res.Content[0].Text
	if !strings.Contains(got, "line 3\nline 4\nline 5\nline 6") {
		t.Fatalf("unexpected paginated content: %q", got)
	}
	if !strings.Contains(got, "4 more lines in file. Use offset=7 to continue.") {
		t.Fatalf("missing continuation hint: %q", got)
	}

	// Out-of-range offset returns error
	if _, err := rt.Execute(context.Background(), "c2", map[string]any{
		"path":   "sample.txt",
		"offset": 99,
	}, nil); err == nil {
		t.Fatalf("expected error for offset beyond EOF")
	}

	// Image magic bytes detection (PNG, JPEG, GIF, WEBP)
	images := []struct {
		name string
		data []byte
		mime string
	}{
		{"a.png", []byte{0x89, 'P', 'N', 'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00}, "image/png"},
		{"b.jpg", []byte{0xFF, 0xD8, 0xFF, 0xE0, 0x00}, "image/jpeg"},
		{"c.gif", []byte("GIF89a\x01\x00"), "image/gif"},
		{"d.webp", []byte("RIFF\x00\x00\x00\x00WEBP\x00"), "image/webp"},
	}
	for _, img := range images {
		if err := os.WriteFile(filepath.Join(dir, img.name), img.data, 0o644); err != nil {
			t.Fatal(err)
		}
		ires, err := rt.Execute(context.Background(), "img", map[string]any{"path": img.name}, nil)
		if err != nil {
			t.Fatalf("read image %s failed: %v", img.name, err)
		}
		if len(ires.Content) != 2 || ires.Content[1].Type != "image" || ires.Content[1].MimeType != img.mime {
			t.Fatalf("unexpected image blocks for %s: %+v", img.name, ires.Content)
		}
	}

	// Head truncation on >2000 lines
	bigLines := make([]string, 2050)
	for i := range bigLines {
		bigLines[i] = fmt.Sprintf("row-%d", i+1)
	}
	if err := os.WriteFile(filepath.Join(dir, "big.txt"), []byte(strings.Join(bigLines, "\n")), 0o644); err != nil {
		t.Fatal(err)
	}
	bres, err := rt.Execute(context.Background(), "big", map[string]any{"path": "big.txt"}, nil)
	if err != nil {
		t.Fatalf("read big failed: %v", err)
	}
	if !strings.Contains(bres.Content[0].Text, "Use offset=2001 to continue.") {
		t.Fatalf("expected offset=2001 hint, got tail: %q", bres.Content[0].Text[len(bres.Content[0].Text)-120:])
	}
}

func TestWriteAndEditToolFullFeatures(t *testing.T) {
	dir := t.TempDir()
	wt := CreateWriteTool(dir)
	et := CreateEditTool(dir)

	if wt.ExecutionMode() != agent.ToolExecSequential || et.ExecutionMode() != agent.ToolExecSequential {
		t.Fatalf("write and edit must be sequential")
	}

	// Write creates nested parent dirs
	wres, err := wt.Execute(context.Background(), "w1", map[string]any{
		"path":    "nested/sub/doc.txt",
		"content": "\uFEFFline1\r\n“smart quote” — dash  \r\nline3\r\nline4\r\n",
	}, nil)
	if err != nil {
		t.Fatalf("write failed: %v", err)
	}
	if !strings.Contains(wres.Content[0].Text, "Successfully wrote to") {
		t.Fatalf("unexpected write response: %q", wres.Content[0].Text)
	}

	// Fuzzy edit + CRLF & BOM preservation
	eres, err := et.Execute(context.Background(), "e1", map[string]any{
		"path": "nested/sub/doc.txt",
		"edits": []any{
			map[string]any{
				"oldText": `"smart quote" - dash`,
				"newText": "plain quote\ninserted",
			},
		},
	}, nil)
	if err != nil {
		t.Fatalf("fuzzy edit failed: %v", err)
	}

	raw, err := os.ReadFile(filepath.Join(dir, "nested", "sub", "doc.txt"))
	if err != nil {
		t.Fatal(err)
	}
	gotContent := string(raw)
	if !strings.HasPrefix(gotContent, "\uFEFF") {
		t.Fatalf("UTF-8 BOM was not preserved: %q", gotContent)
	}
	wantContent := "\uFEFFline1\r\nplain quote\r\ninserted\r\nline3\r\nline4\r\n"
	if gotContent != wantContent {
		t.Fatalf("CRLF/content mismatch:\ngot:  %q\nwant: %q", gotContent, wantContent)
	}

	// Check Details JSON structure for web/tools.mjs editBody (`details.diff`)
	detailsBytes, err := json.Marshal(eres.Details)
	if err != nil {
		t.Fatal(err)
	}
	var detailsMap map[string]any
	if err := json.Unmarshal(detailsBytes, &detailsMap); err != nil {
		t.Fatal(err)
	}
	diffStr, _ := detailsMap["diff"].(string)
	patchStr, _ := detailsMap["patch"].(string)
	if !strings.Contains(diffStr, "+") || !strings.Contains(diffStr, "-") {
		t.Fatalf("expected +/- lines in details.diff: %q", diffStr)
	}
	if !strings.Contains(patchStr, "@@") {
		t.Fatalf("expected unified patch hunk in details.patch: %q", patchStr)
	}

	// Legacy snake_case old_text / new_text
	if _, err := et.Execute(context.Background(), "e2", map[string]any{
		"path":     "nested/sub/doc.txt",
		"old_text": "line3",
		"new_text": "LINE_THREE",
	}, nil); err != nil {
		t.Fatalf("legacy snake_case edit failed: %v", err)
	}

	// Legacy camelCase oldText / newText
	if _, err := et.Execute(context.Background(), "e3", map[string]any{
		"path":    "nested/sub/doc.txt",
		"oldText": "line4",
		"newText": "LINE_FOUR",
	}, nil); err != nil {
		t.Fatalf("legacy camelCase edit failed: %v", err)
	}

	// Error cases: not found, ambiguous, overlapping
	if err := os.WriteFile(filepath.Join(dir, "err.txt"), []byte("dup\nmid\ndup\nabcdef\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := et.Execute(context.Background(), "e4", map[string]any{
		"path":    "err.txt",
		"oldText": "missing",
		"newText": "x",
	}, nil); err == nil || !strings.Contains(err.Error(), "Could not find") {
		t.Fatalf("expected not-found error, got: %v", err)
	}
	if _, err := et.Execute(context.Background(), "e5", map[string]any{
		"path":    "err.txt",
		"oldText": "dup",
		"newText": "x",
	}, nil); err == nil || !strings.Contains(err.Error(), "Found 2 occurrences") {
		t.Fatalf("expected ambiguous error, got: %v", err)
	}
	if _, err := et.Execute(context.Background(), "e6", map[string]any{
		"path": "err.txt",
		"edits": []any{
			map[string]any{"oldText": "abcd", "newText": "1"},
			map[string]any{"oldText": "cdef", "newText": "2"},
		},
	}, nil); err == nil || !strings.Contains(err.Error(), "overlap") {
		t.Fatalf("expected overlap error, got: %v", err)
	}
}

func TestLsFindGrepAndGitignore(t *testing.T) {
	dir := t.TempDir()
	mustMkdir := func(rel string) {
		if err := os.MkdirAll(filepath.Join(dir, rel), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	mustWrite := func(rel, content string) {
		p := filepath.Join(dir, rel)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	mustMkdir(".git")
	mustMkdir("node_modules/pkg")
	mustMkdir("target/debug")
	mustWrite(".gitignore", "*.ignored\nbuild/\n")
	mustWrite(".env", "SECRET=1\n")
	mustWrite("Beta.txt", "hello world\nneedle alpha\nfooter\n")
	mustWrite("alpha.go", "package main\n// NEEDLE beta\nvar x = 1\n")
	mustWrite("skip.ignored", "needle should be ignored\n")
	mustWrite("build/out.go", "needle in ignored dir\n")
	mustWrite("node_modules/pkg/index.js", "needle in node_modules\n")
	mustWrite("target/debug/app.rs", "needle in target\n")
	mustWrite(".git/config", "needle in git\n")
	mustWrite("src/sub/deep.go", "line1\nline2 needle deep\nline3\n"+strings.Repeat("x", 600)+" needle long\n")
	mustWrite("bin.dat", "needle\x00binary")

	// 1. ls
	lsTool := CreateLsTool(dir)
	lsRes, err := lsTool.Execute(context.Background(), "ls1", map[string]any{}, nil)
	if err != nil {
		t.Fatalf("ls failed: %v", err)
	}
	lsOut := lsRes.Content[0].Text
	if !strings.Contains(lsOut, ".env") || !strings.Contains(lsOut, "src/") {
		t.Fatalf("ls should include dotfiles and trailing slash on dirs: %q", lsOut)
	}
	// Case-insensitive sort: alpha.go before Beta.txt
	if strings.Index(lsOut, "alpha.go") > strings.Index(lsOut, "Beta.txt") {
		t.Fatalf("ls not sorted case-insensitively: %q", lsOut)
	}

	// ls with limit
	lsLim, err := lsTool.Execute(context.Background(), "ls2", map[string]any{"limit": 2}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(lsLim.Content[0].Text, "2 entries limit reached") {
		t.Fatalf("expected ls limit notice: %q", lsLim.Content[0].Text)
	}

	// 2. find
	findTool := CreateFindTool(dir)
	findRes, err := findTool.Execute(context.Background(), "f1", map[string]any{"pattern": "*.go"}, nil)
	if err != nil {
		t.Fatalf("find failed: %v", err)
	}
	findOut := findRes.Content[0].Text
	if !strings.Contains(findOut, "alpha.go") || !strings.Contains(findOut, "src/sub/deep.go") {
		t.Fatalf("find missing expected .go files: %q", findOut)
	}
	if strings.Contains(findOut, "build/out.go") || strings.Contains(findOut, "node_modules") || strings.Contains(findOut, "target") || strings.Contains(findOut, ".git") {
		t.Fatalf("find leaked ignored/skipped paths: %q", findOut)
	}

	// find with ctx cancellation
	cancelledCtx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := findTool.Execute(cancelledCtx, "f2", map[string]any{"pattern": "*"}, nil); err == nil {
		t.Fatalf("expected error on cancelled ctx")
	}

	// 3. grep
	grepTool := CreateGrepTool(dir)
	grepRes, err := grepTool.Execute(context.Background(), "g1", map[string]any{
		"pattern":    "needle",
		"ignoreCase": true,
		"context":    1,
	}, nil)
	if err != nil {
		t.Fatalf("grep failed: %v", err)
	}
	grepOut := grepRes.Content[0].Text
	// Compatible with web/tools.mjs searchBody: path:line: text for hits, path-line- text for context
	if !strings.Contains(grepOut, "Beta.txt:2: needle alpha") {
		t.Fatalf("missing hit line: %q", grepOut)
	}
	if !strings.Contains(grepOut, "Beta.txt-1- hello world") || !strings.Contains(grepOut, "Beta.txt-3- footer") {
		t.Fatalf("missing context lines: %q", grepOut)
	}
	if !strings.Contains(grepOut, "alpha.go:2: // NEEDLE beta") {
		t.Fatalf("ignoreCase failed: %q", grepOut)
	}
	if strings.Contains(grepOut, "skip.ignored") || strings.Contains(grepOut, "build/out.go") ||
		strings.Contains(grepOut, "node_modules") || strings.Contains(grepOut, "target") ||
		strings.Contains(grepOut, ".git") || strings.Contains(grepOut, "bin.dat") {
		t.Fatalf("grep leaked ignored/skipped/binary files: %q", grepOut)
	}
	if !strings.Contains(grepOut, "... [truncated]") {
		t.Fatalf("expected long line truncation in grep: %q", grepOut)
	}

	// grep with glob filter and literal mode
	grepGlob, err := grepTool.Execute(context.Background(), "g2", map[string]any{
		"pattern": "var x = 1",
		"glob":    "*.go",
		"literal": true,
	}, nil)
	if err != nil {
		t.Fatalf("grep glob failed: %v", err)
	}
	if strings.TrimSpace(grepGlob.Content[0].Text) != "alpha.go:3: var x = 1" {
		t.Fatalf("unexpected grep glob output: %q", grepGlob.Content[0].Text)
	}

	// grep with limit
	grepLim, err := grepTool.Execute(context.Background(), "g3", map[string]any{
		"pattern":    "needle",
		"ignoreCase": true,
		"limit":      2,
	}, nil)
	if err != nil {
		t.Fatalf("grep limit failed: %v", err)
	}
	if !strings.Contains(grepLim.Content[0].Text, "2 matches limit reached") {
		t.Fatalf("expected match limit notice: %q", grepLim.Content[0].Text)
	}
}
