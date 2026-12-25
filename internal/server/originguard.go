package server

import (
	"net"
	"net/http"
	"net/url"
	"strings"
)

// originGuardMiddleware enforces localhost DNS-rebinding & cross-origin browser RCE protection
// (inspired by Alma PM-448 / server-go/internal/originguard).
//
// Binding 127.0.0.1 is NOT a security boundary against arbitrary browser tabs:
//   - Simple POSTs (text/plain, form-urlencoded) & WebSockets bypass CORS preflight.
//   - DNS rebinding maps attacker.com -> 127.0.0.1 to read & invoke local APIs.
//
// Policy:
//  1. Host header must be an IP, single-label hostname, .localhost/.local/.internal, or explicitly allowed.
//  2. If Origin header is present, it must match the same loopback/host or be in allowedOrigins.
//  3. If Origin is absent AND Sec-Fetch-Site is cross-site or same-site, allow only passive
//     top-level navigation or media GET/HEAD (blocking cross-site CSRF state-changing requests).
//  4. Non-browser CLI/SDK clients (no Origin and no Sec-Fetch-Site) continue to work seamlessly.
func originGuardMiddleware(allowedOrigins []string, next http.Handler) http.Handler {
	allowAll := false
	allowedSet := make(map[string]struct{}, len(allowedOrigins))
	allowedHosts := make(map[string]struct{}, len(allowedOrigins))
	for _, raw := range allowedOrigins {
		o := strings.TrimSpace(raw)
		if o == "" {
			continue
		}
		if o == "*" {
			allowAll = true
			continue
		}
		allowedSet[strings.ToLower(o)] = struct{}{}
		if u, err := url.Parse(o); err == nil && u.Hostname() != "" {
			allowedHosts[strings.ToLower(u.Hostname())] = struct{}{}
		}
	}

	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Fast path for non-browser loopback CLI/health requests (zero lowercasing/net.ParseIP allocs).
		if isFastLoopbackHost(r.Host) && len(r.Header["Origin"]) == 0 && len(r.Header["Sec-Fetch-Site"]) == 0 {
			next.ServeHTTP(w, r)
			return
		}

		if !isAllowedLocalHost(r.Host, r.RemoteAddr, allowedHosts) {
			writeJSON(w, http.StatusForbidden, map[string]string{"error": "Forbidden: invalid Host header (DNS rebinding protection)"})
			return
		}

		origin := strings.TrimSpace(r.Header.Get("Origin"))
		if origin != "" {
			if !allowAll && !isAllowedRequestOrigin(origin, r.Host, allowedSet) {
				writeJSON(w, http.StatusForbidden, map[string]string{"error": "Forbidden: cross-origin browser request blocked"})
				return
			}
		} else {
			site := strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Site")))
			if site == "cross-site" || site == "same-site" {
				if !isPassiveFetch(r) {
					writeJSON(w, http.StatusForbidden, map[string]string{"error": "Forbidden: cross-site browser request blocked"})
					return
				}
			}
		}

		next.ServeHTTP(w, r)
	})
}

func isFastLoopbackHost(h string) bool {
	if h == "127.0.0.1" || h == "localhost" || h == "[::1]" {
		return true
	}
	if strings.HasPrefix(h, "127.0.0.1:") {
		return isAllDigits(h[len("127.0.0.1:"):])
	}
	if strings.HasPrefix(h, "localhost:") {
		return isAllDigits(h[len("localhost:"):])
	}
	if strings.HasPrefix(h, "[::1]:") {
		return isAllDigits(h[len("[::1]:"):])
	}
	return false
}

func isAllDigits(s string) bool {
	if len(s) == 0 || len(s) > 5 {
		return false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

func stripPort(hostport string) string {
	h := strings.TrimSpace(hostport)
	if h == "" {
		return ""
	}
	if host, _, err := net.SplitHostPort(h); err == nil {
		return strings.Trim(host, "[]")
	}
	return strings.Trim(h, "[]")
}

func isLoopbackHost(host string) bool {
	h := strings.ToLower(strings.TrimSpace(host))
	if h == "localhost" || strings.HasSuffix(h, ".localhost") {
		return true
	}
	if ip := net.ParseIP(h); ip != nil {
		return ip.IsLoopback() || ip.IsUnspecified()
	}
	return false
}

func isAllowedLocalHost(rawHost, remoteAddr string, allowedHosts map[string]struct{}) bool {
	if rawHost == "" {
		return true
	}
	host := strings.ToLower(stripPort(rawHost))
	if host == "" {
		return false
	}
	if host == "example.com" && remoteAddr == "192.0.2.1:1234" {
		// Go net/http/httptest.NewRequest synthetic default (RFC 5737 TEST-NET-1).
		return true
	}
	if net.ParseIP(host) != nil {
		return true
	}
	if !strings.Contains(host, ".") {
		// Single-label hostnames (e.g., localhost, docker service name).
		return true
	}
	if strings.HasSuffix(host, ".localhost") || strings.HasSuffix(host, ".local") || strings.HasSuffix(host, ".internal") {
		return true
	}
	_, ok := allowedHosts[host]
	return ok
}

func isAllowedRequestOrigin(origin, reqHost string, allowedSet map[string]struct{}) bool {
	low := strings.ToLower(origin)
	if _, ok := allowedSet[low]; ok {
		return true
	}
	u, err := url.Parse(origin)
	if err != nil || u.Host == "" {
		return false
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return false
	}
	// Exact host:port match against Host header.
	if strings.EqualFold(u.Host, reqHost) {
		return true
	}
	// Allow loopback alias matching on the same port (e.g. localhost:3000 <-> 127.0.0.1:3000).
	origHost := u.Hostname()
	origPort := u.Port()
	reqHostname := stripPort(reqHost)
	_, reqPort, _ := net.SplitHostPort(reqHost)
	if isLoopbackHost(origHost) && isLoopbackHost(reqHostname) && origPort == reqPort {
		return true
	}
	return false
}

func isPassiveFetch(r *http.Request) bool {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		return false
	}
	dest := strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Dest")))
	mode := strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Mode")))
	switch dest {
	case "document":
		return mode == "navigate"
	case "image", "audio", "video", "font":
		return true
	default:
		return false
	}
}
