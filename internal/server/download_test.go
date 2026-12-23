package server

import (
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDownloadWorkspaceFile(t *testing.T) {
	cwd := t.TempDir()
	exportDir := filepath.Join(cwd, "exports")
	if err := os.MkdirAll(exportDir, 0o755); err != nil {
		t.Fatal(err)
	}
	csvContent := "\xef\xbb\xbf日期,金额\n2026-12-15,12500.00\n"
	csvPath := filepath.Join(exportDir, "2026-12-流水.csv")
	if err := os.WriteFile(csvPath, []byte(csvContent), 0o644); err != nil {
		t.Fatal(err)
	}
	// Hidden/sensitive files must be blocked.
	if err := os.WriteFile(filepath.Join(cwd, ".env"), []byte("SECRET=1"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cwd, "secret.db"), []byte("sqlite"), 0o644); err != nil {
		t.Fatal(err)
	}

	cfg := DefaultServerConfig()
	cfg.Cwd = cwd
	cfg.SessionsDir = filepath.Join(cwd, ".xgbot", "sessions")
	st, err := NewAppState(cfg)
	if err != nil {
		t.Fatalf("NewAppState: %v", err)
	}
	defer st.Close()
	handler := NewHandler(st)

	// 1. Valid CSV with Chinese filename downloads cleanly.
	req := httptest.NewRequest(http.MethodGet, "/files/download?path="+url.QueryEscape("exports/2026-12-流水.csv"), nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 for csv download, got %d: %s", rec.Code, rec.Body.String())
	}
	if rec.Body.String() != csvContent {
		t.Fatalf("unexpected body: %q", rec.Body.String())
	}
	if ct := rec.Header().Get("Content-Type"); !strings.Contains(ct, "text/csv") {
		t.Fatalf("expected text/csv content-type, got %q", ct)
	}
	if cd := rec.Header().Get("Content-Disposition"); !strings.Contains(cd, "attachment;") || !strings.Contains(cd, "filename*=UTF-8''") {
		t.Fatalf("expected RFC5987 Content-Disposition, got %q", cd)
	}

	// 2. Traversal, hidden files, and non-whitelisted extensions are blocked.
	for _, bad := range []string{"../outside.csv", ".env", ".xgbot/config.toml", "secret.db", "exports"} {
		r := httptest.NewRequest(http.MethodGet, "/files/download?path="+url.QueryEscape(bad), nil)
		w := httptest.NewRecorder()
		handler.ServeHTTP(w, r)
		if w.Code != http.StatusBadRequest {
			t.Fatalf("expected 400 for bad path %q, got %d (%s)", bad, w.Code, w.Body.String())
		}
	}
}
