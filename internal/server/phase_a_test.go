package server

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestProvidersMaskingAndEnvRefs(t *testing.T) {
	if got := MaskAPIKey("sk-1234567890abcdef"); got != "sk-••••cdef" {
		t.Fatalf("MaskAPIKey got %q, want sk-••••cdef", got)
	}
	if got := MaskAPIKey("short"); got != "••••" {
		t.Fatalf("MaskAPIKey short got %q, want ••••", got)
	}
	if name, ok := ExtractEnvRef("${DEEPSEEK_API_KEY}"); !ok || name != "DEEPSEEK_API_KEY" {
		t.Fatalf("ExtractEnvRef ${} failed: %q %v", name, ok)
	}
	if name, ok := ExtractEnvRef("$OPENAI_API_KEY"); !ok || name != "OPENAI_API_KEY" {
		t.Fatalf("ExtractEnvRef $ failed: %q %v", name, ok)
	}
	if _, ok := ExtractEnvRef("sk-plain-key"); ok {
		t.Fatalf("ExtractEnvRef should reject literal key")
	}
}

func TestProvidersCodexAndShorthandTOMLAndSecurityBoundary(t *testing.T) {
	codexTOML := `
model_provider = "relay"
thinking = "medium"

[model_providers.deepseek]
name = "DeepSeek 官方"
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://api.deepseek.com/anthropic"
model = "deepseek-flash"
env_key = "DEEPSEEK_API_KEY"

[model_providers.relay]
name = "备用中转"
provider = "openai"
api = "openai-completions"
base_url = "https://relay.example.com/v1"
model = "gpt-5"
api_key = "sk-secret-value-9988"

[model_providers.dollar_ref]
provider = "anthropic"
api = "anthropic-messages"
base_url = "https://api.anthropic.com"
model = "claude-sonnet"
api_key = "${MY_CUSTOM_ANTHROPIC_KEY}"
`
	parsed, err := ParseXgbotConfigTOML(codexTOML)
	if err != nil {
		t.Fatalf("ParseXgbotConfigTOML failed: %v", err)
	}
	if parsed.ModelProvider != "relay" {
		t.Fatalf("ModelProvider = %q, want relay", parsed.ModelProvider)
	}
	lvl, hasThinking, err := parsed.ParsedThinking()
	if err != nil || !hasThinking || lvl != ai.ThinkingMedium {
		t.Fatalf("ParsedThinking = (%q, %v, %v)", lvl, hasThinking, err)
	}

	relay := parsed.ModelProviders["relay"]
	mode, envKey, literal := relay.KeySpec()
	if mode != "literal" || envKey != "" || literal != "sk-secret-value-9988" {
		t.Fatalf("relay KeySpec = (%q, %q, %q)", mode, envKey, literal)
	}
	base := DefaultDeepSeekAnthropicModel()
	summary := relay.ToSummary("relay", base, true)
	rawJSON, _ := json.Marshal(summary)
	if strings.Contains(string(rawJSON), "sk-secret-value-9988") {
		t.Fatalf("ProviderSummary leaked plaintext API key: %s", string(rawJSON))
	}
	if summary.KeyPreview != "sk-••••9988" || !summary.KeyConfigured || summary.KeyMode != "literal" {
		t.Fatalf("unexpected relay summary: %+v", summary)
	}

	dollar := parsed.ModelProviders["dollar_ref"]
	mode, envKey, _ = dollar.KeySpec()
	if mode != "env" || envKey != "MY_CUSTOM_ANTHROPIC_KEY" {
		t.Fatalf("dollar_ref KeySpec = (%q, %q)", mode, envKey)
	}
	if val, ok := dollar.ResolveKeyWith("dollar_ref", func(k string) (string, bool) {
		if k == "MY_CUSTOM_ANTHROPIC_KEY" {
			return "from-env", true
		}
		return "", false
	}); !ok || val != "from-env" {
		t.Fatalf("dollar_ref ResolveKeyWith = (%q, %v)", val, ok)
	}

	// Shorthand active_provider + [providers.<id>] + explicit unset env_key must NOT fall back!
	t.Setenv("DEEPSEEK_API_KEY", "sk-process-env-should-not-leak")
	shorthandTOML := `
active_provider = "deepseek"

[providers.deepseek]
name = "DeepSeek 官方"
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://api.deepseek.com/anthropic"
model = "deepseek-flash"
env_key = "XGBOT_TEST_NONEXISTENT_KEY_XYZ_999"

[providers.relay]
name = "中转站"
provider = "openai"
api = "openai-completions"
base_url = "https://relay.example.com/v1"
model = "gpt-5-mini"
api_key = "sk-relay-99998888"
`
	shortParsed, err := ParseXgbotConfigTOML(shorthandTOML)
	if err != nil {
		t.Fatalf("shorthand parse failed: %v", err)
	}
	if shortParsed.ModelProvider != "deepseek" || len(shortParsed.ModelProviders) != 2 {
		t.Fatalf("unexpected shorthand parsed: %+v", shortParsed)
	}
	store := NewProviderStore("", shortParsed, base, "")
	if k, ok := store.ResolveAPIKey("deepseek", "https://api.deepseek.com/anthropic"); ok || k != "" {
		t.Fatalf("expected unset explicit env_key to NOT fall back to DEEPSEEK_API_KEY, got (%q, %v)", k, ok)
	}
	if k, ok := store.ResolveAPIKey("openai", "https://relay.example.com/v1"); !ok || k != "sk-relay-99998888" {
		t.Fatalf("expected relay literal key, got (%q, %v)", k, ok)
	}
}

