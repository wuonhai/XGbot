package ai

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func TestMessageCloneOwnsMutableFields(t *testing.T) {
	total := true
	m := Message{
		Content: []ContentBlock{ToolCallBlock("id", "read", map[string]any{"paths": []any{map[string]any{"name": "a.md"}}})},
		Usage:   &Usage{Cost: UsageCost{TotalFromProvider: &total}},
		Details: map[string]any{
			"options": []string{"one"}, "raw": json.RawMessage(`{"ok":true}`),
			"labels": map[string]string{"a": "b"}, "data": []byte{1, 2},
			"items": []map[string]any{{"ids": []any{json.Number("9007199254740993")}}},
		},
		StructuredContent: map[string]any{"nested": []any{map[string]any{"value": "saved"}}},
	}
	before, err := json.Marshal(m)
	if err != nil {
		t.Fatal(err)
	}
	copy := m.Clone()
	if !reflect.DeepEqual(m, copy) {
		t.Fatal("clone changed the types or values")
	}
	copy.Content[0].Arguments["paths"].([]any)[0].(map[string]any)["name"] = "b.md"
	*copy.Usage.Cost.TotalFromProvider = false
	d := copy.Details.(map[string]any)
	d["options"].([]string)[0] = "two"
	d["raw"].(json.RawMessage)[2] = 'x'
	d["labels"].(map[string]string)["a"] = "z"
	d["data"].([]byte)[0] = 3
	d["items"].([]map[string]any)[0]["ids"].([]any)[0] = false
	copy.StructuredContent.(map[string]any)["nested"].([]any)[0].(map[string]any)["value"] = "changed"
	d["added"] = true
	if after, err := json.Marshal(m); err != nil || string(before) != string(after) {
		t.Errorf("mutating a copy changed original data: %s (%v)", after, err)
	}
}

func TestMessageClonePreservesEmptyAndNil(t *testing.T) {
	for _, msg := range []Message{
		{},
		{Content: []ContentBlock{}, Details: []any(nil), StructuredContent: map[string]any(nil)},
		{Content: []ContentBlock{ToolCallBlock("id", "tool", map[string]any{"missing": []any(nil), "empty": []any{}})}, Details: []any{}, StructuredContent: map[string]any{}},
	} {
		if got := msg.Clone(); !reflect.DeepEqual(got, msg) {
			t.Fatalf("wire shape changed: %#v", got)
		}
	}
}

func BenchmarkMessageClone(b *testing.B) {
	text := strings.Repeat("调查本周销售情况。", 140)
	info := map[string]any{"rows": []any{map[string]any{"region": "上海", "amount": json.Number("9007199254740993")}}}
	for _, m := range []Message{
		{Role: "assistant", Content: []ContentBlock{ThinkingBlock("checking results"), TextBlock(text)}, Usage: &Usage{Output: 16, Input: 128}},
		{Role: "assistant", Content: []ContentBlock{ToolCallBlock("t1", "read", map[string]any{"paths": []any{"a.md", "b.md"}, "limits": map[string]any{"max": json.Number("1024")}})}},
		{Role: "toolResult", ToolName: "read", ToolCallID: "t1", Content: []ContentBlock{TextBlock(text)}, Details: info, StructuredContent: info},
	} {
		b.Run(m.Role+"/"+m.Content[0].Type, func(b *testing.B) {
			b.ReportAllocs()
			for b.Loop() {
				_ = m.Clone()
			}
		})
	}
}
