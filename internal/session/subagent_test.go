package session

import (
	"context"
	"strings"
	"sync"
	"testing"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

type stubTool struct {
	name string
	exec func(ctx context.Context, args map[string]any) (agent.ToolResult, error)
}

func (s *stubTool) Name() string                        { return s.name }
func (s *stubTool) Label() string                       { return s.name }
func (s *stubTool) Description() string                 { return "stub " + s.name }
func (s *stubTool) Parameters() map[string]any          { return map[string]any{"type": "object"} }
func (s *stubTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (s *stubTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if s.exec != nil {
		return s.exec(ctx, args)
	}
	return agent.TextToolResult("ok:"+s.name, false), nil
}

func TestSubagentRegistry_SkillIsolationAndGuidanceIdempotence(t *testing.T) {
	reg := WithDefaultDocumentPreset()
	doc, ok := reg.Get(DocumentPresetName)
	if !ok {
		t.Fatalf("expected default document preset")
	}
	if doc.DefaultMode != SubagentModeStrong {
		t.Fatalf("expected document preset default mode strong, got %s", doc.DefaultMode)
	}
	res, ok := reg.Get(ResearchPresetName)
	if !ok || res.DefaultMode != SubagentModeFast || !res.ReadOnly {
		t.Fatalf("expected built-in read-only research preset with fast default, got %+v ok=%v", res, ok)
	}

	allSkills := []Skill{
		{Name: "general-helper", Description: "General", FilePath: "/skills/general/SKILL.md"},
		{Name: DocumentOfficeSkillName, Description: "Office docs", FilePath: "/skills/doc/SKILL.md"},
	}
	parentSkills := FilterParentSkills(allSkills, reg)
	if len(parentSkills) != 1 || parentSkills[0].Name != "general-helper" {
		t.Fatalf("expected document-office isolated from parent, got %+v", parentSkills)
	}

	base := "Base prompt."
	once := AppendSubagentDelegationGuidance(base, reg)
	if !strings.Contains(once, "<subagent_delegation>") || !strings.Contains(once, "`document`") || !strings.Contains(once, "`research`") {
		t.Fatalf("expected delegation guidance appended:\n%s", once)
	}
	twice := AppendSubagentDelegationGuidance(once, reg)
	if twice != once {
		t.Fatalf("AppendSubagentDelegationGuidance must be idempotent")
	}
}

func TestResolveChildThinkingLevel_Inheritance(t *testing.T) {
	strong := SubagentModeStrong
	fast := SubagentModeFast
	main := SubagentModeMain

	cases := []struct {
		name          string
		presetDefault SubagentMode
		requested     *SubagentMode
		parent        ai.ThinkingLevel
		want          ai.ThinkingLevel
	}{
		{"default_strong_parent_off", SubagentModeStrong, nil, ai.ThinkingOff, ai.ThinkingHigh},
		{"default_strong_parent_medium", SubagentModeStrong, nil, ai.ThinkingMedium, ai.ThinkingHigh},
		{"default_strong_parent_max", SubagentModeStrong, nil, ai.ThinkingMax, ai.ThinkingMax},
		{"default_fast_parent_off", SubagentModeFast, nil, ai.ThinkingOff, ai.ThinkingOff},
		{"default_fast_parent_high", SubagentModeFast, nil, ai.ThinkingHigh, ai.ThinkingLow},
		{"explicit_main_inherits_parent", SubagentModeStrong, &main, ai.ThinkingMedium, ai.ThinkingMedium},
		{"explicit_strong_parent_low", SubagentModeFast, &strong, ai.ThinkingLow, ai.ThinkingHigh},
		{"explicit_strong_parent_xhigh", SubagentModeStrong, &strong, ai.ThinkingXhigh, ai.ThinkingXhigh},
		{"explicit_strong_parent_max", SubagentModeStrong, &strong, ai.ThinkingMax, ai.ThinkingMax},
		{"explicit_fast_parent_high", SubagentModeStrong, &fast, ai.ThinkingHigh, ai.ThinkingLow},
		{"explicit_fast_parent_off", SubagentModeStrong, &fast, ai.ThinkingOff, ai.ThinkingOff},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := ResolveChildThinkingLevel(tc.presetDefault, tc.requested, tc.parent)
			if got != tc.want {
				t.Fatalf("ResolveChildThinkingLevel(%s, %v, %s) = %s, want %s", tc.presetDefault, tc.requested, tc.parent, got, tc.want)
			}
		})
	}
}

