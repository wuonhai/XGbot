package server

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io/fs"
	"mime"
	"net/http"
	"os"
	"path"
	"strconv"
	"strings"
	"sync"

	"github.com/wuonhai/XGbot/web"
)

const (
	webCSP               = "default-src 'self'; worker-src 'self'; child-src 'self'; frame-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
	openBlocksWorkerCSP  = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'none'; img-src 'none'; style-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
	widgetSandboxCSP     = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
	vendorCacheControl   = "public, max-age=31536000, immutable"
	minCompressAssetSize = 512
)

type staticAsset struct {
	route        string
	file         string
	mime         string
	csp          string
	cacheControl string
}

var staticAssets = []staticAsset{
	{route: "/", file: "index.html", mime: "text/html"},
	{route: "/ui/style.css", file: "style.css", mime: "text/css"},
	{route: "/ui/app.mjs", file: "app.mjs", mime: "text/javascript"},
	{route: "/ui/hitl.mjs", file: "hitl.mjs", mime: "text/javascript"},
	{route: "/ui/settings.mjs", file: "settings.mjs", mime: "text/javascript"},
	{route: "/ui/workspace.mjs", file: "workspace.mjs", mime: "text/javascript"},
	{route: "/ui/view.mjs", file: "view.mjs", mime: "text/javascript"},
	{route: "/ui/dom.mjs", file: "dom.mjs", mime: "text/javascript"},
	{route: "/ui/tools.mjs", file: "tools.mjs", mime: "text/javascript"},
	{route: "/ui/timeline.mjs", file: "timeline.mjs", mime: "text/javascript"},
	{route: "/ui/events.mjs", file: "events.mjs", mime: "text/javascript"},
	{route: "/ui/mark.svg", file: "mark.svg", mime: "image/svg+xml"},
	{route: "/ui/widget-sandbox.html", file: "widget-sandbox.html", mime: "text/html", csp: widgetSandboxCSP},
	{route: "/ui/ui/state.mjs", file: "ui/state.mjs", mime: "text/javascript"},
	{route: "/ui/ui/openblocks_adapter.mjs", file: "ui/openblocks_adapter.mjs", mime: "text/javascript"},
	{route: "/ui/ui/openblocks_export.mjs", file: "ui/openblocks_export.mjs", mime: "text/javascript"},
	{route: "/ui/ui/openblocks_pool.mjs", file: "ui/openblocks_pool.mjs", mime: "text/javascript"},
	{route: "/ui/ui/advanced_widget.mjs", file: "ui/advanced_widget.mjs", mime: "text/javascript"},
	{route: "/ui/vendor/openblocks/web.mjs", file: "vendor/openblocks/web.mjs", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/core.mjs", file: "vendor/openblocks/core.mjs", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/worker.js", file: "vendor/openblocks/worker.js", mime: "text/javascript", csp: openBlocksWorkerCSP, cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-6GEGHZ2O.js", file: "vendor/openblocks/chunks/chunk-6GEGHZ2O.js", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-UBODB3G4.js", file: "vendor/openblocks/chunks/chunk-UBODB3G4.js", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-VC46IEJQ.js", file: "vendor/openblocks/chunks/chunk-VC46IEJQ.js", mime: "text/javascript", cacheControl: vendorCacheControl},
}

// acceptsEncoding checks RFC 9110 Accept-Encoding headers for a specific coding
// (e.g. "br" or "gzip"), rejecting explicit q=0 opt-outs and partial token matches.
func acceptsEncoding(header, coding string) bool {
	if header == "" {
		return false
	}
	for _, part := range strings.Split(header, ",") {
		item := strings.TrimSpace(part)
		if item == "" {
			continue
		}
		token := item
		params := ""
		if idx := strings.IndexByte(item, ';'); idx >= 0 {
			token = strings.TrimSpace(item[:idx])
			params = item[idx+1:]
		}
		if !strings.EqualFold(token, coding) {
			continue
		}
		q := 1.0
		for _, param := range strings.Split(params, ";") {
			kv := strings.SplitN(strings.TrimSpace(param), "=", 2)
			if len(kv) == 2 && strings.EqualFold(strings.TrimSpace(kv[0]), "q") {
				if parsed, err := strconv.ParseFloat(strings.TrimSpace(kv[1]), 64); err == nil {
					q = parsed
				}
			}
		}
		return q > 0
	}
	return false
}

// etagMatches checks an RFC 9110 If-None-Match header against a strong ETag,
// supporting "*", comma-separated tag lists, and weak "W/" prefixes.
func etagMatches(ifNoneMatch, etag string) bool {
	header := strings.TrimSpace(ifNoneMatch)
	if header == "" {
		return false
	}
	if header == "*" {
		return true
	}
	for _, part := range strings.Split(header, ",") {
		cand := strings.TrimSpace(part)
		if cand == "" {
			continue
		}
		cand = strings.TrimPrefix(cand, "W/")
		if cand == etag {
			return true
		}
	}
	return false
}

func compressGzipBytes(raw []byte) []byte {
	var buf bytes.Buffer
	gw, err := gzip.NewWriterLevel(&buf, gzip.DefaultCompression)
	if err != nil {
		return nil
	}
	if _, err := gw.Write(raw); err != nil {
		return nil
	}
	if err := gw.Close(); err != nil {
		return nil
	}
	if buf.Len() >= len(raw) {
		return nil
	}
	return buf.Bytes()
}

func registerWebRoutes(mux *http.ServeMux) {
	registerWebRoutesWithDir(mux, "")
}

func diskAssetBlocked(relPath string) bool {
	if !fs.ValidPath(relPath) || relPath == "." {
		return true
	}
	if strings.HasSuffix(relPath, ".test.mjs") || strings.HasSuffix(relPath, ".go") || strings.HasSuffix(relPath, ".br") {
		return true
	}
	if relPath == "scripts" || strings.HasPrefix(relPath, "scripts/") {
		return true
	}
	for _, seg := range strings.Split(relPath, "/") {
		if seg == "" || strings.HasPrefix(seg, ".") {
			return true
		}
	}
	return false
}

func diskAssetContentType(relPath string) string {
	switch strings.ToLower(path.Ext(relPath)) {
	case ".mjs", ".js":
		return "text/javascript; charset=utf-8"
	case ".css":
		return "text/css; charset=utf-8"
	case ".html", ".htm":
		return "text/html; charset=utf-8"
	case ".svg":
		return "image/svg+xml; charset=utf-8"
	case ".json":
		return "application/json; charset=utf-8"
	case ".png":
		return "image/png"
	case ".jpg", ".jpeg":
		return "image/jpeg"
	case ".webp":
		return "image/webp"
	case ".woff2":
		return "font/woff2"
	default:
		if ct := mime.TypeByExtension(path.Ext(relPath)); ct != "" {
			return ct
		}
		return "application/octet-stream"
	}
}

func diskAssetCSP(relPath string) string {
	switch relPath {
	case "widget-sandbox.html":
		return widgetSandboxCSP
	case "vendor/openblocks/worker.js":
		return openBlocksWorkerCSP
	default:
		return webCSP
	}
}

func serveDiskWebAsset(w http.ResponseWriter, r *http.Request, diskFS fs.FS, relPath string) {
	if diskAssetBlocked(relPath) {
		http.NotFound(w, r)
		return
	}
	rawBody, err := fs.ReadFile(diskFS, relPath)
	if err != nil {
		http.NotFound(w, r)
		return
	}

	isVendor := strings.HasPrefix(relPath, "vendor/")
	ae := r.Header.Get("Accept-Encoding")
	payload := rawBody
	encoding := ""

	if isVendor && acceptsEncoding(ae, "br") {
		if brBody, brErr := fs.ReadFile(diskFS, relPath+".br"); brErr == nil && len(brBody) > 0 && len(brBody) < len(rawBody) {
			payload = brBody
			encoding = "br"
		}
	}

	w.Header().Add("Vary", "Accept-Encoding")
	w.Header().Set("X-Content-Type-Options", "nosniff")
	w.Header().Set("Content-Security-Policy", diskAssetCSP(relPath))
	if encoding != "" {
		w.Header().Set("Content-Encoding", encoding)
	}

	if isVendor {
		sum := sha256.Sum256(rawBody)
		hashHex := hex.EncodeToString(sum[:8])
		etag := fmt.Sprintf("\"%s\"", hashHex)
		if encoding != "" {
			etag = fmt.Sprintf("\"%s-%s\"", hashHex, encoding)
		}
		w.Header().Set("ETag", etag)
		w.Header().Set("Cache-Control", "no-cache")
		if etagMatches(r.Header.Get("If-None-Match"), etag) {
			w.WriteHeader(http.StatusNotModified)
			return
		}
	} else {
		w.Header().Set("Cache-Control", "no-store")
	}

	w.Header().Set("Content-Type", diskAssetContentType(relPath))
	w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(payload)
}

func registerWebRoutesWithDir(mux *http.ServeMux, webDir string) {
	if strings.TrimSpace(webDir) != "" {
		diskFS := os.DirFS(webDir)
		mux.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) {
			serveDiskWebAsset(w, r, diskFS, "index.html")
		})
		mux.HandleFunc("GET /ui/{path...}", func(w http.ResponseWriter, r *http.Request) {
			serveDiskWebAsset(w, r, diskFS, r.PathValue("path"))
		})
		return
	}

	for _, asset := range staticAssets {
		a := asset
		rawBody, err := fs.ReadFile(web.FS, a.file)
		if err != nil {
			continue
		}
		var brBody []byte
		if b, err := fs.ReadFile(web.FS, a.file+".br"); err == nil && len(b) > 0 && len(b) < len(rawBody) {
			brBody = b
		}
		var (
			gzOnce sync.Once
			gzBody []byte
		)
		getGzip := func() []byte {
			if len(rawBody) < minCompressAssetSize {
				return nil
			}
			gzOnce.Do(func() {
				gzBody = compressGzipBytes(rawBody)
			})
			return gzBody
		}

		sum := sha256.Sum256(rawBody)
		hashHex := hex.EncodeToString(sum[:8])
		etagRaw := fmt.Sprintf("\"%s\"", hashHex)
		etagBr := fmt.Sprintf("\"%s-br\"", hashHex)
		etagGz := fmt.Sprintf("\"%s-gz\"", hashHex)

		csp := a.csp
		if csp == "" {
			csp = webCSP
		}
		cc := a.cacheControl
		if cc == "" {
			cc = "no-cache"
		}
		contentType := fmt.Sprintf("%s; charset=utf-8", a.mime)
		pattern := "GET " + a.route
		if a.route == "/" {
			pattern = "GET /{$}"
		}
		mux.HandleFunc(pattern, func(w http.ResponseWriter, r *http.Request) {
			ae := r.Header.Get("Accept-Encoding")
			payload := rawBody
			etag := etagRaw
			encoding := ""

			if len(brBody) > 0 && acceptsEncoding(ae, "br") {
				payload = brBody
				etag = etagBr
				encoding = "br"
			} else if acceptsEncoding(ae, "gzip") {
				if gz := getGzip(); len(gz) > 0 {
					payload = gz
					etag = etagGz
					encoding = "gzip"
				}
			}

			w.Header().Add("Vary", "Accept-Encoding")
			w.Header().Set("ETag", etag)
			w.Header().Set("Cache-Control", cc)
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.Header().Set("Content-Security-Policy", csp)
			if encoding != "" {
				w.Header().Set("Content-Encoding", encoding)
			}
			if etagMatches(r.Header.Get("If-None-Match"), etag) {
				w.WriteHeader(http.StatusNotModified)
				return
			}
			w.Header().Set("Content-Type", contentType)
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload)
		})
	}
}

