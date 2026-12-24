package server

import (
	"bytes"
	"compress/gzip"
	"io"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/web"
)

func TestAcceptsEncodingParsing(t *testing.T) {
	cases := []struct {
		header string
		coding string
		want   bool
	}{
		{"gzip, deflate, br", "br", true},
		{"gzip, deflate, br", "gzip", true},
		{"br;q=0, gzip;q=0.8", "br", false},
		{"br;q=0, gzip;q=0.8", "gzip", true},
		{"GZIP;Q=0.5, zstd", "gzip", true},
		{"foobar, deflate", "br", false},
		{"", "br", false},
	}
	for _, tc := range cases {
		if got := acceptsEncoding(tc.header, tc.coding); got != tc.want {
			t.Errorf("acceptsEncoding(%q, %q) = %v, want %v", tc.header, tc.coding, got, tc.want)
		}
	}
}

func TestWebStaticBrotliGzipNegotiationAndETag304(t *testing.T) {
	mux := http.NewServeMux()
	registerWebRoutes(mux)

	rawWorker, err := fs.ReadFile(web.FS, "vendor/openblocks/worker.js")
	if err != nil {
		t.Fatalf("read embedded worker.js: %v", err)
	}
	rawApp, err := fs.ReadFile(web.FS, "app.mjs")
	if err != nil {
		t.Fatalf("read embedded app.mjs: %v", err)
	}

	// 1. Pre-compressed Brotli for large vendored worker.js
	reqBr := httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil)
	reqBr.Header.Set("Accept-Encoding", "gzip, deflate, br")
	recBr := httptest.NewRecorder()
	mux.ServeHTTP(recBr, reqBr)

	if recBr.Code != http.StatusOK {
		t.Fatalf("expected 200 for br worker.js, got %d", recBr.Code)
	}
	if got := recBr.Header().Get("Content-Encoding"); got != "br" {
		t.Fatalf("expected Content-Encoding=br, got %q", got)
	}
	if got := recBr.Header().Get("Vary"); !strings.Contains(got, "Accept-Encoding") {
		t.Fatalf("expected Vary to contain Accept-Encoding, got %q", got)
	}
	if got := recBr.Header().Get("Cache-Control"); !strings.Contains(got, "immutable") {
		t.Fatalf("expected immutable vendor Cache-Control, got %q", got)
	}
	if recBr.Body.Len() >= len(rawWorker)/2 {
		t.Fatalf("expected br worker.js < 50%% of raw (%d B), got %d B", len(rawWorker), recBr.Body.Len())
	}
	etagBr := recBr.Header().Get("ETag")
	if !strings.HasSuffix(etagBr, `-br"`) {
		t.Fatalf("expected -br scoped ETag, got %q", etagBr)
	}

	// 2. Conditional GET with comma-separated weak ETag returns 304 + empty body + Vary
	req304 := httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil)
	req304.Header.Set("Accept-Encoding", "gzip, deflate, br")
	req304.Header.Set("If-None-Match", `"other", W/`+etagBr)
	rec304 := httptest.NewRecorder()
	mux.ServeHTTP(rec304, req304)
	if rec304.Code != http.StatusNotModified || rec304.Body.Len() != 0 {
		t.Fatalf("expected 304 empty body for matching ETag list, got code=%d len=%d", rec304.Code, rec304.Body.Len())
	}
	if got := rec304.Header().Get("Vary"); !strings.Contains(got, "Accept-Encoding") {
		t.Fatalf("expected Vary: Accept-Encoding on 304, got %q", got)
	}

	// 3. Explicit br;q=0 falls back to lazy stdlib gzip and decompresses byte-exact
	reqGz := httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil)
	reqGz.Header.Set("Accept-Encoding", "br;q=0, gzip")
	recGz := httptest.NewRecorder()
	mux.ServeHTTP(recGz, reqGz)
	if recGz.Code != http.StatusOK || recGz.Header().Get("Content-Encoding") != "gzip" {
		t.Fatalf("expected 200 gzip fallback, got code=%d enc=%q", recGz.Code, recGz.Header().Get("Content-Encoding"))
	}
	etagGz := recGz.Header().Get("ETag")
	if etagGz == etagBr || !strings.HasSuffix(etagGz, `-gz"`) {
		t.Fatalf("expected distinct -gz ETag, got %q (br=%q)", etagGz, etagBr)
	}
	gr, err := gzip.NewReader(bytes.NewReader(recGz.Body.Bytes()))
	if err != nil {
		t.Fatalf("gzip.NewReader(worker.js): %v", err)
	}
	decompressed, err := io.ReadAll(gr)
	_ = gr.Close()
	if err != nil || !bytes.Equal(decompressed, rawWorker) {
		t.Fatalf("gzip decompressed worker.js mismatch (err=%v, len=%d vs %d)", err, len(decompressed), len(rawWorker))
	}

	// 4. Cross-encoding ETag mismatch must NOT return 304
	reqMismatch := httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil)
	reqMismatch.Header.Set("Accept-Encoding", "br")
	reqMismatch.Header.Set("If-None-Match", etagGz)
	recMismatch := httptest.NewRecorder()
	mux.ServeHTTP(recMismatch, reqMismatch)
	if recMismatch.Code != http.StatusOK || recMismatch.Header().Get("Content-Encoding") != "br" {
		t.Fatalf("expected 200 br when If-None-Match has -gz ETag, got code=%d enc=%q", recMismatch.Code, recMismatch.Header().Get("Content-Encoding"))
	}

	// 5. App JS without .br sidecar serves lazy cached gzip + no-cache + byte-exact content
	reqApp := httptest.NewRequest(http.MethodGet, "/ui/app.mjs", nil)
	reqApp.Header.Set("Accept-Encoding", "gzip, deflate, br")
	recApp := httptest.NewRecorder()
	mux.ServeHTTP(recApp, reqApp)
	if recApp.Code != http.StatusOK || recApp.Header().Get("Content-Encoding") != "gzip" {
		t.Fatalf("expected 200 gzip for app.mjs, got code=%d enc=%q", recApp.Code, recApp.Header().Get("Content-Encoding"))
	}
	if recApp.Header().Get("Cache-Control") != "no-cache" {
		t.Fatalf("expected no-cache for app.mjs, got %q", recApp.Header().Get("Cache-Control"))
	}
	grApp, err := gzip.NewReader(bytes.NewReader(recApp.Body.Bytes()))
	if err != nil {
		t.Fatalf("gzip.NewReader(app.mjs): %v", err)
	}
	decompressedApp, err := io.ReadAll(grApp)
	_ = grApp.Close()
	if err != nil || !bytes.Equal(decompressedApp, rawApp) {
		t.Fatalf("gzip decompressed app.mjs mismatch (err=%v, len=%d vs %d)", err, len(decompressedApp), len(rawApp))
	}

	// 6. Identity request (no Accept-Encoding) returns exact uncompressed bytes
	reqRaw := httptest.NewRequest(http.MethodGet, "/ui/app.mjs", nil)
	recRaw := httptest.NewRecorder()
	mux.ServeHTTP(recRaw, reqRaw)
	if recRaw.Code != http.StatusOK || recRaw.Header().Get("Content-Encoding") != "" || !bytes.Equal(recRaw.Body.Bytes(), rawApp) {
		t.Fatalf("expected raw uncompressed app.mjs, got code=%d enc=%q len=%d", recRaw.Code, recRaw.Header().Get("Content-Encoding"), recRaw.Body.Len())
	}

	// 7. Advanced widget sandbox carries isolated networkless CSP while root keeps strict webCSP
	reqRoot := httptest.NewRequest(http.MethodGet, "/", nil)
	recRoot := httptest.NewRecorder()
	mux.ServeHTTP(recRoot, reqRoot)
	if strings.Contains(recRoot.Header().Get("Content-Security-Policy"), "script-src 'unsafe-inline'") {
		t.Fatalf("root CSP must not allow inline scripts: %q", recRoot.Header().Get("Content-Security-Policy"))
	}
	reqBox := httptest.NewRequest(http.MethodGet, "/ui/widget-sandbox.html", nil)
	recBox := httptest.NewRecorder()
	mux.ServeHTTP(recBox, reqBox)
	boxCSP := recBox.Header().Get("Content-Security-Policy")
	if recBox.Code != http.StatusOK || !strings.Contains(boxCSP, "default-src 'none'") || !strings.Contains(boxCSP, "connect-src 'none'") {
		t.Fatalf("unexpected widget-sandbox.html response: code=%d csp=%q", recBox.Code, boxCSP)
	}
}

