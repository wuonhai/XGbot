package tools

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
)

func TestWebToolsConfigDefaultsAndIsReady(t *testing.T) {
	t.Setenv("DEEPSEEK_API_KEY", "")
	cfg := DefaultWebToolsConfig()
	if cfg.BaseURL != DeepSeekWebToolsBaseURL ||
		cfg.MaxResults != 10 ||
		cfg.MaxQueries != 10 ||
		cfg.SummaryMaxChars != 800 ||
		cfg.RequestsPerSecond != 5 ||
		cfg.TimeoutMs != 30000 ||
		cfg.FetchMaxChars != 200000 {
		t.Fatalf("unexpected default WebToolsConfig: %+v", cfg)
	}
	if cfg.IsReady() {
		t.Fatalf("expected IsReady=false without API key")
	}
	cfg.APIKey = "sk-test-123"
	if !cfg.IsReady() {
		t.Fatalf("expected IsReady=true with explicit API key")
	}
}

func TestValidateFetchURLSSRFGuard(t *testing.T) {
	blocked := []string{
		"http://127.0.0.1/secret",
		"http://127.0.1.1:8080/",
		"http://10.0.0.1/internal",
		"http://172.16.5.4/admin",
		"http://192.168.1.1/router",
		"http://169.254.169.254/latest/meta-data/",
		"http://100.64.0.1/cgnat",
		"http://0.0.0.0/",
		"http://[::1]/",
		"http://[fe80::1]/",
		"http://[fc00::1]/",
		"http://[::ffff:127.0.0.1]/",
		"http://localhost:3000/",
		"http://api.localhost/",
		"http://printer.local/",
		"file:///etc/passwd",
		"ftp://example.com/a",
	}
	for _, u := range blocked {
		if _, err := ValidateFetchURL(u, false); err == nil {
			t.Errorf("expected SSRF guard to block %q", u)
		}
	}

	allowed := []string{
		"https://example.com/docs",
		"http://93.184.216.34/page",
	}
	for _, u := range allowed {
		if _, err := ValidateFetchURL(u, false); err != nil {
			t.Errorf("expected SSRF guard to allow %q, got: %v", u, err)
		}
	}

	// Private URLs allowed when AllowPrivateURLs=true
	if _, err := ValidateFetchURL("http://127.0.0.1:8080/test", true); err != nil {
		t.Errorf("expected AllowPrivateURLs=true to permit loopback, got: %v", err)
	}
}

