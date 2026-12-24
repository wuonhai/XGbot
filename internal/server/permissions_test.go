package server

import (
	"path/filepath"
	"testing"
)

func TestEvaluateToolApprovalPresetsAndAllowSession(t *testing.T) {
	cwd := t.TempDir()
	empty := map[string]struct{}{}
	allowed := map[string]bool{}
	isAllowed := func(s string) bool { return allowed[s] }

	// Default mode: read-only shell, safe dev/test commands, and in-workspace writes auto-allow.
	for _, cmd := range []string{
		`ls -la && find skills -maxdepth 2 -type f | head -50`,
		`go test ./...`,
		`go vet ./... && go build ./...`,
		`npm test`,
		`pytest tests/`,
		`mkdir -p tmp/reports`,
	} {
		req, _, _ := EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "bash", map[string]any{"command": cmd}, isAllowed)
		if req {
			t.Fatalf("default mode must auto-allow safe command %q", cmd)
		}
	}

	req, _, _ := EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "write", map[string]any{
		"path": filepath.Join(cwd, "notes.md"),
	}, isAllowed)
	if req {
		t.Fatal("default mode should auto-allow normal write inside workspace")
	}

	// Default mode: sensitive files (.env) and outside-cwd writes require high-risk approval.
	for _, badPath := range []string{
		filepath.Join(cwd, ".env"),
		filepath.Join(filepath.Dir(cwd), "outside.txt"),
	} {
		req, _, risk := EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "write", map[string]any{"path": badPath}, isAllowed)
		if !req || risk != "high" {
			t.Fatalf("default mode must require high-risk approval for %q: req=%v risk=%q", badPath, req, risk)
		}
	}

	// Default mode: mutating shell commands ask once, then session allowlist skips repeat prompts.
	req, scope, risk := EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "bash", map[string]any{
		"command": `git commit -m "test"`,
	}, isAllowed)
	if !req || scope != "bash:git" || risk != "medium" {
		t.Fatalf("default mode mutating git: got req=%v scope=%q risk=%q", req, scope, risk)
	}
	allowed["bash:git"] = true
	req, _, _ = EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "bash", map[string]any{
		"command": `git add .`,
	}, isAllowed)
	if req {
		t.Fatal("session allowlist should allow subsequent bash:git calls")
	}

	// Default mode: destructive rm -rf requires high-risk approval.
	req, _, risk = EvaluateToolApproval(PermissionDefault, empty, empty, cwd, "bash", map[string]any{
		"command": "rm -rf ./dist",
	}, nil)
	if !req || risk != "high" {
		t.Fatalf("default mode must require high-risk approval for rm -rf: req=%v risk=%q", req, risk)
	}

	// YOLO mode: skips all HITL prompts (catastrophic guard still runs inside shell tool).
	for _, tc := range []struct {
		tool string
		args map[string]any
	}{
		{"write", map[string]any{"path": filepath.Join(filepath.Dir(cwd), "outside.txt")}},
		{"bash", map[string]any{"command": "rm -rf ./dist"}},
		{"bash", map[string]any{"command": `git commit -m "auto"`}},
	} {
		req, _, _ := EvaluateToolApproval(PermissionYolo, empty, empty, cwd, tc.tool, tc.args, nil)
		if req {
			t.Fatalf("yolo mode must skip approval for %s %v", tc.tool, tc.args)
		}
	}

	// Strict mode: even read-only shell & in-workspace write require approval.
	req, _, _ = EvaluateToolApproval(PermissionStrict, empty, empty, cwd, "bash", map[string]any{
		"command": "ls -la",
	}, nil)
	if !req {
		t.Fatal("strict mode must require approval for shell commands")
	}
	req, _, _ = EvaluateToolApproval(PermissionStrict, empty, empty, cwd, "write", map[string]any{
		"path": filepath.Join(cwd, "notes.md"),
	}, nil)
	if !req {
		t.Fatal("strict mode must require approval for workspace writes")
	}

	// ask_user is an interactive question tool: always prompts with risk="input" and empty scope even in YOLO.
	for _, mode := range []PermissionMode{PermissionDefault, PermissionYolo, PermissionStrict, PermissionLegacy} {
		req, scope, risk := EvaluateToolApproval(mode, empty, empty, cwd, "ask_user", map[string]any{"question": "请选择门店"}, func(string) bool { return true })
		if !req || scope != "" || risk != "input" {
			t.Fatalf("mode %q: ask_user must always require input without scope: got req=%v scope=%q risk=%q", mode, req, scope, risk)
		}
	}
}
