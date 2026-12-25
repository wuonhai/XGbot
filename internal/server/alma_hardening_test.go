package server

import (
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestDestructiveShellExemptFromAllowSession(t *testing.T) {
	allowAllScopes := func(scope string) bool { return scope != "" }

	// Normal git command in an allowed scope is auto-approved.
	need, _, _ := EvaluateToolApproval(
		PermissionDefault, nil, nil, "/tmp/work",
		"bash", map[string]any{"command": "git commit -m test"},
		allowAllScopes,
	)
	if need {
		t.Fatal("expected non-destructive git command in allowed scope to be auto-approved")
	}

	// Destructive shell commands MUST STILL require explicit HITL approval even when allowAllScopes returns true!
	for _, cmd := range []string{
		"git reset --hard HEAD~3",
		"git push --force origin main",
		"git clean -fdx",
		"git branch -D release",
		"rm -rf ./build",
		"find . -name '*.tmp' -delete",
		"sudo apt-get remove foo",
	} {
		need, scope, risk := EvaluateToolApproval(
			PermissionDefault, nil, nil, "/tmp/work",
			"bash", map[string]any{"command": cmd},
			allowAllScopes,
		)
		if !need || scope != "" || risk != "high" {
			t.Fatalf("PM-411 violation for %q: got need=%v scope=%q risk=%q, want need=true scope=\"\" risk=\"high\"", cmd, need, scope, risk)
		}
	}
}

func TestRedactSecretsRemovesAPIKeysAndTokens(t *testing.T) {
	secret := "sk-live-super-secret-value-9876543210"
	redacted := RedactSecrets("token="+secret+" bearer=ghp_123456789012345678901234567890123456", []string{secret})
	if strings.Contains(redacted, secret) || strings.Contains(redacted, "ghp_123456") {
		t.Fatalf("expected secrets to be redacted, got %q", redacted)
	}
	if !strings.Contains(redacted, "[REDACTED]") {
		t.Fatalf("expected [REDACTED] placeholder, got %q", redacted)
	}
}

func TestLoopGuardStripsVolatileTimingKeys(t *testing.T) {
	var g LoopGuard
	for i := 0; i < 3; i++ {
		msg := ai.Message{
			Role: "toolResult",
			Content: []ai.ContentBlock{
				ai.TextBlock(`{"status":"pending","durationMs":` + string(rune('1'+i)) + `,"updatedAt":170000000` + string(rune('0'+i)) + `}`),
			},
		}
		rep := g.Observe("poll_job", map[string]any{"id": "job-1"}, msg, LoopGuardVersion)
		if i == 2 && rep == nil {
			t.Fatal("expected LoopGuard to detect identical repeated output after stripping volatile *Ms/*At keys")
		}
	}
}
