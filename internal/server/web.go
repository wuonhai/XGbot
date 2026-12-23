package server

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io/fs"
	"net/http"
	"strings"

	"github.com/wuonhai/XGbot/web"
)

const (
	webCSP              = "default-src 'self'; worker-src 'self'; child-src 'self'; frame-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
	openBlocksWorkerCSP = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'none'; img-src 'none'; style-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
	vendorCacheControl  = "public, max-age=86400"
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
	{route: "/ui/view.mjs", file: "view.mjs", mime: "text/javascript"},
	{route: "/ui/dom.mjs", file: "dom.mjs", mime: "text/javascript"},
	{route: "/ui/tools.mjs", file: "tools.mjs", mime: "text/javascript"},
	{route: "/ui/timeline.mjs", file: "timeline.mjs", mime: "text/javascript"},
	{route: "/ui/events.mjs", file: "events.mjs", mime: "text/javascript"},
	{route: "/ui/demo.mjs", file: "demo.mjs", mime: "text/javascript"},
	{route: "/ui/mark.svg", file: "mark.svg", mime: "image/svg+xml"},
	{route: "/ui/ui/state.mjs", file: "ui/state.mjs", mime: "text/javascript"},
	{route: "/ui/ui/openblocks_adapter.mjs", file: "ui/openblocks_adapter.mjs", mime: "text/javascript"},
	{route: "/ui/ui/openblocks_pool.mjs", file: "ui/openblocks_pool.mjs", mime: "text/javascript"},
	{route: "/ui/vendor/openblocks/web.mjs", file: "vendor/openblocks/web.mjs", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/core.mjs", file: "vendor/openblocks/core.mjs", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/worker.js", file: "vendor/openblocks/worker.js", mime: "text/javascript", csp: openBlocksWorkerCSP, cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-6GEGHZ2O.js", file: "vendor/openblocks/chunks/chunk-6GEGHZ2O.js", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-UBODB3G4.js", file: "vendor/openblocks/chunks/chunk-UBODB3G4.js", mime: "text/javascript", cacheControl: vendorCacheControl},
	{route: "/ui/vendor/openblocks/chunks/chunk-VC46IEJQ.js", file: "vendor/openblocks/chunks/chunk-VC46IEJQ.js", mime: "text/javascript", cacheControl: vendorCacheControl},
}

func registerWebRoutes(mux *http.ServeMux) {
	for _, asset := range staticAssets {
		a := asset
		body, err := fs.ReadFile(web.FS, a.file)
		if err != nil {
			continue
		}
		sum := sha256.Sum256(body)
		etag := fmt.Sprintf("\"%s\"", hex.EncodeToString(sum[:8]))
		csp := a.csp
		if csp == "" {
			csp = webCSP
		}
		cc := a.cacheControl
		if cc == "" {
			cc = "no-cache"
		}
		pattern := "GET " + a.route
		if a.route == "/" {
			pattern = "GET /{$}"
		}
		mux.HandleFunc(pattern, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("ETag", etag)
			w.Header().Set("Cache-Control", cc)
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.Header().Set("Content-Security-Policy", csp)
			if match := strings.TrimSpace(r.Header.Get("If-None-Match")); match != "" && (match == etag || match == "W/"+etag) {
				w.WriteHeader(http.StatusNotModified)
				return
			}
			w.Header().Set("Content-Type", fmt.Sprintf("%s; charset=utf-8", a.mime))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(body)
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
