package server

import (
	"context"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const secretRedactedToken = "[REDACTED]"

var genericSecretPatterns = []*regexp.Regexp{
	regexp.MustCompile(`(?i)\bBearer\s+[A-Za-z0-9._\-]{16,}\b`),
	regexp.MustCompile(`\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_\-]{16,}\b`),
	regexp.MustCompile(`\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b`),
	regexp.MustCompile(`\bAKIA[0-9A-Z]{16}\b`),
	regexp.MustCompile(`\bAIza[0-9A-Za-z_\-]{30,}\b`),
	regexp.MustCompile(`\bxox[baprs]-[A-Za-z0-9\-]{16,}\b`),
}

// IsProtectedStoragePath reports whether targetPath resolves to a sensitive host
// credential or config storage path (.xgbot/config.toml, secrets*, api-tokens*)
// that Bot file/shell tools must never read or overwrite.
func IsProtectedStoragePath(cwd, sessionsDir, targetPath string) bool {
	raw := strings.TrimSpace(targetPath)
	if raw == "" {
		return false
	}
	abs := raw
	if !filepath.IsAbs(abs) && cwd != "" {
		abs = filepath.Join(cwd, abs)
	}
	abs = filepath.Clean(abs)
	if resolved, err := filepath.EvalSymlinks(abs); err == nil {
		abs = resolved
	}
	norm := strings.ToLower(filepath.ToSlash(abs))
	base := strings.ToLower(filepath.Base(abs))

	if strings.Contains(norm, "/.xgbot/") || strings.HasSuffix(norm, "/.xgbot") {
		if base == "config.toml" || strings.HasPrefix(base, "secrets") || strings.HasPrefix(base, "api-tokens") {
			return true
		}
	}
	if sessionsDir != "" {
		sRoot := filepath.Clean(filepath.Dir(sessionsDir))
		if resolved, err := filepath.EvalSymlinks(sRoot); err == nil {
			sRoot = resolved
		}
		cfgCandidate := strings.ToLower(filepath.ToSlash(filepath.Join(sRoot, ConfigFileName)))
		if norm == cfgCandidate {
			return true
		}
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		homeCfg := strings.ToLower(filepath.ToSlash(filepath.Join(home, ConfigDirName, ConfigFileName)))
		if norm == homeCfg {
			return true
		}
	}
	return false
}

// CommandTargetsProtectedStorage inspects a shell command for direct references to
// sensitive XGbot credential files (best-effort defense-in-depth alongside approvals).
func CommandTargetsProtectedStorage(cmd string) bool {
	lower := strings.ToLower(strings.ReplaceAll(cmd, `\`, "/"))
	for _, needle := range []string{
		".xgbot/config.toml",
		".xgbot/secrets",
		".xgbot/api-tokens",
	} {
		if strings.Contains(lower, needle) {
			return true
		}
	}
	return false
}

// RedactSecrets masks configured provider API keys (plaintext, JSON-escaped, and
// URL-encoded) plus generic sk-*/ghp_*/AKIA/AIza/xox*-/Bearer tokens using Go stdlib.
func RedactSecrets(text string, secrets []string) string {
	if text == "" {
		return text
	}
	out := text
	for _, raw := range secrets {
		s := strings.TrimSpace(raw)
		if len(s) < 8 {
			continue
		}
		if strings.Contains(out, s) {
			out = strings.ReplaceAll(out, s, secretRedactedToken)
		}
		if esc := url.QueryEscape(s); esc != s && strings.Contains(out, esc) {
			out = strings.ReplaceAll(out, esc, secretRedactedToken)
		}
	}
	// Fast-path check before running regexes on clean tool outputs.
	hasCandidate := strings.Contains(out, "sk-") ||
		strings.Contains(out, "ghp_") ||
		strings.Contains(out, "gho_") ||
		strings.Contains(out, "ghu_") ||
		strings.Contains(out, "ghs_") ||
		strings.Contains(out, "ghr_") ||
		strings.Contains(out, "AKIA") ||
		strings.Contains(out, "AIza") ||
		strings.Contains(out, "xox") ||
		strings.Contains(strings.ToLower(out), "bearer ")
	if !hasCandidate {
		return out
	}
	for _, re := range genericSecretPatterns {
		out = re.ReplaceAllStringFunc(out, func(m string) string {
			if strings.HasPrefix(strings.ToLower(m), "bearer ") {
				return "Bearer " + secretRedactedToken
			}
			return secretRedactedToken
		})
	}
	return out
}

// collectActiveSecrets gathers currently configured plaintext API keys for output redaction.
func (a *AppState) collectActiveSecrets() []string {
	seen := make(map[string]struct{})
	var out []string
	add := func(k string) {
		k = strings.TrimSpace(k)
		if len(k) < 8 {
			return
		}
		if _, ok := seen[k]; ok {
			return
		}
		seen[k] = struct{}{}
		out = append(out, k)
	}
	add(a.config.APIKey)
	if a.config.WebToolsConfig != nil {
		add(a.config.WebToolsConfig.APIKey)
	}
	if a.providers != nil {
		for _, k := range a.providers.ActiveSecrets() {
			add(k)
		}
	}
	return out
}

// afterToolRedactHook composes secret redaction after an inner AfterToolCallHook (e.g. SpillPolicy).
func (a *AppState) afterToolRedactHook(inner agent.AfterToolCallHook) agent.AfterToolCallHook {
	return func(ctx context.Context, toolCallID, toolName string, args map[string]any, res agent.ToolResult, durationMs int64) (agent.AfterToolCallResult, error) {
		var combined agent.AfterToolCallResult
		effective := res.Content
		if inner != nil {
			innerRes, err := inner(ctx, toolCallID, toolName, args, res, durationMs)
			if err != nil {
				return agent.AfterToolCallResult{}, err
			}
			combined = innerRes
			if innerRes.Content != nil {
				effective = innerRes.Content
			}
		}
		secrets := a.collectActiveSecrets()
		changed := false
		outBlocks := make([]ai.ContentBlock, len(effective))
		for i, blk := range effective {
			if blk.Type == "text" && blk.Text != "" {
				redacted := RedactSecrets(blk.Text, secrets)
				if redacted != blk.Text {
					blk.Text = redacted
					changed = true
				}
			}
			outBlocks[i] = blk
		}
		if changed {
			combined.Content = outBlocks
		}
		return combined, nil
	}
}