func TestWebStaticDiskDevModeLiveReload(t *testing.T) {
	dir := t.TempDir()
	mustWrite := func(rel, content string) {
		t.Helper()
		full := filepath.Join(dir, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatalf("mkdir %s: %v", rel, err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatalf("write %s: %v", rel, err)
		}
	}

	mustWrite("index.html", "<!doctype html><title>v1</title>")
	mustWrite("style.css", "body { color: #111; }")
	mustWrite("widget-sandbox.html", "<!doctype html>sandbox")
	mustWrite("vendor/openblocks/worker.js", "self.onmessage = () => {}")
	mustWrite("app.test.mjs", "secret test file")
	mustWrite("embed.go", "package web")

	mux := http.NewServeMux()
	registerWebRoutesWithDir(mux, dir)

	// 1. Initial read from disk with no-store & strict CSP
	rec1 := httptest.NewRecorder()
	mux.ServeHTTP(rec1, httptest.NewRequest(http.MethodGet, "/ui/style.css", nil))
	if rec1.Code != http.StatusOK || rec1.Body.String() != "body { color: #111; }" {
		t.Fatalf("unexpected initial style.css: code=%d body=%q", rec1.Code, rec1.Body.String())
	}
	if rec1.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("expected Cache-Control: no-store in disk dev mode, got %q", rec1.Header().Get("Cache-Control"))
	}
	if ct := rec1.Header().Get("Content-Type"); ct != "text/css; charset=utf-8" {
		t.Fatalf("expected text/css; charset=utf-8, got %q", ct)
	}

	// 2. Edit style.css AND add a brand-new module on disk WITHOUT restarting mux -> served live immediately!
	mustWrite("style.css", "body { color: #2563eb; }")
	mustWrite("ui/live_module.mjs", "export const hot = true;")

	rec2 := httptest.NewRecorder()
	mux.ServeHTTP(rec2, httptest.NewRequest(http.MethodGet, "/ui/style.css", nil))
	if rec2.Code != http.StatusOK || rec2.Body.String() != "body { color: #2563eb; }" {
		t.Fatalf("expected live updated style.css without restart, got code=%d body=%q", rec2.Code, rec2.Body.String())
	}

	recNew := httptest.NewRecorder()
	mux.ServeHTTP(recNew, httptest.NewRequest(http.MethodGet, "/ui/ui/live_module.mjs", nil))
	if recNew.Code != http.StatusOK || recNew.Body.String() != "export const hot = true;" {
		t.Fatalf("expected newly created module on disk, got code=%d body=%q", recNew.Code, recNew.Body.String())
	}
	if ct := recNew.Header().Get("Content-Type"); ct != "text/javascript; charset=utf-8" {
		t.Fatalf("expected text/javascript; charset=utf-8 for .mjs, got %q", ct)
	}

	// 3. Dedicated CSP preserved for worker.js and widget-sandbox.html
	recWorker := httptest.NewRecorder()
	mux.ServeHTTP(recWorker, httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil))
	if recWorker.Code != http.StatusOK || !strings.Contains(recWorker.Header().Get("Content-Security-Policy"), "'wasm-unsafe-eval'") {
		t.Fatalf("unexpected worker.js response in disk mode: code=%d csp=%q", recWorker.Code, recWorker.Header().Get("Content-Security-Policy"))
	}
	recBox := httptest.NewRecorder()
	mux.ServeHTTP(recBox, httptest.NewRequest(http.MethodGet, "/ui/widget-sandbox.html", nil))
	if recBox.Code != http.StatusOK || !strings.Contains(recBox.Header().Get("Content-Security-Policy"), "connect-src 'none'") {
		t.Fatalf("unexpected widget-sandbox.html response in disk mode: code=%d csp=%q", recBox.Code, recBox.Header().Get("Content-Security-Policy"))
	}

	// 4. Test files, Go source files, and traversal attempts are blocked
	for _, blocked := range []string{"/ui/app.test.mjs", "/ui/embed.go", "/ui/scripts/gen_brotli.mjs", "/ui/.hidden"} {
		rec := httptest.NewRecorder()
		mux.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, blocked, nil))
		if rec.Code != http.StatusNotFound {
			t.Fatalf("expected 404 for %s, got %d", blocked, rec.Code)
		}
	}
}

