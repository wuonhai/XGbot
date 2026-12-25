package server

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/simdaccel"
)

const (
	secretRedactedToken = simdaccel.RedactedToken
	secretRefVaultCap   = 500
)

// SecretRefVault stores redacted secrets in a bounded FIFO/LRU map keyed by deterministic
// 10-hex SHA-256 placeholders (`{{xgbot-secret:<10hex>}}`), allowing local execution/edit
// tools to safely round-trip credentials without ever exposing raw values to LLM transcripts
// or external network tools (Alma secretRedaction pattern).
type SecretRefVault struct {
	mu    sync.RWMutex
	refs  map[string]string
	order []string
}

// NewSecretRefVault creates an empty bounded SecretRefVault.
func NewSecretRefVault() *SecretRefVault {
	return &SecretRefVault{refs: make(map[string]string, 32)}
}

// Register stores secret and returns its opaque reference token `{{xgbot-secret:<10hex>}}`.
func (v *SecretRefVault) Register(secret string) string {
	s := strings.TrimSpace(secret)
	if len(s) < 8 {
		return s
	}
	sum := sha256.Sum256([]byte(s))
	ref := fmt.Sprintf("{{xgbot-secret:%s}}", hex.EncodeToString(sum[:])[:10])
	v.mu.Lock()
	if _, exists := v.refs[ref]; !exists {
		if len(v.order) >= secretRefVaultCap {
			oldest := v.order[0]
			v.order = v.order[1:]
			delete(v.refs, oldest)
		}
		v.order = append(v.order, ref)
		v.refs[ref] = s
	}
	v.mu.Unlock()
	return ref
}

// RedactToRefs replaces explicit secrets with opaque `{{xgbot-secret:<10hex>}}` refs, then
// runs AVX2 generic secret redaction on any remaining unknown keys.
func (v *SecretRefVault) RedactToRefs(text string, secrets []string) string {
	if text == "" {
		return text
	}
	out := text
	for _, s := range secrets {
		s = strings.TrimSpace(s)
		if len(s) < 8 || !strings.Contains(out, s) {
			continue
		}
		ref := v.Register(s)
		out = strings.ReplaceAll(out, s, ref)
	}
	return simdaccel.RedactSecrets(out, nil)
}

// IsLocalSecretRestoreAllowed reports whether toolName is a local-only execution/edit tool
// permitted to re-inject secret refs (NEVER web_fetch, web_search, or remote MCP tools).
func IsLocalSecretRestoreAllowed(toolName string) bool {
	switch strings.ToLower(strings.TrimSpace(toolName)) {
	case "bash", "sh", "zsh", "powershell", "shell", "edit", "write":
		return true
	default:
		return false
	}
}

// RestoreInArgs restores `{{xgbot-secret:<10hex>}}` tokens ONLY when toolName is a local-only tool.
func (v *SecretRefVault) RestoreInArgs(toolName string, args map[string]any) (map[string]any, bool) {
	if v == nil || args == nil || !IsLocalSecretRestoreAllowed(toolName) {
		return args, false
	}
	v.mu.RLock()
	if len(v.refs) == 0 {
		v.mu.RUnlock()
		return args, false
	}
	snapshot := make(map[string]string, len(v.refs))
	for k, val := range v.refs {
		snapshot[k] = val
	}
	v.mu.RUnlock()

	changed := false
	var walk func(any) any
	walk = func(val any) any {
		switch x := val.(type) {
		case string:
			if !strings.Contains(x, "{{xgbot-secret:") {
				return x
			}
			cur := x
			for ref, raw := range snapshot {
				if strings.Contains(cur, ref) {
					cur = strings.ReplaceAll(cur, ref, raw)
					changed = true
				}
			}
			return cur
		case map[string]any:
			cp := make(map[string]any, len(x))
			for k, v2 := range x {
				cp[k] = walk(v2)
			}
			return cp
		case []any:
			cp := make([]any, len(x))
			for i, v2 := range x {
				cp[i] = walk(v2)
			}
			return cp
		default:
			return val
		}
	}
	out := walk(args).(map[string]any)
	return out, changed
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

	// Block any .xgbot/config.toml or .xgbot/secrets* or .xgbot/api-tokens* file.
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
// URL-encoded) plus generic sk-*/ghp_*/AKIA/AIza/xox*-/Bearer tokens from outbound tool text
// using Go 1.28 AVX2 SIMD pre-filtering with zero-alloc fast paths.
func RedactSecrets(text string, secrets []string) string {
	return simdaccel.RedactSecrets(text, secrets)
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
