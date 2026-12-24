package server

import (
	"net/url"
	"path/filepath"
	"strings"
	"testing"
)

func TestProtectedStorageFenceAndSecretRedaction(t *testing.T) {
	cwd := t.TempDir()
	sessionsDir := filepath.Join(cwd, ".xgbot", "sessions")

	if !IsProtectedStoragePath(cwd, sessionsDir, filepath.Join(".xgbot", "config.toml")) {
		t.Fatal("expected .xgbot/config.toml to be protected")
	}
	if !IsProtectedStoragePath(cwd, sessionsDir, filepath.Join(cwd, ".xgbot", "secrets.json")) {
		t.Fatal("expected .xgbot/secrets.json to be protected")
	}
	if IsProtectedStoragePath(cwd, sessionsDir, filepath.Join(cwd, "README.md")) {
		t.Fatal("README.md should not be protected")
	}
	if IsProtectedStoragePath(cwd, sessionsDir, filepath.Join(sessionsDir, "memory", "INDEX.md")) {
		t.Fatal("memory/INDEX.md should not be protected")
	}

	if !CommandTargetsProtectedStorage(`cat .xgbot\config.toml`) {
		t.Fatal("expected shell command targeting .xgbot/config.toml to be detected")
	}
	if CommandTargetsProtectedStorage(`go test ./...`) {
		t.Fatal("normal command should not trigger protected storage guard")
	}

	key := "sk-live-secret-key-1234567890"
	sample := "plain=" + key + " url=" + url.QueryEscape(key) + " bearer=Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc"
	redacted := RedactSecrets(sample, []string{key})
	if strings.Contains(redacted, key) || strings.Contains(redacted, "eyJhbGciOiJIUzI1Ni") {
		t.Fatalf("secrets leaked after redaction: %s", redacted)
	}
	if !strings.Contains(redacted, secretRedactedToken) {
		t.Fatalf("expected redaction marker, got %s", redacted)
	}
}
