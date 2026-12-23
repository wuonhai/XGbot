package tools

import "testing"

func TestIsReadOnlyShellCommand(t *testing.T) {
	readOnly := []string{
		`ls -la "C:\Users\wuonhai\Desktop\XGbot" && find "C:\Users\wuonhai\Desktop\XGbot" -maxdepth 2 -type f | head -50`,
		`cd "C:\Users\wuonhai\Desktop\XGbot" && ls -R skills/finance-bookkeeping | head -60`,
		`git status`,
		`git -C /repo log --oneline -n 10`,
		`git diff --stat`,
		`rg -n "foo" internal/ | wc -l`,
		`Get-ChildItem -Name skills`,
		`go version`,
	}
	for _, cmd := range readOnly {
		if !IsReadOnlyShellCommand(cmd) {
			t.Errorf("expected read-only=true for %q", cmd)
		}
	}

	mutating := []string{
		`ls > out.txt`,
		`echo hi >> log.txt`,
		`rm -rf tmp`,
		`find . -name "*.tmp" -delete`,
		`find . -exec rm {} \;`,
		`git push origin main`,
		`git checkout -- file.go`,
		`git branch -D old`,
		`python script.py`,
		`ls $(whoami)`,
		"ls `pwd`",
		`sort -o sorted.txt input.txt`,
		`ls &`,
		"ls\nrm -rf /",
		`FOO=1 ls`,
	}
	for _, cmd := range mutating {
		if IsReadOnlyShellCommand(cmd) {
			t.Errorf("expected read-only=false for %q", cmd)
		}
	}
}

func TestShellAllowScopeKeyAndHighRisk(t *testing.T) {
	if got := ShellAllowScopeKey("bash", `cd /repo && git commit -m "hi"`); got != "bash:git" {
		t.Fatalf("got %q, want bash:git", got)
	}
	if got := ShellAllowScopeKey("write", ""); got != "write" {
		t.Fatalf("got %q, want write", got)
	}
	if !IsHighRiskShellCommand("rm -rf ./build") {
		t.Fatal("expected rm -rf to be high risk")
	}
	if !IsHighRiskShellCommand("git push --force origin main") {
		t.Fatal("expected git push to be high risk")
	}
	if IsHighRiskShellCommand("go test ./...") {
		t.Fatal("expected go test not to be high risk")
	}
}
