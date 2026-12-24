package tools

import (
	"context"
	"fmt"
	"strings"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

// CreateAskUserTool creates the interactive HITL question tool that prompts the
// user with an ephemeral option/input card and returns their reply to the model.
func CreateAskUserTool() agent.Tool {
	return &askUserTool{}
}

type askUserTool struct{}

func (t *askUserTool) Name() string  { return "ask_user" }
func (t *askUserTool) Label() string { return "向用户提问" }
func (t *askUserTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *askUserTool) Description() string {
	return "Ask the user a brief clarifying question when only the user knows a missing fact, preference, or choice (such as target store, date range, budget preference, or confirmation). Provide concise clickable `options` whenever choices are finite, and set `allow_custom: true` if free text is also helpful. Never invent placeholders for facts only the user knows."
}

func (t *askUserTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"question": map[string]any{
				"type":        "string",
				"description": "Clear, concise question in the user's language.",
			},
			"detail": map[string]any{
				"type":        "string",
				"description": "Optional brief context explaining why this input is needed.",
			},
			"options": map[string]any{
				"type":        "array",
				"items":       map[string]any{"type": "string"},
				"description": "Optional 2-6 concise clickable choices for quick selection.",
			},
			"multi_select": map[string]any{
				"type":        "boolean",
				"description": "Set true when the user may pick multiple options.",
			},
			"placeholder": map[string]any{
				"type":        "string",
				"description": "Optional placeholder text for custom free-text input.",
			},
			"allow_custom": map[string]any{
				"type":        "boolean",
				"description": "Allow typing a custom answer alongside options (defaults to true).",
			},
		},
		"required": []string{"question"},
	}
}

func (t *askUserTool) Execute(_ context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	question, _ := args["question"].(string)
	question = strings.TrimSpace(question)
	if question == "" {
		return agent.ToolResult{}, fmt.Errorf("ask_user requires a non-empty question")
	}

	var selected []string
	switch raw := args["_selected"].(type) {
	case []string:
		for _, s := range raw {
			if trimmed := strings.TrimSpace(s); trimmed != "" {
				selected = append(selected, trimmed)
			}
		}
	case []any:
		for _, v := range raw {
			if s, ok := v.(string); ok {
				if trimmed := strings.TrimSpace(s); trimmed != "" {
					selected = append(selected, trimmed)
				}
			}
		}
	}

	answer, _ := args["_answer"].(string)
	answer = strings.TrimSpace(answer)
	if answer == "" && len(selected) > 0 {
		answer = strings.Join(selected, "、")
	}
	if answer == "" {
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock("当前运行环境未提供交互弹窗回复，请直接在对话正文中简明向用户提问。")},
			Details: map[string]any{
				"question": question,
				"answered": false,
			},
		}, nil
	}

	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock("用户回复：" + answer)},
		Details: map[string]any{
			"question": question,
			"answer":   answer,
			"selected": selected,
			"answered": true,
		},
	}, nil
}
