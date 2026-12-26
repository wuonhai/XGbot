package tools

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
	"unicode"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
)

const (
	searchTranscriptsMaxFiles   = 80
	searchTranscriptsMaxMatches = 20
	searchTranscriptsDefLimit   = 8
	searchTranscriptsMaxLineB   = 2 * 1024 * 1024
)

// CreateSearchTranscriptsTool creates a read-only tool for searching historical transcripts.
func CreateSearchTranscriptsTool(sessionsDir string) agent.Tool {
	return &searchTranscriptsTool{sessionsDir: sessionsDir}
}

// CreateSearchTranscriptsToolWithStore creates a read-only tool backed by SQLite WAL FTS5.
func CreateSearchTranscriptsToolWithStore(sessionsDir string, st *store.LazyStore) agent.Tool {
	return &searchTranscriptsTool{sessionsDir: sessionsDir, lazyStore: st}
}

type searchTranscriptsTool struct {
	sessionsDir string
	lazyStore   *store.LazyStore
}

func (t *searchTranscriptsTool) Name() string                         { return "search_transcripts" }
func (t *searchTranscriptsTool) Label() string                        { return "检索历史对话" }
func (t *searchTranscriptsTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }

func (t *searchTranscriptsTool) Description() string {
	return "Search raw historical conversation transcripts across past sessions by keyword or phrase. Use this alongside memory notes when you need exact quotes, dates, numbers, or decisions from earlier sessions."
}

func (t *searchTranscriptsTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"query": map[string]any{
				"type":        "string",
				"description": "Keywords or phrase to search for in historical transcripts.",
			},
			"days": map[string]any{
				"type":        "integer",
				"description": "Optional: restrict search to sessions updated in the last N days (0 = all).",
			},
			"limit": map[string]any{
				"type":        "integer",
				"description": "Maximum number of matched excerpts to return (default 8, max 20).",
			},
		},
		"required": []string{"query"},
	}
}

type transcriptHit struct {
	SessionID string `json:"session_id"`
	Date      string `json:"date"`
	Role      string `json:"role"`
	Snippet   string `json:"snippet"`
	Score     int    `json:"score"`
	Timestamp int64  `json:"timestamp"`
}

func (t *searchTranscriptsTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := checkCtxAborted(ctx); err != nil {
		return agent.ToolResult{}, err
	}
	query, _ := stringArg(args, "query")
	query = strings.TrimSpace(query)
	if query == "" {
		return agent.ToolResult{}, fmt.Errorf("search_transcripts requires a non-empty query")
	}
	limit := searchTranscriptsDefLimit
	if v, ok := floatArg(args, "limit"); ok && int(v) > 0 {
		limit = int(v)
		if limit > searchTranscriptsMaxMatches {
			limit = searchTranscriptsMaxMatches
		}
	}
	var cutoff time.Time
	if v, ok := floatArg(args, "days"); ok && int(v) > 0 {
		cutoff = time.Now().Add(-time.Duration(int(v)) * 24 * time.Hour)
	}

	if t.lazyStore != nil {
		if st, err := t.lazyStore.Get(); err == nil && st != nil {
			ftsHits, fErr := st.SearchFTS(query, "session", limit*2)
			if fErr == nil {
				var hits transcriptHits
				cutoffMs := int64(0)
				if !cutoff.IsZero() {
					cutoffMs = cutoff.UnixMilli()
				}
				for _, h := range ftsHits {
					if cutoffMs > 0 && h.UpdatedMs < cutoffMs {
						continue
					}
					dateStr := time.UnixMilli(h.UpdatedMs).Local().Format("2006-01-02 15:04")
					hits = append(hits, transcriptHit{
						SessionID: h.SessionID,
						Date:      dateStr,
						Role:      "transcript",
						Snippet:   h.Snippet,
						Score:     100,
						Timestamp: h.UpdatedMs,
					})
					if len(hits) >= limit {
						break
					}
				}
				if len(hits) == 0 {
					return agent.ToolResult{
						Content: []ai.ContentBlock{ai.TextBlock(fmt.Sprintf("未在历史会话索引中找到与「%s」相关的记录。", query))},
						Details: map[string]any{"query": query, "backend": "sqlite_fts5", "hits": transcriptHits{}},
					}, nil
				}
				var b strings.Builder
				fmt.Fprintf(&b, "在历史对话中找到 %d 条相关原文：\n", len(hits))
				for i, h := range hits {
					fmt.Fprintf(&b, "\n%d. [%s | session:%s]\n%s\n", i+1, h.Date, h.SessionID, h.Snippet)
				}
				return agent.ToolResult{
					Content: []ai.ContentBlock{ai.TextBlock(strings.TrimSpace(b.String()))},
					Details: map[string]any{"query": query, "backend": "sqlite_fts5", "hits": hits},
				}, nil
			}
		}
	}

	hits, filesScanned, err := SearchTranscriptFiles(ctx, t.sessionsDir, query, cutoff, limit)
	if err != nil {
		return agent.ToolResult{}, err
	}
	if len(hits) == 0 {
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(fmt.Sprintf("未在最近 %d 个历史会话中找到与「%s」相关的记录。", filesScanned, query))},
			Details: map[string]any{"query": query, "files_scanned": filesScanned, "hits": transcriptHits{}},
		}, nil
	}

	var b strings.Builder
	fmt.Fprintf(&b, "在历史对话中找到 %d 条相关原文（扫描 %d 个会话）：\n", len(hits), filesScanned)
	for i, h := range hits {
		roleLabel := "助手"
		if h.Role == "user" {
			roleLabel = "用户"
		}
		fmt.Fprintf(&b, "\n%d. [%s | session:%s | %s]\n%s\n", i+1, h.Date, h.SessionID, roleLabel, h.Snippet)
	}
	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(strings.TrimSpace(b.String()))},
		Details: map[string]any{"query": query, "files_scanned": filesScanned, "hits": transcriptHits(hits)},
	}, nil
}