func TestDefaultSubagentModelResolver(t *testing.T) {
	// Strictly provider-agnostic: always preserves parentModel without cross-provider leaks or hardcoded rewrites.
	flash := ai.DefaultDeepSeekAnthropicModel()
	if got := DefaultSubagentModelResolver(SubagentModeFast, flash); got.ID != "deepseek-flash" {
		t.Fatalf("expected deepseek-flash preserved, got %s", got.ID)
	}
	legacy := ai.DeepSeekCompletionsModel("deepseek-chat")
	legacy.BaseURL = "https://proxy.example.com/anthropic"
	if got := DefaultSubagentModelResolver(SubagentModeStrong, legacy); got.ID != "deepseek-chat" || got.BaseURL != "https://proxy.example.com/anthropic" {
		t.Fatalf("expected parent model preserved verbatim, got %+v", got)
	}
	oai := ai.OpenAIModel("gpt-4o")
	if got := DefaultSubagentModelResolver(SubagentModeStrong, oai); got.ID != "gpt-4o" || got.Provider != ai.ProviderOpenAI {
		t.Fatalf("unexpected openai child: %+v", got)
	}
}

func TestSubagentTool_SkillIsolationDepthLimitAndTelemetry(t *testing.T) {
	reg := WithDefaultDocumentPreset()
	collector := NewSubagentReportCollector()

	var mu sync.Mutex
	var capturedContexts []ai.Context
	var capturedReasoning []ai.ThinkingLevel

	mockStream := func(_ context.Context, _ ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		mu.Lock()
		capturedContexts = append(capturedContexts, llmCtx)
		if opts != nil {
			capturedReasoning = append(capturedReasoning, opts.Reasoning)
		}
		mu.Unlock()

		es := ai.NewEventStream(4)
		msg := ai.Message{
			Role:       "assistant",
			Content:    []ai.ContentBlock{ai.TextBlock("Created report.xlsx cleanly.")},
			StopReason: ai.StopReasonStop,
			Usage: &ai.Usage{
				Input:      1000,
				Output:     200,
				CacheRead:  400,
				CacheWrite: 0,
			},
		}
		es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonStop})
		es.End(&msg)
		return es
	}

	baseTools := []agent.Tool{
		&stubTool{name: "read"},
		&stubTool{name: "bash"},
	}
	skillPool := []Skill{
		{Name: "general-only", Description: "Parent only", FilePath: "/skills/general/SKILL.md"},
		{Name: DocumentOfficeSkillName, Description: "Office specialist", FilePath: "/skills/doc/SKILL.md"},
	}

	// Depth 0 with DefaultSubagentMaxDepth = 2 -> child gets nested `subagent` tool (depth 1)
	toolD0 := NewSubagentTool(SubagentToolConfig{
		Cwd:                 "/workspace",
		ParentModel:         ai.DefaultDeepSeekAnthropicModel(),
		ParentThinkingLevel: ai.ThinkingOff,
		Registry:            reg,
		BaseTools:           baseTools,
		SkillPool:           skillPool,
		StreamFn:            mockStream,
		Reports:             collector,
		CurrentDepth:        0,
		MaxDepth:            DefaultSubagentMaxDepth,
	})
	if toolD0.Name() != SubagentToolName || toolD0.ExecutionMode() != agent.ToolExecParallel {
		t.Fatalf("unexpected subagent metadata: name=%s mode=%s", toolD0.Name(), toolD0.ExecutionMode())
	}

	res, err := toolD0.Execute(context.Background(), "tc-1", map[string]any{
		"preset": "document",
		"task":   "Build financial model",
		"files":  []any{"/workspace/input.csv"},
	}, nil)
	if err != nil {
		t.Fatalf("depth 0 execute failed: %v", err)
	}
	if res.IsError || !strings.Contains(res.Content[0].Text, "Created report.xlsx cleanly.") || !strings.Contains(res.Content[0].Text, "[subagent telemetry:") {
		t.Fatalf("unexpected subagent result: %+v", res)
	}

	mu.Lock()
	if len(capturedContexts) != 1 {
		t.Fatalf("expected 1 child LLM call, got %d", len(capturedContexts))
	}
	ctx0 := capturedContexts[0]
	reason0 := capturedReasoning[0]
	mu.Unlock()

	if reason0 != ai.ThinkingHigh {
		t.Fatalf("expected inherited thinking high for deep preset when parent off, got %s", reason0)
	}
	// Verify child received ONLY document-office skill (not general-only) in its tail reminder
	userText := ctx0.Messages[0].PlainText()
	if !strings.Contains(userText, DocumentOfficeSkillName) {
		t.Fatalf("expected child to receive document-office skill, got:\n%s", userText)
	}
	if strings.Contains(userText, "general-only") {
		t.Fatalf("parent-only skill leaked into child:\n%s", userText)
	}
	if !strings.Contains(userText, "/workspace/input.csv") {
		t.Fatalf("expected referenced files appended to child prompt")
	}
	// Depth 0 child (depth 1 < maxDepth 2) SHOULD still have nested subagent tool
	hasSubagentAtD0Child := false
	for _, td := range ctx0.Tools {
		if td.Name == SubagentToolName {
			hasSubagentAtD0Child = true
		}
	}
	if !hasSubagentAtD0Child {
		t.Fatalf("expected depth-0 child (at depth 1 < maxDepth 2) to retain nested subagent tool")
	}

	// Depth 1 (depth+1 == maxDepth 2) MUST strip `subagent` from child tools!
	toolD1 := NewSubagentTool(SubagentToolConfig{
		Cwd:                 "/workspace",
		ParentModel:         ai.DefaultDeepSeekAnthropicModel(),
		ParentThinkingLevel: ai.ThinkingMedium,
		Registry:            reg,
		BaseTools:           baseTools,
		SkillPool:           skillPool,
		StreamFn:            mockStream,
		Reports:             collector,
		CurrentDepth:        1,
		MaxDepth:            DefaultSubagentMaxDepth,
	})
	if _, err := toolD1.Execute(context.Background(), "tc-2", map[string]any{
		"preset": "document",
		"task":   "Nested task at max depth boundary",
	}, nil); err != nil {
		t.Fatalf("depth 1 execute failed: %v", err)
	}

	mu.Lock()
	ctx1 := capturedContexts[1]
	mu.Unlock()
	for _, td := range ctx1.Tools {
		if td.Name == SubagentToolName {
			t.Fatalf("subagent tool MUST be stripped at maxDepth boundary")
		}
	}

	// Depth 2 (>= maxDepth 2) MUST reject execution immediately!
	toolD2 := NewSubagentTool(SubagentToolConfig{
		Cwd:          "/workspace",
		ParentModel:  ai.DefaultDeepSeekAnthropicModel(),
		Registry:     reg,
		StreamFn:     mockStream,
		CurrentDepth: 2,
		MaxDepth:     DefaultSubagentMaxDepth,
	})
	if _, err := toolD2.Execute(context.Background(), "tc-3", map[string]any{
		"preset": "document",
		"task":   "Too deep",
	}, nil); err == nil || !strings.Contains(err.Error(), "depth limit") {
		t.Fatalf("expected recursion depth limit error, got %v", err)
	}

	// Verify telemetry collector recorded both successful runs
	reports := collector.Reports()
	if len(reports) != 2 {
		t.Fatalf("expected 2 collected reports, got %d", len(reports))
	}
	if reports[0].Turns != 1 || reports[0].InputTokens != 1000 || reports[0].OutputTokens != 200 || reports[0].CostUSD <= 0 {
		t.Fatalf("unexpected report telemetry: %+v", reports[0])
	}
}
