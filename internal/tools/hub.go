package tools

import (
	"context"
	"encoding/json"
	"fmt"
	"sort"
	"strings"
	"sync"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const ToolHubName = "tool_hub"

// DiscoverableToolEntry holds a registered on-demand tool with its category and concise summary.
type DiscoverableToolEntry struct {
	Name     string
	Category string
	Summary  string
	Tool     agent.Tool
}

// DiscoverableToolRegistry stores on-demand tools outside the core provider schema prefix.
type DiscoverableToolRegistry struct {
	mu      sync.RWMutex
	entries map[string]DiscoverableToolEntry
}

// NewDiscoverableToolRegistry allocates an empty DiscoverableToolRegistry.
func NewDiscoverableToolRegistry() *DiscoverableToolRegistry {
	return &DiscoverableToolRegistry{
		entries: make(map[string]DiscoverableToolEntry),
	}
}

// Register adds tool under the "general" category using the first non-empty line of its description.
func (r *DiscoverableToolRegistry) Register(tool agent.Tool) *DiscoverableToolRegistry {
	summary := ""
	for _, line := range strings.Split(tool.Description(), "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed != "" {
			summary = trimmed
			break
		}
	}
	return r.RegisterWithCategory("general", summary, tool)
}

// RegisterWithCategory adds tool with an explicit category and concise summary.
func (r *DiscoverableToolRegistry) RegisterWithCategory(category, summary string, tool agent.Tool) *DiscoverableToolRegistry {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.entries == nil {
		r.entries = make(map[string]DiscoverableToolEntry)
	}
	name := tool.Name()
	r.entries[name] = DiscoverableToolEntry{
		Name:     name,
		Category: category,
		Summary:  summary,
		Tool:     tool,
	}
	return r
}

// MapTools wraps or replaces every registered tool in place.
func (r *DiscoverableToolRegistry) MapTools(fn func(agent.Tool) agent.Tool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for name, entry := range r.entries {
		entry.Tool = fn(entry.Tool)
		r.entries[name] = entry
	}
}

// IsEmpty reports whether no tools are registered.
func (r *DiscoverableToolRegistry) IsEmpty() bool {
	return r.Len() == 0
}

// Len returns the number of registered tools.
func (r *DiscoverableToolRegistry) Len() int {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return len(r.entries)
}

