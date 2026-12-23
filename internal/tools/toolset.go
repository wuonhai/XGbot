package tools

import (
	"sort"

	"github.com/wuonhai/XGbot/internal/agent"
)

// SortTools returns a new slice of tools sorted lexicographically by Name().
func SortTools(tools []agent.Tool) []agent.Tool {
	out := make([]agent.Tool, len(tools))
	copy(out, tools)
	sort.Slice(out, func(i, j int) bool {
		return out[i].Name() < out[j].Name()
	})
	return out
}

// CreateReadOnlyTools returns the read-only exploration toolset
// (current_time, find, grep, ls, read) sorted lexicographically by Name().
func CreateReadOnlyTools(cwd string) []agent.Tool {
	return SortTools([]agent.Tool{
		CreateReadTool(cwd),
		CreateGrepTool(cwd),
		CreateFindTool(cwd),
		CreateLsTool(cwd),
		CreateCurrentTimeTool(),
	})
}

// CreateCodingTools returns the core coding toolset
// (read, write, edit, and platform shell) sorted lexicographically by Name().
func CreateCodingTools(cwd string) []agent.Tool {
	return SortTools([]agent.Tool{
		CreateReadTool(cwd),
		CreateWriteTool(cwd),
		CreateEditTool(cwd),
		CreateShellTool(cwd),
	})
}

// CreateAllTools returns all 8 built-in coding-agent tools
// (read, write, edit, platform shell, grep, find, ls, current_time) sorted lexicographically by Name().
func CreateAllTools(cwd string) []agent.Tool {
	return SortTools([]agent.Tool{
		CreateReadTool(cwd),
		CreateWriteTool(cwd),
		CreateEditTool(cwd),
		CreateShellTool(cwd),
		CreateGrepTool(cwd),
		CreateFindTool(cwd),
		CreateLsTool(cwd),
		CreateCurrentTimeTool(),
	})
}
