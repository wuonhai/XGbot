package server

import (
	"bytes"
	"compress/gzip"
	"io"
	"io/fs"
	"net/http"
	"net/http/httptest"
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
}