// Names returns all registered tool names sorted lexicographically.
func (r *DiscoverableToolRegistry) Names() []string {
	r.mu.RLock()
	defer r.mu.RUnlock()
	names := make([]string, 0, len(r.entries))
	for name := range r.entries {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

// Get retrieves a registered tool entry by name.
func (r *DiscoverableToolRegistry) Get(name string) (DiscoverableToolEntry, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	entry, ok := r.entries[name]
	return entry, ok
}

// ListEntries returns registered entries sorted lexicographically by tool name,
// optionally filtered case-insensitively by category.
func (r *DiscoverableToolRegistry) ListEntries(category string) []DiscoverableToolEntry {
	r.mu.RLock()
	defer r.mu.RUnlock()
	filter := strings.TrimSpace(category)
	names := make([]string, 0, len(r.entries))
	for name, entry := range r.entries {
		if filter == "" || strings.EqualFold(entry.Category, filter) {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	out := make([]DiscoverableToolEntry, 0, len(names))
	for _, name := range names {
		out = append(out, r.entries[name])
	}
	return out
}

// ToolHubTool exposes list, describe, and run actions over a DiscoverableToolRegistry.
type ToolHubTool struct {
	registry *DiscoverableToolRegistry
}

// NewToolHubTool creates a ToolHubTool backed by registry.
func NewToolHubTool(registry *DiscoverableToolRegistry) *ToolHubTool {
	if registry == nil {
		registry = NewDiscoverableToolRegistry()
	}
	return &ToolHubTool{registry: registry}
}

// CreateToolHubTool constructs a ToolHubTool as an agent.Tool.
func CreateToolHubTool(registry *DiscoverableToolRegistry) agent.Tool {
	return NewToolHubTool(registry)
}

func (t *ToolHubTool) Name() string  { return ToolHubName }
func (t *ToolHubTool) Label() string { return ToolHubName }
func (t *ToolHubTool) Description() string {
	return "Discover, inspect schemas for, and invoke on-demand domain tools without bloating the core tool list. Use action='list' to browse tools (optionally by category), action='describe' with name to inspect parameters, and action='run' with name and arguments to execute."
}
func (t *ToolHubTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *ToolHubTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"action": map[string]any{
				"type":        "string",
				"enum":        []string{"list", "describe", "run"},
				"description": "Operation to perform: 'list' available tools, 'describe' a tool's schema, or 'run' a tool.",
			},
			"name": map[string]any{
				"type":        "string",
				"description": "Name of the discoverable tool (required for 'describe' and 'run').",
			},
			"arguments": map[string]any{
				"type":        "object",
				"description": "Arguments JSON object passed to the target tool (used with 'run'; defaults to {}).",
			},
			"category": map[string]any{
				"type":        "string",
				"description": "Optional category filter (used with 'list').",
			},
		},
		"required": []string{"action"},
	}
}

func (t *ToolHubTool) Execute(ctx context.Context, toolCallID string, args map[string]any, onUpdate agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := ctx.Err(); err != nil {
		return agent.ToolResult{}, fmt.Errorf("Operation aborted")
	}

	action, ok := stringArg(args, "action")
	if !ok || strings.TrimSpace(action) == "" {
		return agent.ToolResult{}, fmt.Errorf("Missing required string parameter `action` ('list', 'describe', or 'run')")
	}

	switch action {
	case "list":
		category, _ := stringArg(args, "category")
		entries := t.registry.ListEntries(category)
		toolsJSON := make([]map[string]any, 0, len(entries))
		lines := make([]string, 0, len(entries))
		for _, entry := range entries {
			toolsJSON = append(toolsJSON, map[string]any{
				"name":     entry.Name,
				"category": entry.Category,
				"summary":  entry.Summary,
			})
			lines = append(lines, fmt.Sprintf("- %s [%s]: %s", entry.Name, entry.Category, entry.Summary))
		}
		var text string
		if len(entries) == 0 {
			trimmedCat := strings.TrimSpace(category)
			if trimmedCat != "" {
				text = fmt.Sprintf("No discoverable tools found in category '%s'.", trimmedCat)
			} else {
				text = "No discoverable tools registered."
			}
		} else {
			text = strings.Join(lines, "\n")
		}
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(text)},
			Details: map[string]any{"tools": toolsJSON},
		}, nil

	case "describe":
		name, ok := stringArg(args, "name")
		name = strings.TrimSpace(name)
		if !ok || name == "" {
			return agent.ToolResult{}, fmt.Errorf("Missing required string parameter `name` for action='describe'")
		}
		entry, found := t.registry.Get(name)
		if !found {
			return agent.ToolResult{}, fmt.Errorf("Unknown discoverable tool: '%s'", name)
		}
		params := entry.Tool.Parameters()
		prettyBytes, err := json.MarshalIndent(params, "", "  ")
		pretty := "{}"
		if err == nil {
			pretty = string(prettyBytes)
		}
		text := fmt.Sprintf("Tool: %s [%s]\nDescription: %s\nParameters:\n%s",
			name, entry.Category, entry.Tool.Description(), pretty)
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(text)},
			Details: map[string]any{
				"name":        name,
				"category":    entry.Category,
				"label":       entry.Tool.Label(),
				"description": entry.Tool.Description(),
				"parameters":  params,
			},
		}, nil

	case "run":
		name, ok := stringArg(args, "name")
		name = strings.TrimSpace(name)
		if !ok || name == "" {
			return agent.ToolResult{}, fmt.Errorf("Missing required string parameter `name` for action='run'")
		}
		entry, found := t.registry.Get(name)
		if !found {
			return agent.ToolResult{}, fmt.Errorf("Unknown discoverable tool: '%s'", name)
		}

		var targetArgs map[string]any
		rawArgs, hasArgs := args["arguments"]
		if !hasArgs || rawArgs == nil {
			targetArgs = map[string]any{}
		} else if m, ok := rawArgs.(map[string]any); ok {
			targetArgs = m
		} else {
			return agent.ToolResult{}, fmt.Errorf("Parameter `arguments` must be a JSON object for action='run'")
		}

		if err := validateRequiredArgs(entry.Tool.Parameters(), targetArgs); err != nil {
			return agent.ToolResult{}, err
		}
		return entry.Tool.Execute(ctx, toolCallID, targetArgs, onUpdate)

	default:
		return agent.ToolResult{}, fmt.Errorf("Unknown tool_hub action '%s'. Expected 'list', 'describe', or 'run'.", action)
	}
}

func validateRequiredArgs(schema map[string]any, args map[string]any) error {
	if schema == nil {
		return nil
	}
	reqRaw, ok := schema["required"]
	if !ok || reqRaw == nil {
		return nil
	}
	var required []string
	switch v := reqRaw.(type) {
	case []string:
		required = v
	case []any:
		for _, item := range v {
			if s, ok := item.(string); ok {
				required = append(required, s)
			}
		}
	}
	for _, field := range required {
		if _, exists := args[field]; !exists {
			return fmt.Errorf("Missing required parameter `%s`", field)
		}
	}
	return nil
}
