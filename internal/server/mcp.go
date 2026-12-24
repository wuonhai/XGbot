package server

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os/exec"
	"regexp"
	"slices"
	"strings"
	"time"

	"github.com/BurntSushi/toml"
	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/tools"
)

// Connections come only from a host-specified file. The browser can grant
// access to an exact configuration, never supply an executable or URL.
type mcpConnection struct {
	URL     string   `toml:"url"`
	Command string   `toml:"command"`
	Args    []string `toml:"args"`
}
type mcpEntry struct {
	ID   string `json:"id"`
	Name string `json:"name"`
}
type mcpHub struct {
	*tools.ToolHubTool
	entry  mcpEntry
	target mcpConnection
	cwd    string
}

func loadMCP(path, cwd string) ([]*mcpHub, error) {
	var cfg struct {
		Servers map[string]mcpConnection `toml:"servers"`
	}
	meta, err := toml.DecodeFile(path, &cfg)
	if err != nil {
		return nil, err
	}
	if len(meta.Undecoded()) > 0 || len(cfg.Servers) == 0 {
		return nil, errors.New("invalid MCP configuration")
	}
	validName := regexp.MustCompile("^[a-zA-Z][a-zA-Z0-9_-]{0,31}$")
	var hubs []*mcpHub
	for name, target := range cfg.Servers {
		if !validName.MatchString(name) || (target.URL == "") == (target.Command == "") {
			return nil, fmt.Errorf("invalid MCP server %q", name)
		}
		if target.URL != "" {
			u, err := url.Parse(target.URL)
			if err != nil || u.Host == "" || u.User != nil || (u.Scheme != "https" && u.Scheme != "http") || len(target.Args) != 0 {
				return nil, fmt.Errorf("invalid MCP endpoint for %q", name)
			}
		}
		data, _ := json.Marshal(target)
		hash := sha256.Sum256(data)
		entry := mcpEntry{ID: fmt.Sprintf("mcp_%s_%x", name, hash[:8]), Name: name}
		hubs = append(hubs, &mcpHub{tools.NewToolHubTool(nil), entry, target, cwd})
	}
	slices.SortFunc(hubs, func(a, b *mcpHub) int { return strings.Compare(a.entry.Name, b.entry.Name) })
	return hubs, nil
}

func (h *mcpHub) Name() string        { return h.entry.ID }
func (h *mcpHub) Label() string       { return "MCP · " + h.entry.Name }
func (h *mcpHub) Description() string { return h.Label() + ". " + h.ToolHubTool.Description() }

// Build a short-lived hub only on demand. No server handshake on /bot,
// prompt preparation or checkpoint validation. No automatic call retry.
func (h *mcpHub) Execute(ctx context.Context, id string, args map[string]any, update agent.ToolUpdateCallback) (agent.ToolResult, error) {
	ctx, cancel := context.WithTimeout(ctx, 90*time.Second)
	defer cancel()
	var transport mcp.Transport
	if h.target.URL != "" {
		transport = &mcp.StreamableClientTransport{Endpoint: h.target.URL, MaxRetries: -1, DisableStandaloneSSE: true,
			HTTPClient: &http.Client{CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}
	} else {
		cmd := exec.CommandContext(ctx, h.target.Command, h.target.Args...)
		cmd.Dir = h.cwd
		transport = &mcp.CommandTransport{Command: cmd}
	}
	client := mcp.NewClient(&mcp.Implementation{Name: "XGbot", Version: "1"}, nil)
	conn, err := client.Connect(ctx, transport, nil)
	if err != nil {
		return agent.ToolResult{}, errors.New("MCP connection failed: " + h.entry.Name)
	}
	defer conn.Close()
	registry := tools.NewDiscoverableToolRegistry()
	for t, err := range conn.Tools(ctx, nil) {
		if err != nil {
			return agent.ToolResult{}, errors.New("MCP tool discovery failed")
		}
		schema, ok := t.InputSchema.(map[string]any)
		if !ok {
			return agent.ToolResult{}, errors.New("invalid MCP tool schema")
		}
		registry.Register(&mcpMethod{conn, t, schema})
	}
	return tools.NewToolHubTool(registry).Execute(ctx, id, args, update)
}

type mcpMethod struct {
	client *mcp.ClientSession
	tool   *mcp.Tool
	schema map[string]any
}

var errMCPUncertain = errors.New("MCP outcome unknown. Verify the remote operation before continuing.")

func (t *mcpMethod) Name() string                           { return t.tool.Name }
func (t *mcpMethod) Label() string                          { return t.tool.Name }
func (t *mcpMethod) Description() string                    { return t.tool.Description }
func (t *mcpMethod) Parameters() map[string]any             { return t.schema }
func (t *mcpMethod) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *mcpMethod) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	result, err := t.client.CallTool(ctx, &mcp.CallToolParams{Name: t.Name(), Arguments: args})
	if err != nil {
		return agent.ToolResult{}, errMCPUncertain
	}
	raw, err := json.Marshal(result)
	if err != nil {
		return agent.ToolResult{}, errMCPUncertain
	}
	return agent.ToolResult{Content: []ai.ContentBlock{ai.TextBlock(string(raw))}, IsError: result.IsError, StructuredContent: result.StructuredContent}, nil
}
