package server

import (
	"path/filepath"
	"strings"

	"github.com/wuonhai/XGbot/internal/tools"
)

// PermissionMode defines the session's tool approval preset.
// Empty string preserves legacy explicit confirm_tools behavior for API/test callers.
type PermissionMode string

const (
	PermissionLegacy        PermissionMode = ""
	PermissionDefault       PermissionMode = "default"
	PermissionYolo          PermissionMode = "yolo"
	PermissionStrict        PermissionMode = "strict"
	PermissionSmart         PermissionMode = "smart"          // legacy alias of default
	PermissionWorkspaceAuto PermissionMode = "workspace_auto" // legacy alias of default
)

// NormalizePermissionMode parses user-supplied preset strings into a canonical PermissionMode.
func NormalizePermissionMode(raw string) PermissionMode {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "default", "smart", "auto", "workspace_auto", "workspace-auto", "workspace_write", "workspace-write":
		return PermissionDefault
	case "yolo", "bypass", "bypass_permissions", "bypasspermissions", "full_auto":
		return PermissionYolo
	case "strict", "all", "ask", "manual":
		return PermissionStrict
	default:
		return PermissionLegacy
	}
}

func isSensitiveWritePath(rawPath string) bool {
	p := strings.ToLower(filepath.ToSlash(strings.TrimSpace(rawPath)))
	if p == "" {
		return false
	}
	base := filepath.Base(p)
	if base == ".env" || strings.HasPrefix(base, ".env.") || base == "id_rsa" || base == "id_ed25519" {
		return true
	}
	for _, needle := range []string{"/.git/", "/.ssh/", "/.aws/", "credentials.json", "secrets."} {
		if strings.Contains(p, needle) || strings.HasPrefix(p, strings.TrimPrefix(needle, "/")) {
			return true
		}
	}
	return false
}

func isShellToolName(name string) bool {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "bash", "zsh", "sh", "powershell", "shell":
		return true
	default:
		return false
	}
}

func isReadOnlyToolName(name string) bool {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "read", "ls", "find", "grep", "current_time", "web_search", "web_fetch", "subagent", "search_transcripts", "memory_read":
		return true
	default:
		return false
	}
}

func isPathOutsideCWD(cwd, rawPath string) bool {
	if strings.TrimSpace(rawPath) == "" || strings.TrimSpace(cwd) == "" {
		return false
	}
	resolved := tools.ResolveToCWD(cwd, rawPath)
	absCWD, err1 := filepath.Abs(cwd)
	absTarget, err2 := filepath.Abs(resolved)
	if err1 != nil || err2 != nil {
		return true
	}
	rel, err := filepath.Rel(absCWD, absTarget)
	if err != nil {
		return true
	}
	return rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator))
}

func extractCommandArg(args map[string]any) string {
	if args == nil {
		return ""
	}
	if s, ok := args["command"].(string); ok {
		return s
	}
	return ""
}

func extractPathArg(args map[string]any) string {
	if args == nil {
		return ""
	}
	if s, ok := args["path"].(string); ok {
		return s
	}
	return ""
}

// IsDestructiveShellCommand detects high-impact destructive shell commands that MUST NEVER
// be auto-approved via a broad session-wide AllowSession scope (Alma PM-411 / tool-approval fence).
func IsDestructiveShellCommand(cmd string) bool {
	low := " " + strings.ToLower(strings.TrimSpace(cmd)) + " "
	if low == "  " {
		return false
	}
	for _, pat := range []string{
		" rm -rf ", " rm -fr ", " rm -r ", " find ",
		" git reset --hard", " git clean -f", " git push -f", " git push --force",
		" git branch -d ", " sudo ", " dd of=", " mkfs.", " shred ", " rimraf ",
	} {
		if pat == " find " {
			if strings.Contains(low, " find ") && strings.Contains(low, " -delete") {
				return true
			}
			continue
		}
		if pat == " git branch -d " {
			// Match uppercase -D (force delete) specifically on original cmd.
			if strings.Contains(cmd, "git branch -D") || strings.Contains(cmd, "git branch --delete --force") {
				return true
			}
			continue
		}
		if strings.Contains(low, pat) {
			return true
		}
	}
	return false
}

