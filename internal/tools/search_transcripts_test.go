package tools

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestSearchTranscriptsFindsCJKAndEnglishMatches(t *testing.T) {
	dir := t.TempDir()
	now := time.Now().UnixMilli()
	lines := []map[string]any{
		{"type": "session", "id": "sess-north-1", "timestamp": time.Now().Format(time.RFC3339)},
		{"type": "message", "id": "m1", "message": map[string]any{
			"role": "user", "timestamp": now - 60_000,
			"content": []map[string]any{{"type": "text", "text": "北店的美团平台抽佣率确认改为 9% 了吗？"}},
		}},
		{"type": "message", "id": "m2", "message": map[string]any{
			"role": "assistant", "timestamp": now - 30_000,
			"content": []map[string]any{{"type": "text", "text": "已核对合同原件：北店美团外卖抽佣率为 9%，每月 5 日统一对账。"}},
		}},
	}
	var raw strings.Builder
	for _, l := range lines {
		b, _ := json.Marshal(l)
		raw.Write(b)
		raw.WriteByte('\n')
	}
	if err := os.WriteFile(filepath.Join(dir, "sess-north-1.jsonl"), []byte(raw.String()), 0o600); err != nil {
		t.Fatal(err)
	}

	tool := CreateSearchTranscriptsTool(dir)
	res, err := tool.Execute(context.Background(), "tc-1", map[string]any{
		"query": "北店 美团 抽佣",
		"limit": 5,
	}, nil)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(res.Content) == 0 || !strings.Contains(res.Content[0].Text, "sess-north-1") || !strings.Contains(res.Content[0].Text, "9%") {
		t.Fatalf("expected match snippet with session id and 9%%, got %#v", res.Content)
	}
	cp := copiedDetails(t, res.Details).(map[string]any)
	cp["hits"].(transcriptHits)[0].Snippet = "changed"
}