func TestProviderStorePersistenceUpsertPreserveDeleteReload(t *testing.T) {
	dir := t.TempDir()
	cfgPath := filepath.Join(dir, ".xgbot", "config.toml")
	base := DefaultDeepSeekAnthropicModel()
	store := NewProviderStore(cfgPath, XgbotConfigFile{}, base, "sk-cli-startup")

	// Before runtime switch, startup CLI key takes precedence.
	if k, ok := store.ResolveAPIKey("deepseek", ""); !ok || k != "sk-cli-startup" {
		t.Fatalf("expected startup fallback key, got (%q, %v)", k, ok)
	}

	// Upsert new literal profile and set active.
	snap, err := store.Upsert("relay", UpsertProviderRequest{
		Name:      "Relay",
		Provider:  "openai",
		API:       ai.APIOpenAICompletions,
		BaseURL:   "https://relay.example.com/v1",
		Model:     "gpt-5",
		KeyMode:   "literal",
		APIKey:    "sk-first-secret-7744",
		SetActive: true,
	})
	if err != nil {
		t.Fatalf("Upsert failed: %v", err)
	}
	if snap.ActiveID != "relay" || snap.ActiveModel != "gpt-5" {
		t.Fatalf("unexpected snap after upsert: %+v", snap)
	}
	if k, ok := store.ResolveAPIKey("openai", "https://relay.example.com/v1"); !ok || k != "sk-first-secret-7744" {
		t.Fatalf("ResolveAPIKey after upsert = (%q, %v)", k, ok)
	}

	// Edit with blank literal APIKey preserves existing key!
	snap, err = store.Upsert("relay", UpsertProviderRequest{
		Name:      "Relay Updated",
		Provider:  "openai",
		API:       ai.APIOpenAICompletions,
		BaseURL:   "https://relay.example.com/v1",
		Model:     "gpt-5-turbo",
		KeyMode:   "literal",
		APIKey:    "",
		SetActive: true,
	})
	if err != nil {
		t.Fatalf("Upsert blank literal preserve failed: %v", err)
	}
	if snap.ActiveModel != "gpt-5-turbo" {
		t.Fatalf("expected updated model gpt-5-turbo, got %q", snap.ActiveModel)
	}
	if k, ok := store.ResolveAPIKey("openai", "https://relay.example.com/v1"); !ok || k != "sk-first-secret-7744" {
		t.Fatalf("expected preserved literal key, got (%q, %v)", k, ok)
	}

	// Manual edit on disk + Reload picks up changes immediately.
	manualTOML := `
model_provider = "manual"
[model_providers.manual]
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://api.deepseek.com/anthropic"
model = "deepseek-flash"
api_key = "sk-reloaded-11223344"
`
	if err := os.WriteFile(cfgPath, []byte(manualTOML), 0o600); err != nil {
		t.Fatalf("write manual config: %v", err)
	}
	snap, err = store.Reload()
	if err != nil {
		t.Fatalf("Reload failed: %v", err)
	}
	if snap.ActiveID != "manual" {
		t.Fatalf("expected ActiveID manual after reload, got %q", snap.ActiveID)
	}
	if k, ok := store.ResolveAPIKey("deepseek", "https://api.deepseek.com/anthropic"); !ok || k != "sk-reloaded-11223344" {
		t.Fatalf("expected reloaded key, got (%q, %v)", k, ok)
	}

	// Delete removes profile.
	snap, err = store.Delete("manual")
	if err != nil {
		t.Fatalf("Delete failed: %v", err)
	}
	if len(snap.Providers) != 0 || snap.ActiveID != "" {
		t.Fatalf("expected empty providers after delete, got %+v", snap)
	}
}

