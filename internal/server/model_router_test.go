package server

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

func TestModelRouterSingleModelStrictFallbackAndCapabilityClamp(t *testing.T) {
	cwd := t.TempDir()
	cfg := DefaultServerConfig()
	cfg.Cwd = cwd
	cfg.SessionsDir = filepath.Join(cwd, ".xgbot", "sessions")
	cfg.MemoryEnabled = false
	cfg.DefaultModel = ai.Model{
		ID:        "claude-sonnet-4",
		Name:      "claude-sonnet-4",
		Provider:  "anthropic",
		API:       ai.APIAnthropicMessages,
		BaseURL:   "https://api.anthropic.com",
		Reasoning: true,
	}
	cfg.DefaultThinkingLevel = ai.ThinkingMedium

	app, err := NewAppState(cfg)
	if err != nil {
		t.Fatalf("NewAppState: %v", err)
	}
	defer app.Close()

	// Without fast/strong configured, MUST stay strictly on user's own anthropic model (zero cross-provider leaks!).
	fastRoute := app.ResolveModelForRole(ModelRoleFast, cfg.DefaultModel, ai.ThinkingMedium)
	if fastRoute.Model.Provider != "anthropic" || fastRoute.Model.ID != "claude-sonnet-4" || fastRoute.Thinking != ai.ThinkingLow {
		t.Fatalf("unexpected fast single-model fallback: %+v", fastRoute)
	}
	strongRoute := app.ResolveModelForRole(ModelRoleStrong, cfg.DefaultModel, ai.ThinkingMedium)
	if strongRoute.Model.Provider != "anthropic" || strongRoute.Model.ID != "claude-sonnet-4" || strongRoute.Thinking != ai.ThinkingHigh {
		t.Fatalf("unexpected strong single-model fallback: %+v", strongRoute)
	}

	// Background utility tasks always run with ThinkingOff.
	bgModel, bgThink, _ := app.ResolveBackgroundFastModel(cfg.DefaultModel)
	if bgModel.ID != "claude-sonnet-4" || bgThink != ai.ThinkingOff {
		t.Fatalf("unexpected background fast route: model=%s think=%s", bgModel.ID, bgThink)
	}

	// Non-reasoning model clamps thinking strictly to ThinkingOff for all roles.
	nonReasoning := ai.Model{
		ID:        "gpt-4o-mini",
		Provider:  "openai",
		API:       ai.APIOpenAICompletions,
		Reasoning: false,
	}
	if r := app.ResolveModelForRole(ModelRoleStrong, nonReasoning, ai.ThinkingHigh); r.Thinking != ai.ThinkingOff {
		t.Fatalf("expected non-reasoning model clamped to ThinkingOff, got %s", r.Thinking)
	}
}