func isSameOrigin(origin, host string) bool {
	host = strings.TrimSpace(host)
	if host == "" {
		return false
	}
	var authority string
	if rest, ok := strings.CutPrefix(origin, "http://"); ok {
		authority = rest
	} else if rest, ok := strings.CutPrefix(origin, "https://"); ok {
		authority = rest
	} else {
		return false
	}
	if strings.ContainsAny(authority, "/?#@") {
		return false
	}
	return strings.EqualFold(authority, host)
}

func allowedCORSOrigin(origin string, allowed []string) (string, bool) {
	for _, item := range allowed {
		if item == "*" {
			return "*", true
		}
	}
	for _, item := range allowed {
		if strings.EqualFold(strings.TrimSpace(item), origin) {
			return origin, true
		}
	}
	return "", false
}

func applyCORSHeaders(w http.ResponseWriter, origin string) {
	w.Header().Set("Access-Control-Allow-Origin", origin)
	w.Header().Set("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS")
	w.Header().Set("Access-Control-Allow-Headers", "Content-Type, Idempotency-Key, Authorization")
	w.Header().Add("Vary", "Origin")
}

func corsMiddleware(allowedOrigins []string, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		origin := strings.TrimSpace(r.Header.Get("Origin"))
		if origin != "" {
			if isSameOrigin(origin, r.Host) {
				if r.Method == http.MethodOptions {
					w.WriteHeader(http.StatusNoContent)
					return
				}
				next.ServeHTTP(w, r)
				return
			}
			if acao, ok := allowedCORSOrigin(origin, allowedOrigins); ok {
				applyCORSHeaders(w, acao)
				if r.Method == http.MethodOptions {
					w.WriteHeader(http.StatusNoContent)
					return
				}
				next.ServeHTTP(w, r)
				return
			}
			writeJSON(w, http.StatusForbidden, map[string]string{"error": "Cross-origin request blocked"})
			return
		}
		if r.Method == http.MethodOptions {
			w.WriteHeader(http.StatusNoContent)
			return
		}
		next.ServeHTTP(w, r)
	})
}