func TestUIPromptExamplesValidCards(t *testing.T) {
	if !strings.Contains(IntelligentUIGuidance, "[OpenBlocks v1]") {
		t.Fatal("expected [OpenBlocks v1] marker in IntelligentUIGuidance")
	}
	fenceCount := strings.Count(IntelligentUIGuidance, "```openblocks")
	markerCount := strings.Count(IntelligentUIGuidance, "// @openblocks")
	if fenceCount < 2 || markerCount < 2 {
		t.Fatalf("expected at least 2 concrete ```openblocks examples with // @openblocks, got fences=%d markers=%d", fenceCount, markerCount)
	}
	if !strings.Contains(IntelligentUIGuidance, "useValue(") || !strings.Contains(IntelligentUIGuidance, "<Chart ") {
		t.Fatal("expected linked useValue() and <Chart> examples in IntelligentUIGuidance")
	}
	p1 := AppendIntelligentUIGuidance("Base prompt")
	p2 := AppendIntelligentUIGuidance(p1)
	if p1 != p2 {
		t.Fatal("AppendIntelligentUIGuidance should be idempotent")
	}
	if AppendIntelligentUIGuidance("Custom [OpenBlocks v1] prompt") != "Custom [OpenBlocks v1] prompt" {
		t.Fatal("AppendIntelligentUIGuidance should respect existing [OpenBlocks v1] marker")
	}
}

