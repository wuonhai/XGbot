package server

import (
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestOriginGuardBlocksDNSRebindingAndCrossOriginAttacks(t *testing.T) {
	okHandler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})
	h := originGuardMiddleware(nil, okHandler)

	cases := []struct {
		name         string
		method       string
		host         string
		origin       string
		secFetchSite string
		secFetchDest string
		secFetchMode string
		wantStatus   int
	}{
		{"cli_no_browser_headers", "POST", "127.0.0.1:3000", "", "", "", "", http.StatusOK},
		{"same_origin_loopback", "POST", "127.0.0.1:3000", "http://127.0.0.1:3000", "same-origin", "", "", http.StatusOK},
		{"loopback_alias_same_port", "POST", "127.0.0.1:3000", "http://localhost:3000", "same-site", "", "", http.StatusOK},
		{"loopback_different_port_blocked", "POST", "127.0.0.1:3000", "http://localhost:9999", "same-site", "", "", http.StatusForbidden},
		{"cross_origin_attacker_blocked", "POST", "127.0.0.1:3000", "https://evil.example.com", "cross-site", "", "", http.StatusForbidden},
		{"dns_rebinding_host_blocked", "GET", "attacker.example.com:3000", "", "", "", "", http.StatusForbidden},
		{"cross_site_post_without_origin_blocked", "POST", "127.0.0.1:3000", "", "cross-site", "empty", "no-cors", http.StatusForbidden},
		{"cross_site_top_level_navigate_allowed", "GET", "127.0.0.1:3000", "", "cross-site", "document", "navigate", http.StatusOK},
		{"cross_site_fetch_get_blocked", "GET", "127.0.0.1:3000", "", "cross-site", "empty", "cors", http.StatusForbidden},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(tc.method, "http://"+tc.host+"/health", nil)
			req.Host = tc.host
			if tc.origin != "" {
				req.Header.Set("Origin", tc.origin)
			}
			if tc.secFetchSite != "" {
				req.Header.Set("Sec-Fetch-Site", tc.secFetchSite)
			}
			if tc.secFetchDest != "" {
				req.Header.Set("Sec-Fetch-Dest", tc.secFetchDest)
			}
			if tc.secFetchMode != "" {
				req.Header.Set("Sec-Fetch-Mode", tc.secFetchMode)
			}
			rec := httptest.NewRecorder()
			h.ServeHTTP(rec, req)
			if rec.Code != tc.wantStatus {
				t.Fatalf("%s: got status %d want %d (body=%s)", tc.name, rec.Code, tc.wantStatus, rec.Body.String())
			}
		})
	}
}