// SearchTranscriptFiles scans session JSONL transcripts under sessionsDir and returns top scored matches.
func SearchTranscriptFiles(ctx context.Context, sessionsDir, query string, cutoff time.Time, limit int) ([]transcriptHit, int, error) {
	if strings.TrimSpace(sessionsDir) == "" {
		return nil, 0, nil
	}
	entries, err := os.ReadDir(sessionsDir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, 0, nil
		}
		return nil, 0, err
	}
	type fileMeta struct {
		path    string
		modTime time.Time
	}
	var files []fileMeta
	for _, de := range entries {
		if de.IsDir() || !strings.HasSuffix(strings.ToLower(de.Name()), ".jsonl") {
			continue
		}
		info, err := de.Info()
		if err != nil {
			continue
		}
		if !cutoff.IsZero() && info.ModTime().Before(cutoff) {
			continue
		}
		files = append(files, fileMeta{
			path:    filepath.Join(sessionsDir, de.Name()),
			modTime: info.ModTime(),
		})
	}
	sort.Slice(files, func(i, j int) bool { return files[i].modTime.After(files[j].modTime) })
	if len(files) > searchTranscriptsMaxFiles {
		files = files[:searchTranscriptsMaxFiles]
	}

	normQuery := strings.ToLower(strings.Join(strings.Fields(query), " "))
	terms := transcriptTerms(normQuery)
	var hits []transcriptHit

	for _, fm := range files {
		if err := checkCtxAborted(ctx); err != nil {
			return nil, 0, err
		}
		sid := strings.TrimSuffix(filepath.Base(fm.path), ".jsonl")
		f, err := os.Open(fm.path)
		if err != nil {
			continue
		}
		scanner := bufio.NewScanner(f)
		scanner.Buffer(make([]byte, 64*1024), searchTranscriptsMaxLineB)
		for scanner.Scan() {
			line := scanner.Bytes()
			var rec struct {
				Type      string `json:"type"`
				ID        string `json:"id"`
				Timestamp string `json:"timestamp"`
				Message   *struct {
					Role      string            `json:"role"`
					Timestamp int64             `json:"timestamp"`
					Content   []ai.ContentBlock `json:"content"`
				} `json:"message"`
			}
			if err := json.Unmarshal(line, &rec); err != nil {
				continue
			}
			if rec.Type == "session" && rec.ID != "" {
				sid = rec.ID
				continue
			}
			if rec.Type != "message" || rec.Message == nil {
				continue
			}
			if rec.Message.Role != "user" && rec.Message.Role != "assistant" {
				continue
			}
			var tb strings.Builder
			for _, blk := range rec.Message.Content {
				if blk.Type == "text" && blk.Text != "" {
					if tb.Len() > 0 {
						tb.WriteByte('\n')
					}
					tb.WriteString(blk.Text)
				}
			}
			rawText := strings.TrimSpace(tb.String())
			if rawText == "" {
				continue
			}
			lower := strings.ToLower(rawText)
			score := 0
			matchIdx := strings.Index(lower, normQuery)
			if matchIdx >= 0 {
				score += 100
			}
			if len(terms) > 0 {
				bodyTerms := transcriptTerms(lower)
				overlap := 0
				for term := range terms {
					if _, ok := bodyTerms[term]; ok {
						overlap++
					}
				}
				if overlap > 0 {
					score += overlap * 12
				}
			}
			if score == 0 {
				continue
			}
			ts := rec.Message.Timestamp
			dateStr := fm.modTime.Format("2006-01-02 15:04")
			if ts > 0 {
				dateStr = time.UnixMilli(ts).Format("2006-01-02 15:04")
			} else if tParsed, err := time.Parse(time.RFC3339, rec.Timestamp); err == nil {
				ts = tParsed.UnixMilli()
				dateStr = tParsed.Local().Format("2006-01-02 15:04")
			}
			hits = append(hits, transcriptHit{
				SessionID: sid,
				Date:      dateStr,
				Role:      rec.Message.Role,
				Snippet:   extractExcerpt(rawText, normQuery, 220),
				Score:     score,
				Timestamp: ts,
			})
		}
		_ = f.Close()
	}

	sort.Slice(hits, func(i, j int) bool {
		if hits[i].Score != hits[j].Score {
			return hits[i].Score > hits[j].Score
		}
		return hits[i].Timestamp > hits[j].Timestamp
	})
	if len(hits) > limit {
		hits = hits[:limit]
	}
	return hits, len(files), nil
}

