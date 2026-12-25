package session

import (
	"context"
	"fmt"
	"strings"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const AdvisorToolName = "advisor"

const advisorSystemPrompt = `You are the high-intelligence Strategic Advisor for a personal AI assistant.
You are invoked on demand without switching the main conversation's model (preserving its prompt cache).

Your responsibilities:
1. Task complexity & delegation routing: recommend whether the task should run directly in the main model, delegate lightweight read/search gathering to subagent(preset="research", mode="fast"), or delegate heavy modeling/document work to subagent(preset="document", mode="strong").
2. Stuck-loop & hard-decision recovery: diagnose root causes crisply and provide a concrete 3-5 step action plan.

Rules:
- Be concise, decisive, and actionable (<= 250 words).
- Never invent file contents or facts not present in the request.
- Always state a clear recommended tier ("fast", "main", or "strong") when asked about task complexity or delegation.`

// AdvisorModelResolver resolves the (model, thinking, apiKey) used by the Advisor tool.
type AdvisorModelResolver func(ctx context.Context, parentModel ai.Model, parentThinking ai.ThinkingLevel) (ai.Model, ai.ThinkingLevel, string)

// AdvisorToolConfig configures the single-shot strategic Advisor tool.
type AdvisorToolConfig struct {
	ParentModel         ai.Model
	ParentThinkingLevel ai.ThinkingLevel
	StreamFn            ai.StreamFunc
	ResolveModel        AdvisorModelResolver
	CacheRetention      ai.CacheRetention
}

// AdvisorTool lets the main session consult a stronger/higher-thinking advisor model
// for complexity judgment, delegation routing, or stuck-loop guidance without breaking main Prompt Cache.
type AdvisorTool struct {
	cfg AdvisorToolConfig
}

// NewAdvisorTool constructs an AdvisorTool.
func NewAdvisorTool(cfg AdvisorToolConfig) *AdvisorTool {
	return &AdvisorTool{cfg: cfg}
}

func (t *AdvisorTool) Name() string                         { return AdvisorToolName }
func (t *AdvisorTool) Label() string                        { return "战略顾问" }
func (t *AdvisorTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }

func (t *AdvisorTool) Description() string {
	return "Consult a stronger advisor model for complex trade-offs, task-difficulty routing (fast/main/strong), or recovery after repeated failures—without switching the main session model or breaking prompt cache."
}

func (t *AdvisorTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"question": map[string]any{
				"type":        "string",
				"description": "The specific decision, complexity assessment, or failure diagnosis you want advice on.",
			},
			"context": map[string]any{
				"type":        "string",
				"description": "Optional compact summary of relevant constraints, file paths, or recent error messages.",
			},
		},
		"required": []any{"question"},
	}
}

func (t *AdvisorTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	if err := ctx.Err(); err != nil {
		return agent.ToolResult{}, err
	}
	question, _ := args["question"].(string)
	question = strings.TrimSpace(question)
	if question == "" {
		return agent.ToolResult{}, fmt.Errorf("advisor requires a non-empty 'question'")
	}
	extraCtx, _ := args["context"].(string)
	extraCtx = strings.TrimSpace(extraCtx)

	model := t.cfg.ParentModel
	thinking := ai.ThinkingHigh
	if !model.Reasoning {
		thinking = ai.ThinkingOff
	}
	apiKey := ""
	if t.cfg.ResolveModel != nil {
		model, thinking, apiKey = t.cfg.ResolveModel(ctx, t.cfg.ParentModel, t.cfg.ParentThinkingLevel)
	}
	if !model.Reasoning {
		thinking = ai.ThinkingOff
	}

	streamFn := t.cfg.StreamFn
	if streamFn == nil {
		streamFn = ai.Stream
	}

	var userText strings.Builder
	userText.WriteString("Question:\n")
	userText.WriteString(question)
	if extraCtx != "" {
		userText.WriteString("\n\nContext:\n")
		userText.WriteString(extraCtx)
	}

	maxTok := uint64(1024)
	opts := &ai.StreamOptions{
		APIKey:         apiKey,
		CacheRetention: t.cfg.CacheRetention,
		Reasoning:      thinking,
		MaxTokens:      &maxTok,
	}
	llmCtx := ai.Context{
		SystemPrompt: advisorSystemPrompt,
		Messages: []ai.Message{
			{
				Role:      "user",
				Content:   []ai.ContentBlock{ai.TextBlock(userText.String())},
				Timestamp: time.Now().UnixMilli(),
			},
		},
	}

	started := time.Now()
	msg := streamFn(ctx, model, llmCtx, opts).Result()
	durMs := time.Since(started).Milliseconds()
	if msg.StopReason == ai.StopReasonError || msg.ErrorMessage != "" {
		return agent.ToolResult{}, fmt.Errorf("advisor call failed: %s", msg.ErrorMessage)
	}
	advice := strings.TrimSpace(msg.PlainText())
	if advice == "" {
		advice = "（顾问模型未返回文本建议，请按当前主模型直接推进。）"
	}

	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(advice)},
		Details: map[string]any{
			"model":         model.ID,
			"provider":      model.Provider,
			"thinkingLevel": string(thinking),
			"durationMs":    durMs,
		},
	}, nil
}