func TestParseCLIArgsWebDirAndValidation(t *testing.T) {
	validDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(validDir, "index.html"), []byte("<!doctype html>"), 0o644); err != nil {
		t.Fatalf("write index.html: %v", err)
	}
	emptyDir := t.TempDir()

	// Env var XGBOT_WEB_DIR works and CLI --web-dir overrides it
	cliEnv, err := ParseCLIArgsWithEnv([]string{"--sessions-dir", t.TempDir()}, map[string]string{"XGBOT_WEB_DIR": validDir})
	if err != nil {
		t.Fatalf("ParseCLIArgsWithEnv(env): %v", err)
	}
	if cliEnv.Config.WebDir != validDir {
		t.Fatalf("expected WebDir=%q from env, got %q", validDir, cliEnv.Config.WebDir)
	}
	st, err := cliEnv.IntoAppState()
	if err != nil {
		t.Fatalf("IntoAppState(valid web-dir): %v", err)
	}
	st.Close()

	// Missing index.html fails fast
	cliBad, err := ParseCLIArgsWithEnv([]string{"--web-dir", emptyDir, "--sessions-dir", t.TempDir()}, map[string]string{"XGBOT_WEB_DIR": validDir})
	if err != nil {
		t.Fatalf("ParseCLIArgsWithEnv(flag override): %v", err)
	}
	if cliBad.Config.WebDir != emptyDir {
		t.Fatalf("expected --web-dir flag to override env, got %q", cliBad.Config.WebDir)
	}
	if _, err := cliBad.IntoAppState(); err == nil || !strings.Contains(err.Error(), "index.html") {
		t.Fatalf("expected fail-fast error for directory missing index.html, got %v", err)
	}
}