func TestModelRouterThreeSlotRolesAndAdvisorTool(t *testing.T) {
	cwd := t.TempDir()
	faux := ai.NewFauxProvider()
	cfg := DefaultServerConfig()
	cfg.Cwd = cwd
	cfg.SessionsDir = filepath.Join(cwd, ".xgbot", "sessions")
	cfg.ConfigPath = filepath.Join(cwd, ".xgbot", "config.toml")
	cfg.MemoryEnabled = false
	cfg.StreamFn = faux.Stream

	app, err := NewAppState(cfg)
	if err != nil {
		t.Fatalf("NewAppState: %v", err)
	}
	defer app.Close()
	handler := NewHandler(app)

	// Register 3 distinct provider profiles: main, fast, strong.
	for _, item := range []struct {
		id    string
		model string
		set   bool
	}{
		{"p_main", "main-model-v1", true},
		{"p_fast", "fast-mini-v1", false},
		{"p_strong", "advisor-opus-v1", false},
	} {
		_, err := app.Providers().Upsert(item.id, UpsertProviderRequest{
			Name:      item.id,
			Provider:  "openai",
			API:       ai.APIOpenAICompletions,
			BaseURL:   "https://api.example.test/v1",
			Model:     item.model,
			KeyMode:   "literal",
			APIKey:    "sk-test-" + item.id,
			SetActive: item.set,
		})
		if err != nil {
			t.Fatalf("Upsert %s: %v", item.id, err)
		}
	}

	// Bind optional fast & strong slots via PUT /providers/roles.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPut, "/providers/roles", strings.NewReader(`{"fastId":"p_fast","strongId":"p_strong"}`))
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("PUT /providers/roles status=%d body=%s", rec.Code, rec.Body.String())
	}
	var snap ProvidersSnapshot
	if err := json.Unmarshal(rec.Body.Bytes(), &snap); err != nil {
		t.Fatalf("decode snapshot: %v", err)
	}
	if snap.ActiveID != "p_main" || snap.FastID != "p_fast" || snap.StrongID != "p_strong" {
		t.Fatalf("unexpected 3-slot snapshot: active=%q fast=%q strong=%q", snap.ActiveID, snap.FastID, snap.StrongID)
	}

	// Verify subagent routing: research -> fast-mini-v1, document -> advisor-opus-v1.
	mainM := app.ActiveModel()
	if got := app.subagentModelResolver(session.SubagentModeFast, mainM); got.ID != "fast-mini-v1" {
		t.Fatalf("expected fast subagent to use fast-mini-v1, got %s", got.ID)
	}
	if got := app.subagentModelResolver(session.SubagentModeStrong, mainM); got.ID != "advisor-opus-v1" {
		t.Fatalf("expected strong subagent to use advisor-opus-v1, got %s", got.ID)
	}

	// Verify AdvisorTool invokes strong slot without changing main session model.
	faux.QueueText("建议分派给 research (fast) 子代理先检索文件，再由主模型汇总。")
	adv := session.NewAdvisorTool(session.AdvisorToolConfig{
		ParentModel:         mainM,
		ParentThinkingLevel: ai.ThinkingMedium,
		StreamFn:            faux.Stream,
		ResolveModel: func(_ context.Context, pm ai.Model, pt ai.ThinkingLevel) (ai.Model, ai.ThinkingLevel, string) {
			r := app.ResolveModelForRole(ModelRoleStrong, pm, pt)
			return r.Model, r.Thinking, r.APIKey
		},
	})
	res, err := adv.Execute(context.Background(), "adv-1", map[string]any{
		"question": "需要汇总 15 个目录的日志，应该怎么分工？",
	}, nil)
	if err != nil {
		t.Fatalf("AdvisorTool.Execute: %v", err)
	}
	if len(res.Content) == 0 || !strings.Contains(res.Content[0].Text, "research") {
		t.Fatalf("unexpected advisor result: %+v", res)
	}
	reqs := faux.Requests()
	if len(reqs) != 1 || reqs[0].Model.ID != "advisor-opus-v1" {
		t.Fatalf("expected advisor to dispatch to advisor-opus-v1, got %+v", reqs)
	}

	// Verify built-in research preset is read-only (strips write/edit/bash).
	reg := session.WithDefaultDocumentPreset()
	researchPreset, ok := reg.Get(session.ResearchPresetName)
	if !ok || !researchPreset.ReadOnly || researchPreset.DefaultMode != session.SubagentModeFast {
		t.Fatalf("unexpected research preset: %+v ok=%v", researchPreset, ok)
	}

	// Deleting p_fast automatically clears FastID back to "" (fallback to main).
	snap2, err := app.Providers().Delete("p_fast")
	if err != nil {
		t.Fatalf("Delete p_fast: %v", err)
	}
	if snap2.FastID != "" || snap2.StrongID != "p_strong" {
		t.Fatalf("expected FastID cleared after deleting p_fast, got fast=%q strong=%q", snap2.FastID, snap2.StrongID)
	}
}