func TestWebSearchMultiQueryRoundRobinDedupAndQPS(t *testing.T) {
	var callCount atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/search" {
			http.NotFound(w, r)
			return
		}
		if r.Header.Get("Authorization") != "Bearer sk-test" {
			http.Error(w, `{"error":"unauthorized"}`, http.StatusUnauthorized)
			return
		}
		callCount.Add(1)
		var body struct {
			Query string `json:"query"`
		}
		_ = json.NewDecoder(r.Body).Decode(&body)
		w.Header().Set("Content-Type", "application/json")
		switch body.Query {
		case "q1":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"results": []map[string]any{
					{"url": "https://a.example/1", "title": "A1", "summary": "first   from   q1", "date": "2026-01-01"},
					{"url": "https://shared.example/x", "title": "Shared", "summary": "dup url"},
				},
			})
		case "q2":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"results": []map[string]any{
					{"url": "https://b.example/1", "title": "B1", "summary": strings.Repeat("word ", 50)},
					{"url": "https://shared.example/x", "title": "Shared Dup", "summary": "should dedup"},
					{"url": "https://b.example/2", "title": "B2", "snippet": "snippet only"},
				},
			})
		default:
			_ = json.NewEncoder(w).Encode(map[string]any{"results": []any{}})
		}
	}))
	defer srv.Close()

	cfg := DefaultWebToolsConfig()
	cfg.BaseURL = srv.URL
	cfg.APIKey = "sk-test"
	cfg.SummaryMaxChars = 40
	cfg.RequestsPerSecond = 2

	ws := CreateWebSearchTool(cfg)
	if ws.ExecutionMode() != agent.ToolExecParallel {
		t.Fatalf("web_search must be parallel")
	}

	res, err := ws.Execute(context.Background(), "ws1", map[string]any{
		"queries":     []any{"q1", "q2", "q1"}, // duplicate query should be deduped
		"max_results": 3,
	}, nil)
	if err != nil {
		t.Fatalf("web_search failed: %v", err)
	}
	if callCount.Load() != 2 {
		t.Fatalf("expected 2 API calls after query dedup, got %d", callCount.Load())
	}

	text := res.Content[0].Text
	if !strings.Contains(text, ExternalWebContentNotice) {
		t.Fatalf("missing ExternalWebContentNotice in output: %q", text)
	}

	details := res.Details.(map[string]any)
	sources := details["sources"].(WebSearchSources)
	cp := copiedDetails(t, res.Details).(map[string]any)
	cp["sources"].(WebSearchSources)[0].Title = "changed"
	if len(sources) != 3 {
		t.Fatalf("expected 3 merged sources, got %d: %+v", len(sources), sources)
	}
	// Round-robin order: rank0(q1)=A1, rank0(q2)=B1, rank1(q1)=Shared (rank1(q2) deduped, rank2(q2) truncated)
	if sources[0].URL != "https://a.example/1" || sources[1].URL != "https://b.example/1" || sources[2].URL != "https://shared.example/x" {
		t.Fatalf("unexpected round-robin order: %+v", sources)
	}
	if len([]rune(sources[1].Summary)) > 40 || !strings.HasSuffix(sources[1].Summary, summaryEllipsis) {
		t.Fatalf("summary not bounded to 40 chars: %q", sources[1].Summary)
	}
	if details["truncated"] != true {
		t.Fatalf("expected truncated=true when dropping B2")
	}

	// Verify QPS sliding window enforces pacing when exceeding limit
	limiter := newSlidingWindowRateLimiter(2)
	start := time.Now()
	for i := 0; i < 3; i++ {
		if err := limiter.acquire(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	if elapsed := time.Since(start); elapsed < 900*time.Millisecond {
		t.Fatalf("QPS limiter did not wait for window: elapsed=%v", elapsed)
	}
}

func TestWebFetchDeepSeekAPIAndDirectHTMLAndRedirectSSRF(t *testing.T) {
	// 1. DeepSeek Fetch API mode
	apiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/fetch" {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"title":   "Example Doc",
			"content": strings.Repeat("A", 120),
		})
	}))
	defer apiSrv.Close()

	apiCfg := DefaultWebToolsConfig()
	apiCfg.BaseURL = apiSrv.URL
	apiCfg.APIKey = "sk-test"
	apiCfg.FetchMaxChars = 50
	wfAPI := CreateWebFetchTool(apiCfg)
	if wfAPI.ExecutionMode() != agent.ToolExecParallel {
		t.Fatalf("web_fetch must be parallel")
	}

	res, err := wfAPI.Execute(context.Background(), "wf1", map[string]any{
		"url": "https://example.com/article",
	}, nil)
	if err != nil {
		t.Fatalf("web_fetch API failed: %v", err)
	}
	if !strings.Contains(res.Content[0].Text, ExternalWebContentNotice) ||
		!strings.Contains(res.Content[0].Text, "Content truncated") {
		t.Fatalf("unexpected web_fetch API output: %q", res.Content[0].Text)
	}
	if _, err := wfAPI.Execute(context.Background(), "wf-ssrf", map[string]any{
		"url": "http://127.0.0.1/admin",
	}, nil); err == nil || !strings.Contains(err.Error(), "SSRF") {
		t.Fatalf("expected SSRF error, got: %v", err)
	}

	// 2. Direct HTTP fetch mode: HTML -> readable Markdown + truncation
	htmlSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_, _ = w.Write([]byte(`<!doctype html><html><head><title>Hello &amp; World</title><script>alert(1)</script></head><body><h1>Heading One</h1><p>Visit <a href="https://go.dev">Go</a></p><ul><li>Item A</li><li>Item B</li></ul></body></html>`))
	}))
	defer htmlSrv.Close()

	directCfg := DefaultWebToolsConfig()
	directCfg.DirectFetch = true
	directCfg.AllowPrivateURLs = true
	directCfg.FetchMaxChars = 1000
	wfDirect := CreateWebFetchTool(directCfg)

	dres, err := wfDirect.Execute(context.Background(), "wf2", map[string]any{
		"url": htmlSrv.URL,
	}, nil)
	if err != nil {
		t.Fatalf("direct HTML web_fetch failed: %v", err)
	}
	dtext := dres.Content[0].Text
	if strings.Contains(dtext, "alert(1)") {
		t.Fatalf("script tag should be stripped: %q", dtext)
	}
	if !strings.Contains(dtext, "# Heading One") || !strings.Contains(dtext, "[Go](https://go.dev)") || !strings.Contains(dtext, "- Item A") {
		t.Fatalf("HTML->Markdown conversion missing expected elements: %q", dtext)
	}
	ddetails := dres.Details.(map[string]any)
	if ddetails["title"] != "Hello & World" {
		t.Fatalf("expected unescaped title, got: %+v", ddetails["title"])
	}

	// 3. Direct fetch CheckRedirect blocks redirects to private/loopback/link-local IPs
	safeClient := buildDirectFetchClient(5000, false)
	for _, target := range []string{"http://127.0.0.1/secret", "http://169.254.169.254/meta", "http://localhost/admin"} {
		u, _ := url.Parse(target)
		err := safeClient.CheckRedirect(&http.Request{URL: u}, []*http.Request{{}})
		if err == nil || !strings.Contains(err.Error(), "SSRF") {
			t.Errorf("CheckRedirect failed to block redirect to %q: %v", target, err)
		}
	}
}