func TestUIStateCASNullVsAbsentAndCorruptBackup(t *testing.T) {
	if err := ValidateScopeKey("1:1:1:report-plan"); err != nil {
		t.Fatalf("valid scopeKey failed: %v", err)
	}
	for _, bad := range []string{"", "1:1:plan", "a:1:1:plan", "1:1:1:../etc", "1:1:1:__proto__"} {
		if err := ValidateScopeKey(bad); err == nil {
			t.Fatalf("expected ValidateScopeKey(%q) to fail", bad)
		}
	}

	dir := t.TempDir()
	sessFile := filepath.Join(dir, "s1.jsonl")
	store, err := OpenUIStateStore(sessFile)
	if err != nil {
		t.Fatalf("OpenUIStateStore: %v", err)
	}

	// Reject prototype pollution keys.
	badReq, err := ParseUpdateUIStateRequest([]byte(`{"scopeKey":"1:1:1:card","state":{"__proto__":1}}`))
	if err != nil {
		t.Fatalf("parse badReq: %v", err)
	}
	if _, err := store.Update(badReq); err == nil {
		t.Fatal("expected prototype key rejection")
	}

	// Initial CAS insert: expected {} (field absent), state {"a": null} -> stores null!
	req1, err := ParseUpdateUIStateRequest([]byte(`{"scopeKey":"1:1:1:card","expected":{},"state":{"a":null,"b":10}}`))
	if err != nil {
		t.Fatalf("parse req1: %v", err)
	}
	snap, err := store.Update(req1)
	if err != nil {
		t.Fatalf("Update req1: %v", err)
	}
	if _, exists := snap["1:1:1:card"]["a"]; !exists || snap["1:1:1:card"]["a"] != nil {
		t.Fatalf("expected 'a' to be present with null, got %#v", snap["1:1:1:card"])
	}

	// CAS distinguishing null vs absent: expecting {} for 'a' when 'a' is null MUST conflict (409)!
	reqConflict, _ := ParseUpdateUIStateRequest([]byte(`{"scopeKey":"1:1:1:card","expected":{},"state":{"a":1}}`))
	_, err = store.Update(reqConflict)
	if err == nil {
		t.Fatal("expected 409 conflict when 'a' is null but expected absent")
	}
	var se *ServerError
	if !strings.Contains(err.Error(), "changed") {
		t.Fatalf("unexpected conflict error: %v", err)
	}
	_ = se

	// CAS with expected {"a": null} succeeds and merges cleanly without touching 'b'.
	req2, _ := ParseUpdateUIStateRequest([]byte(`{"scopeKey":"1:1:1:card","expected":{"a":null},"state":{"a":42}}`))
	snap, err = store.Update(req2)
	if err != nil {
		t.Fatalf("Update req2 failed: %v", err)
	}
	if snap["1:1:1:card"]["a"] != json.Number("42") || snap["1:1:1:card"]["b"] != json.Number("10") {
		t.Fatalf("unexpected merged state: %#v", snap["1:1:1:card"])
	}

	// Corrupt file opens as error; UnavailableUIStateStore preserves it until ResetUnavailable backs it up to .bak.
	uiPath := UIStatePath(sessFile)
	if err := os.WriteFile(uiPath, []byte("{corrupt"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := OpenUIStateStore(sessFile); err == nil {
		t.Fatal("expected corrupt .ui.json open to fail")
	}
	broken := UnavailableUIStateStore(sessFile)
	if !broken.IsUnavailable() {
		t.Fatal("expected unavailable")
	}
	if err := broken.ResetUnavailable(); err != nil {
		t.Fatalf("ResetUnavailable: %v", err)
	}
	if broken.IsUnavailable() {
		t.Fatal("expected available after reset")
	}
	matches, _ := filepath.Glob(filepath.Join(dir, "s1.ui.*.bak"))
	if len(matches) != 1 {
		t.Fatalf("expected 1 .bak backup file, got %v", matches)
	}
}

func TestAuditLedgerHashChainAndTamperDetection(t *testing.T) {
	dir := t.TempDir()
	ledger := NewAuditLedger(filepath.Join(dir, "audit_ledger.jsonl"))
	rep := ledger.VerifyChain()
	if !rep.Valid || rep.EntriesChecked != 0 || rep.HeadHash != AuditGenesisHash {
		t.Fatalf("empty ledger verify failed: %+v", rep)
	}

	e1, err := ledger.Record("s1", "tool_approval", "bash", "approved", "ok", "user")
	if err != nil {
		t.Fatalf("Record 1: %v", err)
	}
	e2, err := ledger.Record("s2", "tool_approval", "write", "denied", "nope", "user")
	if err != nil {
		t.Fatalf("Record 2: %v", err)
	}
	if e1.PrevHash != AuditGenesisHash || e2.PrevHash != e1.EntryHash {
		t.Fatalf("broken hash link: e1=%+v e2=%+v", e1, e2)
	}
	rep = ledger.VerifyChain()
	if !rep.Valid || rep.EntriesChecked != 2 || rep.HeadHash != e2.EntryHash {
		t.Fatalf("valid chain verify failed: %+v", rep)
	}
	if got := ledger.List("s1", 10); len(got) != 1 || got[0].Seq != 1 {
		t.Fatalf("List filtered failed: %+v", got)
	}

	// Tamper with seq 2 on disk and verify detection.
	raw, _ := os.ReadFile(ledger.Path())
	tampered := strings.Replace(string(raw), `"denied"`, `"approved"`, 1)
	_ = os.WriteFile(ledger.Path(), []byte(tampered), 0o600)
	rep = ledger.VerifyChain()
	if rep.Valid || rep.FirstCorruptedSeq == nil || *rep.FirstCorruptedSeq != 2 {
		t.Fatalf("expected tamper detection at seq 2, got %+v", rep)
	}
}

func TestMemoryStoreLearnEditRevisionCASAndForgetting(t *testing.T) {
	cwd := t.TempDir()
	sessDir := filepath.Join(cwd, ".xgbot", "sessions")
	store, err := OpenMemoryStore(cwd, sessDir)
	if err != nil {
		t.Fatalf("OpenMemoryStore: %v", err)
	}
	defer store.Close()

	// Extraction & automatic commit.
	plan, ok := store.Plan("我叫张三")
	if !ok || plan.Key != "name" || plan.Value == nil || *plan.Value != "张三" || !plan.Automatic {
		t.Fatalf("unexpected plan: %+v %v", plan, ok)
	}
	outcome, err := store.Commit("sess-1", 1, plan)
	if err != nil || outcome != "stored" {
		t.Fatalf("Commit: (%q, %v)", outcome, err)
	}

	// Idempotent replay on same (session, turn).
	outcome2, err := store.Commit("sess-1", 1, plan)
	if err != nil || outcome2 != "stored" {
		t.Fatalf("idempotent Commit: (%q, %v)", outcome2, err)
	}

	// Search & revision CAS edit.
	found := store.Search("name", 10)
	if len(found) != 1 || found[0].Value != "张三" || found[0].Revision != 1 {
		t.Fatalf("Search unexpected: %+v", found)
	}
	newVal := "李四"
	if _, err := store.Edit("name", 99, &newVal); err == nil {
		t.Fatal("expected 409 conflict on stale revision")
	}
	updated, err := store.Edit("name", 1, &newVal)
	if err != nil || updated == nil || updated.Value != "李四" || updated.Revision != 2 {
		t.Fatalf("Edit failed: %+v %v", updated, err)
	}

	// Sensitive secret rejected.
	secret := "sk-1234567890"
	if _, err := store.Edit("name", 2, &secret); err == nil {
		t.Fatal("expected sensitive memory rejection")
	}

	// Plan.Revised cancellation & forgetting.
	plan2, ok := store.Plan("请记住 语言: 中文")
	if !ok {
		t.Fatal("expected explicit remember plan")
	}
	cancelled, ok := plan2.Revised("不要保存")
	if !ok || !cancelled.Cancelled {
		t.Fatalf("expected cancelled revision: %+v %v", cancelled, ok)
	}

	// Delete via Edit with nil value.
	deleted, err := store.Edit("name", 2, nil)
	if err != nil || deleted != nil {
		t.Fatalf("Edit delete failed: %+v %v", deleted, err)
	}
	if len(store.Search("name", 10)) != 0 {
		t.Fatal("expected memory to be deleted")
	}
}

func TestBudgetGrantAndLoopGuard(t *testing.T) {
	u64 := func(v uint64) *uint64 { return &v }
	ctrl := BudgetControl{
		Budget: RunBudget{MaxSteps: u64(2), DeadlineMs: u64(1000)},
		Usage:  RunUsage{Steps: 2},
		Pause:  &PauseInfo{Reason: PauseMaxSteps},
	}
	// Resume without raising maxSteps fails with conflict.
	if _, err := ctrl.GrantAt(nil, 500); err == nil {
		t.Fatal("expected conflict when exhausted ceiling not raised")
	}
	// Raising maxSteps to 4 succeeds.
	next, err := ctrl.GrantAt(&RunBudget{MaxSteps: u64(4)}, 500)
	if err != nil || next == nil || *next.MaxSteps != 4 {
		t.Fatalf("GrantAt raise failed: %+v %v", next, err)
	}
	// Trying to raise an unset ceiling fails.
	if _, err := ctrl.GrantAt(&RunBudget{MaxToolCalls: u64(5)}, 500); err == nil {
		t.Fatal("expected conflict raising non-finite ceiling")
	}

	// LoopGuard repeat / error / poll / alternating / batch detection.
	var g LoopGuard
	res := ai.Message{Role: "toolResult", Content: []ai.ContentBlock{ai.TextBlock("same")}}
	for i := 0; i < 2; i++ {
		if rep := g.Observe("read", map[string]any{"path": "a.txt"}, res, LoopGuardVersion); rep != nil {
			t.Fatalf("unexpected early report at i=%d: %+v", i, rep)
		}
	}
	rep := g.Observe("read", map[string]any{"path": "a.txt"}, res, LoopGuardVersion)
	if rep == nil || rep.Kind != LoopPatternRepeat || rep.Count != 3 {
		t.Fatalf("expected repeat report at 3, got %+v", rep)
	}

	// Alternating A/B/A/B detection.
	g.Reset()
	rA := ai.Message{Role: "toolResult", Content: []ai.ContentBlock{ai.TextBlock("resA")}}
	rB := ai.Message{Role: "toolResult", Content: []ai.ContentBlock{ai.TextBlock("resB")}}
	g.Observe("read", map[string]any{"p": "a"}, rA, LoopGuardVersion)
	g.Observe("read", map[string]any{"p": "b"}, rB, LoopGuardVersion)
	g.Observe("read", map[string]any{"p": "a"}, rA, LoopGuardVersion)
	altRep := g.Observe("read", map[string]any{"p": "b"}, rB, LoopGuardVersion)
	if altRep == nil || altRep.Kind != LoopPatternAlternating || altRep.Period != 2 {
		t.Fatalf("expected alternating report, got %+v", altRep)
	}
}

func TestOpenBlocksStaticAssetsAndCSP(t *testing.T) {
	mux := http.NewServeMux()
	registerWebRoutes(mux)

	for _, route := range []string{
		"/",
		"/ui/ui/openblocks_adapter.mjs",
		"/ui/vendor/openblocks/web.mjs",
		"/ui/vendor/openblocks/core.mjs",
		"/ui/vendor/openblocks/worker.js",
		"/ui/vendor/openblocks/chunks/chunk-6GEGHZ2O.js",
		"/ui/vendor/openblocks/chunks/chunk-UBODB3G4.js",
		"/ui/vendor/openblocks/chunks/chunk-VC46IEJQ.js",
	} {
		rec := httptest.NewRecorder()
		mux.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, route, nil))
		if rec.Code != http.StatusOK || rec.Body.Len() == 0 {
			t.Fatalf("expected 200 non-empty body for %s, got code=%d len=%d", route, rec.Code, rec.Body.Len())
		}
		csp := rec.Header().Get("Content-Security-Policy")
		if route == "/ui/vendor/openblocks/worker.js" {
			if !strings.Contains(csp, "'wasm-unsafe-eval'") || !strings.Contains(csp, "connect-src 'none'") {
				t.Fatalf("worker CSP should isolate wasm-unsafe-eval and block network, got: %s", csp)
			}
		} else {
			if strings.Contains(csp, "wasm-unsafe-eval") {
				t.Fatalf("non-worker route %s must not expose wasm-unsafe-eval: %s", route, csp)
			}
		}
	}
}

func TestOpenBlocksAssetCachingAndETag(t *testing.T) {
	mux := http.NewServeMux()
	registerWebRoutes(mux)

	rec := httptest.NewRecorder()
	mux.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", rec.Code)
	}
	etag := rec.Header().Get("ETag")
	cc := rec.Header().Get("Cache-Control")
	if etag == "" || !strings.Contains(cc, "max-age=") {
		t.Fatalf("expected ETag and max-age Cache-Control for worker.js, got ETag=%q Cache-Control=%q", etag, cc)
	}

	// Conditional GET with matching If-None-Match must return 304 with empty body.
	req304 := httptest.NewRequest(http.MethodGet, "/ui/vendor/openblocks/worker.js", nil)
	req304.Header.Set("If-None-Match", etag)
	rec304 := httptest.NewRecorder()
	mux.ServeHTTP(rec304, req304)
	if rec304.Code != http.StatusNotModified || rec304.Body.Len() != 0 {
		t.Fatalf("expected 304 empty body, got code=%d len=%d", rec304.Code, rec304.Body.Len())
	}
}