func TestExampleConfigFilesParseCleanly(t *testing.T) {
	cfgPath := filepath.Join("..", "..", "config.example.toml")
	cfg, err := LoadXgbotConfigFile(cfgPath)
	if err != nil {
		t.Fatalf("LoadXgbotConfigFile(%s): %v", cfgPath, err)
	}
	if cfg == nil {
		t.Fatalf("expected non-nil config from %s", cfgPath)
	}
	id, prof, ok := cfg.ActiveProfile()
	if !ok || id == "" || prof.BaseURL == "" || prof.Model == "" {
		t.Fatalf("expected valid active profile in %s, got id=%q prof=%+v ok=%v", cfgPath, id, prof, ok)
	}
	if len(cfg.ModelProviders) < 3 {
		t.Fatalf("expected multi-provider examples in %s, got %d", cfgPath, len(cfg.ModelProviders))
	}
	if _, _, err := cfg.ParsedThinking(); err != nil {
		t.Fatalf("invalid thinking level in %s: %v", cfgPath, err)
	}

	mcpPath := filepath.Join("..", "..", "mcp.example.toml")
	hubs, err := loadMCP(mcpPath, t.TempDir())
	if err != nil {
		t.Fatalf("loadMCP(%s): %v", mcpPath, err)
	}
	if len(hubs) < 2 {
		t.Fatalf("expected both stdio and HTTP MCP examples in %s, got %d", mcpPath, len(hubs))
	}
}
