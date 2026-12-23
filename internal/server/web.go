package server

import (
	"fmt"
	"io/fs"
	"net/http"
	"strings"

	"github.com/wuonhai/XGbot/web"
)

const webCSP = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"

type staticAsset struct {
	route string
	file  string
	mime  string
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
	{route: "/ui/ui/parser.mjs", file: "ui/parser.mjs", mime: "text/javascript"},
	{route: "/ui/ui/eval.mjs", file: "ui/eval.mjs", mime: "text/javascript"},
	{route: "/ui/ui/state.mjs", file: "ui/state.mjs", mime: "text/javascript"},
	{route: "/ui/ui/actions.mjs", file: "ui/actions.mjs", mime: "text/javascript"},
	{route: "/ui/ui/registry.mjs", file: "ui/registry.mjs", mime: "text/javascript"},
	{route: "/ui/ui/renderer.mjs", file: "ui/renderer.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/layout.mjs", file: "ui/components/layout.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/display.mjs", file: "ui/components/display.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/data.mjs", file: "ui/components/data.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/inputs.mjs", file: "ui/components/inputs.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/organize.mjs", file: "ui/components/organize.mjs", mime: "text/javascript"},
	{route: "/ui/ui/components/actions.mjs", file: "ui/components/actions.mjs", mime: "text/javascript"},
	{route: "/ui/vendor/siu.mjs", file: "vendor/siu.mjs", mime: "text/javascript"},
	{route: "/ui/vendor/siu.css", file: "vendor/siu.css", mime: "text/css"},
}

func registerWebRoutes(mux *http.ServeMux) {
	for _, asset := range staticAssets {
		a := asset
		body, err := fs.ReadFile(web.FS, a.file)
		if err != nil {
			continue
		}
		pattern := "GET " + a.route
		if a.route == "/" {
			pattern = "GET /{$}"
		}
		mux.HandleFunc(pattern, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", fmt.Sprintf("%s; charset=utf-8", a.mime))
			w.Header().Set("Cache-Control", "no-cache")
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.Header().Set("Content-Security-Policy", webCSP)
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