// EvaluateToolApproval decides whether a tool invocation needs HITL confirmation under the
// session's PermissionMode, host confirmSet, and session allowlist.
// Returns (needsApproval, scopeKey, riskLevel).
func EvaluateToolApproval(
	mode PermissionMode,
	hostConfirmSet map[string]struct{},
	sessionConfirmSet map[string]struct{},
	cwd string,
	toolName string,
	args map[string]any,
	sessionAllowed func(scope string) bool,
) (bool, string, string) {
	// Interactive user-input tool always pauses for the ephemeral prompt card,
	// regardless of YOLO/default/strict mode, and never auto-approves by scope.
	if toolName == "ask_user" {
		return true, "", "input"
	}

	cmd := extractCommandArg(args)
	destructiveShell := isShellToolName(toolName) && IsDestructiveShellCommand(cmd)
	scopeKey := tools.ShellAllowScopeKey(toolName, cmd)
	if destructiveShell {
		// Destructive commands never receive a reusable broad session scope key!
		scopeKey = ""
	}

	// Host-level --confirm-tool overrides are sticky unless explicitly allowed in session.
	_, hostPinned := hostConfirmSet[toolName]
	if hostPinned {
		if !destructiveShell && sessionAllowed != nil && sessionAllowed(scopeKey) {
			return false, scopeKey, ""
		}
		risk := "medium"
		if destructiveShell || (isShellToolName(toolName) && tools.IsHighRiskShellCommand(cmd)) {
			risk = "high"
		}
		return true, scopeKey, risk
	}

	// Legacy mode (explicit confirm_tools without permissionMode).
	if mode == PermissionLegacy {
		if _, req := sessionConfirmSet[toolName]; req {
			if !destructiveShell && sessionAllowed != nil && sessionAllowed(scopeKey) {
				return false, scopeKey, ""
			}
			risk := "medium"
			if destructiveShell || (isShellToolName(toolName) && tools.IsHighRiskShellCommand(cmd)) {
				risk = "high"
			}
			return true, scopeKey, risk
		}
		return false, scopeKey, ""
	}

	// Session allowlist bypasses repeated prompts for matching safe/medium scopes,
	// EXCEPT destructive shell commands which always require explicit per-call confirmation!
	if !destructiveShell && sessionAllowed != nil && sessionAllowed(scopeKey) {
		return false, scopeKey, ""
	}

	if isReadOnlyToolName(toolName) {
		return false, scopeKey, ""
	}

	switch mode {
	case PermissionYolo:
		// YOLO skips all HITL confirmation prompts; catastrophic commands remain blocked
		// by the non-bypassable InspectShellCommand hard safety rail inside the shell tool.
		return false, scopeKey, ""

	case PermissionStrict:
		if isShellToolName(toolName) {
			risk := "medium"
			if destructiveShell || tools.IsHighRiskShellCommand(cmd) {
				risk = "high"
			}
			return true, scopeKey, risk
		}
		if toolName == "write" || toolName == "edit" {
			risk := "medium"
			rawPath := extractPathArg(args)
			if isPathOutsideCWD(cwd, rawPath) || isSensitiveWritePath(rawPath) {
				risk = "high"
			}
			return true, scopeKey, risk
		}
		if _, req := sessionConfirmSet[toolName]; req || toolName == "tool_hub" {
			return true, scopeKey, "medium"
		}
		return false, scopeKey, ""

	default: // PermissionDefault (and legacy aliases PermissionSmart / PermissionWorkspaceAuto)
		if isShellToolName(toolName) {
			if !destructiveShell && (tools.IsReadOnlyShellCommand(cmd) || tools.IsSafeDefaultShellCommand(cmd)) {
				return false, scopeKey, ""
			}
			risk := "medium"
			if destructiveShell || tools.IsHighRiskShellCommand(cmd) {
				risk = "high"
			}
			return true, scopeKey, risk
		}
		if toolName == "write" || toolName == "edit" {
			rawPath := extractPathArg(args)
			if isPathOutsideCWD(cwd, rawPath) || isSensitiveWritePath(rawPath) {
				return true, scopeKey, "high"
			}
			// Routine edits/writes inside the workspace run smoothly without prompt fatigue.
			return false, scopeKey, ""
		}
		if toolName == "tool_hub" {
			return true, scopeKey, "medium"
		}
		if _, req := sessionConfirmSet[toolName]; req {
			return true, scopeKey, "medium"
		}
		return false, scopeKey, ""
	}
}