func transcriptTerms(s string) map[string]struct{} {
	out := make(map[string]struct{})
	words := strings.FieldsFunc(s, func(r rune) bool {
		return !unicode.IsLetter(r) && !unicode.IsDigit(r)
	})
	for _, w := range words {
		if w == "" {
			continue
		}
		ascii := true
		for i := 0; i < len(w); i++ {
			if w[i] >= 0x80 {
				ascii = false
				break
			}
		}
		if ascii {
			if len(w) > 1 {
				out[w] = struct{}{}
			}
		} else {
			runes := []rune(w)
			for i := 0; i+1 < len(runes); i++ {
				out[string(runes[i:i+2])] = struct{}{}
			}
		}
	}
	return out
}

func extractExcerpt(raw, normQuery string, maxRunes int) string {
	clean := strings.Join(strings.Fields(raw), " ")
	runes := []rune(clean)
	if len(runes) <= maxRunes {
		return clean
	}
	lowerRunes := []rune(strings.ToLower(clean))
	qRunes := []rune(normQuery)
	center := 0
	if len(qRunes) > 0 {
		for i := 0; i+len(qRunes) <= len(lowerRunes); i++ {
			match := true
			for j := range qRunes {
				if lowerRunes[i+j] != qRunes[j] {
					match = false
					break
				}
			}
			if match {
				center = i
				break
			}
		}
	}
	start := center - maxRunes/3
	if start < 0 {
		start = 0
	}
	end := start + maxRunes
	if end > len(runes) {
		end = len(runes)
		start = end - maxRunes
		if start < 0 {
			start = 0
		}
	}
	prefix := ""
	suffix := ""
	if start > 0 {
		prefix = "…"
	}
	if end < len(runes) {
		suffix = "…"
	}
	return prefix + string(runes[start:end]) + suffix
}
