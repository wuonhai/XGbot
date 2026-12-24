package tools

import (
	"context"
	"strings"
	"testing"
)

func TestAskUserTool(t *testing.T) {
	tool := CreateAskUserTool()
	if tool.Name() != "ask_user" {
		t.Fatalf("unexpected name %q", tool.Name())
	}

	res, err := tool.Execute(context.Background(), "tc-1", map[string]any{
		"question":  "请选择门店范围",
		"options":   []any{"总店", "北店", "全部门店"},
		"_answer":   "北店",
		"_selected": []any{"北店"},
	}, nil)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(res.Content) == 0 || !strings.Contains(res.Content[0].Text, "用户回复：北店") {
		t.Fatalf("expected user reply text, got %#v", res.Content)
	}
	details, _ := res.Details.(map[string]any)
	if details["answered"] != true || details["answer"] != "北店" {
		t.Fatalf("unexpected details: %#v", res.Details)
	}

	// Missing _answer falls back gracefully instead of hanging or erroring.
	fallback, err := tool.Execute(context.Background(), "tc-2", map[string]any{
		"question": "请提供日期范围",
	}, nil)
	if err != nil {
		t.Fatalf("unexpected fallback error: %v", err)
	}
	fbDetails, _ := fallback.Details.(map[string]any)
	if fbDetails["answered"] != false {
		t.Fatalf("expected answered=false on fallback, got %#v", fallback.Details)
	}

	// Empty question is rejected.
	if _, err := tool.Execute(context.Background(), "tc-3", map[string]any{}, nil); err == nil {
		t.Fatal("expected error for empty question")
	}
}
