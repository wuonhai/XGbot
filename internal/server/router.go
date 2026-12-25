package server

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

// ToolInfo is the metadata item returned by GET /tools.
type ToolInfo struct {
	Name                 string         `json:"name"`
	Label                string         `json:"label"`
	Description          string         `json:"description"`
	Parameters           map[string]any `json:"parameters"`
	RequiresConfirmation bool           `json:"requires_confirmation"`
}

// BranchRequest is the payload for POST /sessions/{id}/branch.
type BranchRequest struct {
	EntryID string `json:"entry_id"`
}

// CompactRequest is the payload for POST /sessions/{id}/compact.
type CompactRequest struct {
	CustomInstructions string `json:"custom_instructions,omitempty"`
}

// PromptRequest is the payload for POST /sessions/{id}/prompt.
type PromptRequest struct {
	TopicID string    `json:"topicId,omitempty"`
	Message string    `json:"message"`
	Budget  RunBudget `json:"budget"`
}

// CompleteRequest is the payload for POST /complete.
type CompleteRequest struct {
	SystemPrompt string       `json:"system_prompt,omitempty"`
	Messages     []ai.Message `json:"messages"`
	Tools        []ai.Tool    `json:"tools,omitempty"`
	Model        string       `json:"model,omitempty"`
	Provider     string       `json:"provider,omitempty"`
	API          string       `json:"api,omitempty"`
	BaseURL      string       `json:"base_url,omitempty"`
	Temperature  *float64     `json:"temperature,omitempty"`
	MaxTokens    *uint64      `json:"max_tokens,omitempty"`
}

// ConfirmRequest is the payload for POST /sessions/{id}/confirm.
type ConfirmRequest struct {
	ApprovalID  string         `json:"approval_id"`
	ToolCallID  string         `json:"tool_call_id"`
	Decision    string         `json:"decision"`
	UpdatedArgs map[string]any `json:"updated_args,omitempty"`
	Reason      string         `json:"reason,omitempty"`
}

// NewHandler builds the complete HTTP/SSE handler with embedded Web UI, CORS middleware,
// and all REST + SSE endpoints using Go stdlib net/http ServeMux.
func NewHandler(state *AppState) http.Handler {
	mux := http.NewServeMux()
	registerWebRoutesWithDir(mux, state.Config().WebDir)
	registerTimelineRoutes(mux, state)
	registerTopicRoutes(mux, state)
	registerScheduleRoutes(mux, state)
	registerBotRoutes(mux, state)
	registerBunnyRoutes(mux, state)
	registerConnectorRoutes(mux, state)
	registerRuleRoutes(mux, state)
	state.startScheduler()

	mux.HandleFunc("GET /health", func(w http.ResponseWriter, r *http.Request) {
		handleHealthFast(state, w, r)
	})
	mux.HandleFunc("GET /files/download", func(w http.ResponseWriter, r *http.Request) {
		handleDownloadWorkspaceFile(state, w, r)
	})

	// Providers API
	mux.HandleFunc("GET /providers", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, state.Providers().Snapshot())
	})
	mux.HandleFunc("PUT /providers/active", func(w http.ResponseWriter, r *http.Request) {
		var req SetActiveProviderRequest
		if err := decodeStrictJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		snap, err := state.Providers().SetActive(req.ID)
		if err != nil {
			writeError(w, err)
			return
		}
		state.InvalidateHealthCache()
		writeJSON(w, http.StatusOK, snap)
	})
	mux.HandleFunc("POST /providers/reload", func(w http.ResponseWriter, r *http.Request) {
		snap, err := state.Providers().Reload()
		if err != nil {
			writeError(w, err)
			return
		}
		state.InvalidateHealthCache()
		writeJSON(w, http.StatusOK, snap)
	})
	mux.HandleFunc("PUT /providers/{id}", func(w http.ResponseWriter, r *http.Request) {
		var req UpsertProviderRequest
		if err := decodeStrictJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		snap, err := state.Providers().Upsert(r.PathValue("id"), req)
		if err != nil {
			writeError(w, err)
			return
		}
		state.InvalidateHealthCache()
		writeJSON(w, http.StatusOK, snap)
	})
	mux.HandleFunc("DELETE /providers/{id}", func(w http.ResponseWriter, r *http.Request) {
		snap, err := state.Providers().Delete(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		state.InvalidateHealthCache()
		writeJSON(w, http.StatusOK, snap)
	})

	// Tools, Skills, Extensions, Memories, Audit, Complete
	mux.HandleFunc("GET /tools", func(w http.ResponseWriter, r *http.Request) {
		handleGetTools(state, w)
	})
	mux.HandleFunc("GET /skills", func(w http.ResponseWriter, r *http.Request) {
		res := state.SkillsResult()
		skills := res.Skills
		if skills == nil {
			skills = []session.Skill{}
		}
		diags := res.Diagnostics
		if diags == nil {
			diags = []session.SkillDiagnostic{}
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"skills":      skills,
			"diagnostics": diags,
		})
	})
	mux.HandleFunc("GET /extensions", func(w http.ResponseWriter, r *http.Request) {
		exts := state.Extensions()
		if exts == nil {
			exts = []ExtensionInfo{}
		}
		writeJSON(w, http.StatusOK, exts)
	})
	mux.HandleFunc("GET /memories", func(w http.ResponseWriter, r *http.Request) {
		mem, err := state.Memory()
		if err != nil {
			writeError(w, err)
			return
		}
		q := r.URL.Query().Get("q")
		limit := 50
		if raw := r.URL.Query().Get("limit"); raw != "" {
			if n, err := strconv.Atoi(raw); err == nil && n > 0 {
				limit = n
			}
		}
		if limit > 200 {
			limit = 200
		}
		writeJSON(w, http.StatusOK, mem.Search(q, limit))
	})
	mux.HandleFunc("PUT /memories/{key}", func(w http.ResponseWriter, r *http.Request) {
		mem, err := state.Memory()
		if err != nil {
			writeError(w, err)
			return
		}
		var body struct {
			Revision uint64 `json:"revision"`
			Value    string `json:"value"`
		}
		if err := decodeStrictJSON(r.Body, &body); err != nil {
			writeError(w, err)
			return
		}
		updated, err := mem.Edit(r.PathValue("key"), body.Revision, &body.Value)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, updated)
	})
	mux.HandleFunc("DELETE /memories/{key}", func(w http.ResponseWriter, r *http.Request) {
		mem, err := state.Memory()
		if err != nil {
			writeError(w, err)
			return
		}
		var body struct {
			Revision uint64 `json:"revision"`
		}
		if err := decodeStrictJSON(r.Body, &body); err != nil {
			writeError(w, err)
			return
		}
		if _, err := mem.Edit(r.PathValue("key"), body.Revision, nil); err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"ok": true})
	})
	memoryOverviewPayload := func(notes *MemoryNoteStore, q string) map[string]any {
		topics := notes.ListTopics()
		if strings.TrimSpace(q) != "" {
			topics = notes.SearchTopics(q, 50)
		}
		inbox := notes.ListInbox()
		if strings.TrimSpace(q) != "" {
			lq := strings.ToLower(strings.TrimSpace(q))
			filtered := make([]MemoryObservation, 0, len(inbox))
			for _, obs := range inbox {
				if strings.Contains(strings.ToLower(obs.Statement+" "+obs.TopicHint), lq) {
					filtered = append(filtered, obs)
				}
			}
			inbox = filtered
		}
		var legacy []Memory
		if mem, err := state.Memory(); err == nil {
			legacy = mem.Search(q, 50)
		}
		if legacy == nil {
			legacy = []Memory{}
		}
		st := notes.State()
		return map[string]any{
			"topics":             topics,
			"inbox":              inbox,
			"legacy":             legacy,
			"index":              notes.ReadMemoryIndex(),
			"eligibility":        notes.Eligibility(nowMillis()),
			"runs":               st.Runs,
			"lastConsolidatedAt": st.LastConsolidatedAt,
		}
	}

	handleOverview := func(w http.ResponseWriter, r *http.Request) {
		notes, err := state.MemoryNotes()
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, memoryOverviewPayload(notes, r.URL.Query().Get("q")))
	}
	mux.HandleFunc("GET /memories/overview", handleOverview)
	mux.HandleFunc("GET /memories/notes", handleOverview)

	mux.HandleFunc("POST /memories/inbox", func(w http.ResponseWriter, r *http.Request) {
		notes, err := state.MemoryNotes()
		if err != nil {
			writeError(w, err)
			return
		}
		var body struct {
			Statement string `json:"statement"`
			Action    string `json:"action,omitempty"`
			TopicHint string `json:"topicHint,omitempty"`
		}
		if err := decodeStrictJSON(r.Body, &body); err != nil {
			writeError(w, err)
			return
		}
		obs, err := notes.AddObservation(MemoryObservation{
			Kind:      "user_note",
			Action:    body.Action,
			Statement: body.Statement,
			TopicHint: body.TopicHint,
		})
		if err != nil {
			writeError(w, err)
			return
		}
		out := memoryOverviewPayload(notes, "")
		out["observation"] = obs
		writeJSON(w, http.StatusOK, out)
	})
	mux.HandleFunc("DELETE /memories/inbox/{id}", func(w http.ResponseWriter, r *http.Request) {
		notes, err := state.MemoryNotes()
		if err != nil {
			writeError(w, err)
			return
		}
		deleted, err := notes.DeleteObservation(r.PathValue("id"), true)
		if err != nil {
			writeError(w, err)
			return
		}
		out := memoryOverviewPayload(notes, "")
		out["ok"] = true
		out["deleted"] = deleted
		writeJSON(w, http.StatusOK, out)
	})
	handleDeleteTopic := func(w http.ResponseWriter, r *http.Request) {
		notes, err := state.MemoryNotes()
		if err != nil {
			writeError(w, err)
			return
		}
		deleted, err := notes.DeleteTopic(r.PathValue("slug"), true)
		if err != nil {
			writeError(w, err)
			return
		}
		out := memoryOverviewPayload(notes, "")
		out["ok"] = true
		out["deleted"] = deleted
		writeJSON(w, http.StatusOK, out)
	}
	mux.HandleFunc("DELETE /memories/topics/{slug}", handleDeleteTopic)
	mux.HandleFunc("DELETE /memories/notes/{slug}", handleDeleteTopic)

	handleConsolidate := func(w http.ResponseWriter, r *http.Request) {
		notes, err := state.MemoryNotes()
		if err != nil {
			writeError(w, err)
			return
		}
		run, err := state.RunConsolidation(r.Context(), "manual")
		if err != nil {
			writeError(w, err)
			return
		}
		out := memoryOverviewPayload(notes, "")
		out["run"] = run
		writeJSON(w, http.StatusOK, out)
	}
	mux.HandleFunc("POST /memories/consolidate", handleConsolidate)
	mux.HandleFunc("POST /memories/dream", handleConsolidate)
	mux.HandleFunc("GET /audit", func(w http.ResponseWriter, r *http.Request) {
		sid := r.URL.Query().Get("session_id")
		limit := 0
		if raw := r.URL.Query().Get("limit"); raw != "" {
			if n, err := strconv.Atoi(raw); err == nil && n > 0 {
				limit = n
			}
		}
		entries := state.AuditLedger().List(sid, limit)
		writeJSON(w, http.StatusOK, map[string]any{
			"entries": entries,
			"count":   len(entries),
		})
	})
	mux.HandleFunc("GET /audit/verify", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, state.AuditLedger().VerifyChain())
	})
	mux.HandleFunc("POST /complete", func(w http.ResponseWriter, r *http.Request) {
		handleComplete(state, w, r)
	})

	// Sessions CRUD & Tree/Context/UI-State/Branch/Compact
	mux.HandleFunc("GET /sessions", func(w http.ResponseWriter, r *http.Request) {
		summaries, err := state.ListSessions()
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, summaries)
	})
	mux.HandleFunc("POST /sessions", func(w http.ResponseWriter, r *http.Request) {
		handleCreateSession(state, w, r)
	})
	mux.HandleFunc("GET /sessions/{id}", func(w http.ResponseWriter, r *http.Request) {
		handleGetSession(state, w, r.PathValue("id"))
	})
	mux.HandleFunc("DELETE /sessions/{id}", func(w http.ResponseWriter, r *http.Request) {
		id := r.PathValue("id")
		if err := state.DeleteSession(r.Context(), id); err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"ok": true, "id": id})
	})
	mux.HandleFunc("GET /sessions/{id}/ui-state", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, managed.UIState.Snapshot())
	})
	mux.HandleFunc("PUT /sessions/{id}/ui-state", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		if !managed.EnableUI {
			writeError(w, ErrBadRequest("Interactive UI is disabled for this session"))
			return
		}
		body, err := io.ReadAll(io.LimitReader(r.Body, MaxUIStateBytes+4096))
		if err != nil {
			writeError(w, ErrBadRequest(err.Error()))
			return
		}
		req, err := ParseUpdateUIStateRequest(body)
		if err != nil {
			writeError(w, err)
			return
		}
		snap, err := managed.UIState.Update(req)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, snap)
	})
	mux.HandleFunc("DELETE /sessions/{id}/ui-state", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		if err := managed.UIState.ResetUnavailable(); err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"ok": true})
	})
	mux.HandleFunc("GET /sessions/{id}/tree", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"session_id": managed.Session.SessionID(),
			"leaf_id":    nullableString(managed.Session.LeafID()),
			"tree":       managed.Session.GetTree(),
		})
	})
	mux.HandleFunc("GET /sessions/{id}/context", func(w http.ResponseWriter, r *http.Request) {
		handleGetContext(state, w, r.PathValue("id"))
	})
	mux.HandleFunc("POST /sessions/{id}/branch", func(w http.ResponseWriter, r *http.Request) {
		handleBranchSession(state, w, r)
	})
	mux.HandleFunc("POST /sessions/{id}/compact", func(w http.ResponseWriter, r *http.Request) {
		handleCompactSession(state, w, r)
	})

	// Execution, Streaming SSE, Recovery, Inspection, Inbox & HITL Control
	mux.HandleFunc("POST /sessions/{id}/prompt", func(w http.ResponseWriter, r *http.Request) {
		handlePromptSession(state, w, r)
	})
	mux.HandleFunc("POST /sessions/{id}/resume", func(w http.ResponseWriter, r *http.Request) {
		handleResumeSession(state, w, r)
	})
	mux.HandleFunc("GET /sessions/{id}/turns", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, managed.Journal.Turns())
	})
	mux.HandleFunc("GET /sessions/{id}/turns/{turn}/steps/{step}", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		turnNum, err1 := strconv.Atoi(r.PathValue("turn"))
		stepNum, err2 := strconv.Atoi(r.PathValue("step"))
		if err1 != nil || err2 != nil {
			writeError(w, ErrBadRequest("Invalid turn or step number"))
			return
		}
		snap, err := managed.Journal.StepSnapshot(turnNum, stepNum)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, snap)
	})
	mux.HandleFunc("GET /sessions/{id}/inbox", func(w http.ResponseWriter, r *http.Request) {
		managed, err := state.GetOrOpenSession(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, managed.Journal.Inbox())
	})
	mux.HandleFunc("POST /sessions/{id}/steer", func(w http.ResponseWriter, r *http.Request) {
		handleInboxEnqueue(state, w, r, InboxSteer)
	})
	mux.HandleFunc("POST /sessions/{id}/interrupt", func(w http.ResponseWriter, r *http.Request) {
		handleInboxEnqueue(state, w, r, InboxInterrupt)
	})
	mux.HandleFunc("POST /sessions/{id}/follow-up", func(w http.ResponseWriter, r *http.Request) {
		handleInboxEnqueue(state, w, r, InboxFollowUp)
	})
	mux.HandleFunc("POST /sessions/{id}/abort", func(w http.ResponseWriter, r *http.Request) {
		handleAbortSession(state, w, r)
	})
	mux.HandleFunc("POST /sessions/{id}/pause", func(w http.ResponseWriter, r *http.Request) {
		handlePauseSession(state, w, r)
	})
	mux.HandleFunc("POST /sessions/{id}/confirm", func(w http.ResponseWriter, r *http.Request) {
		handleConfirmToolCall(state, w, r)
	})
	mux.HandleFunc("PUT /sessions/{id}/permission-mode", func(w http.ResponseWriter, r *http.Request) {
		handleSetPermissionMode(state, w, r)
	})

	return originGuardMiddleware(state.Config().CORSOrigins, corsMiddleware(state.Config().CORSOrigins, mux))
}

func handleHealth(state *AppState, w http.ResponseWriter, _ *http.Request) {
	cfg := state.Config()
	activeModel := state.ActiveModel()
	snap := state.Providers().Snapshot()
	toolsCount := len(state.BuildBaseTools())
	skillsCount := len(state.SkillsResult().Skills)
	webToolsEnabled := state.WebToolsActive(nil)
	webToolsReady := state.WebToolsReady()
	_, memErr := state.Memory()

	webMode := "embedded"
	if strings.TrimSpace(cfg.WebDir) != "" {
		webMode = "disk"
	}

	writeJSON(w, http.StatusOK, map[string]any{
		"status":             "ok",
		"provider":           activeModel.Provider,
		"model":              activeModel.ID,
		"api":                activeModel.API,
		"base_url":           activeModel.BaseURL,
		"context_window":     activeModel.ContextWindow,
		"max_tokens":         activeModel.MaxTokens,
		"thinking_level":     cfg.DefaultThinkingLevel,
		"active_provider_id": nullableString(snap.ActiveID),
		"config_path":        nullableString(snap.ConfigPath),
		"tools_count":        toolsCount,
		"skills_count":       skillsCount,
		"web_tools_enabled":  webToolsEnabled,
		"web_tools_ready":    webToolsReady,
		"memory_enabled":     memErr == nil,
		"admin_mode":         cfg.AdminMode,
		"web_mode":           webMode,
		"web_dir":            nullableString(cfg.WebDir),
	})
}

func handleGetTools(state *AppState, w http.ResponseWriter) {
	cfg := state.Config()
	confirmSet := make(map[string]struct{}, len(cfg.ConfirmTools))
	for _, n := range cfg.ConfirmTools {
		confirmSet[n] = struct{}{}
	}
	base := state.BuildBaseTools()
	out := make([]ToolInfo, 0, len(base))
	for _, t := range base {
		_, reqConfirm := confirmSet[t.Name()]
		out = append(out, ToolInfo{
			Name:                 t.Name(),
			Label:                t.Label(),
			Description:          t.Description(),
			Parameters:           t.Parameters(),
			RequiresConfirmation: reqConfirm,
		})
	}
	writeJSON(w, http.StatusOK, out)
}

func handleComplete(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req CompleteRequest
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	cfg := state.Config()
	activeDefault := state.ActiveModel()
	model := ApplyModelOverrides(activeDefault, req.Provider, req.Model, req.API, req.BaseURL, nil, nil)

	llmCtx := ai.Context{
		SystemPrompt: req.SystemPrompt,
		Messages:     req.Messages,
		Tools:        req.Tools,
	}
	apiKey, _ := state.ResolveAPIKey(model.Provider, model.BaseURL)
	opts := &ai.StreamOptions{
		APIKey:         apiKey,
		CacheRetention: cfg.CacheRetention,
		Temperature:    req.Temperature,
		MaxTokens:      req.MaxTokens,
	}

	var msg ai.Message
	var err error
	if cfg.StreamFn != nil {
		msg = cfg.StreamFn(r.Context(), model, llmCtx, opts).Result()
	} else {
		msg, err = ai.Complete(r.Context(), model, llmCtx, opts)
	}
	if err != nil {
		writeError(w, ErrInternal(err.Error()))
		return
	}
	writeJSON(w, http.StatusOK, msg)
}

func handleCreateSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req CreateSessionRequest
	if err := decodeOptionalJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.CreateSession(req)
	if err != nil {
		writeError(w, err)
		return
	}
	st := managed.Session.State()
	writeJSON(w, http.StatusCreated, map[string]any{
		"id":             managed.Session.SessionID(),
		"name":           nullableString(managed.Name()),
		"leaf_id":        nullableString(managed.Session.LeafID()),
		"model":          st.Model.ID,
		"provider":       st.Model.Provider,
		"api":            st.Model.API,
		"thinkingLevel":  st.ThinkingLevel,
		"enableUi":       managed.EnableUI,
		"enableWebTools": managed.EnableWebTools,
		"session_file":   nullableString(managed.Session.SessionFile()),
	})
}

func handleGetSession(state *AppState, w http.ResponseWriter, id string) {
	managed, err := state.GetOrOpenSession(id)
	if err != nil {
		writeError(w, err)
		return
	}
	st := managed.Session.State()
	msgs := st.Messages
	if msgs == nil {
		msgs = []ai.Message{}
	}
	confirmTools := managed.ConfirmTools
	if confirmTools == nil {
		confirmTools = []string{}
	}
	result := map[string]any{
		"id":                 managed.Session.SessionID(),
		"name":               nullableString(managed.Name()),
		"leaf_id":            nullableString(managed.Session.LeafID()),
		"is_streaming":       st.IsStreaming,
		"thinkingLevel":      st.ThinkingLevel,
		"enableUi":           managed.EnableUI,
		"enableWebTools":     managed.EnableWebTools,
		"permissionMode":     managed.GetPermissionMode(),
		"messages":           msgs,
		"answerScopes":       managed.Journal.AnswerScopes(),
		"uiState":            managed.UIState.Snapshot(),
		"uiStateUnavailable": managed.UIState.IsUnavailable(),
		"pending_approvals":  managed.ApprovalGate.ListPending(),
		"run":                managed.Journal.Cursor(),
		"inbox":              managed.Journal.PendingInbox(),
		"outputs":            managed.Journal.Outputs(msgs),
		"confirm_tools":      confirmTools,
		"compactionStats":    managed.Session.CompactionStats(),
		"subagentRuns":       managed.SubagentRuns(),
		"subagentTotals":     managed.SubagentTotals(),
		"model": map[string]any{
			"id":            st.Model.ID,
			"provider":      st.Model.Provider,
			"api":           st.Model.API,
			"baseUrl":       st.Model.BaseURL,
			"contextWindow": st.Model.ContextWindow,
			"maxTokens":     st.Model.MaxTokens,
		},
	}
	if h := managed.Session.SessionManager().Header(); h.TimelineID != "" {
		result["timelineId"] = h.TimelineID
		if h.TaskID != "" {
			result["taskId"] = h.TaskID
		}
		if h.TopicID != "" {
			result["topicId"] = h.TopicID
		}
	}
	writeJSON(w, http.StatusOK, result)
}

func handleGetContext(state *AppState, w http.ResponseWriter, id string) {
	managed, err := state.GetOrOpenSession(id)
	if err != nil {
		writeError(w, err)
		return
	}
	st := managed.Session.State()
	settings := managed.Session.CompactionSettings()
	compBudget := settings.EffectiveBudget(int(st.Model.ContextWindow), int(st.Model.MaxTokens))
	baseTokens := session.EstimateSessionContextTokens(st.Messages)
	noteLimit := 0
	if compBudget.ThresholdTokens > baseTokens+1 {
		noteLimit = compBudget.ThresholdTokens - baseTokens - 1
	}
	if maxTenPct := compBudget.ThresholdTokens / 10; noteLimit > maxTenPct {
		noteLimit = maxTenPct
	}
	if noteLimit > 2048 {
		noteLimit = 2048
	}

	writeJSON(w, http.StatusOK, map[string]any{
		"budget": map[string]any{
			"contextWindow":   st.Model.ContextWindow,
			"maxOutputTokens": st.Model.MaxTokens,
			"autoCompact":     settings.Enabled,
			"thresholdTokens": compBudget.ThresholdTokens,
			"retainTokens":    compBudget.RetainTokens,
			"headroomTokens":  compBudget.HeadroomTokens,
			"baseTokens":      baseTokens,
			"noteLimit":       noteLimit,
		},
		"compactionStats": managed.Session.CompactionStats(),
		"lastStep":        managed.Journal.LastContext(),
	})
}

func handleBranchSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req BranchRequest
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	release, err := managed.TryReserve()
	if err != nil {
		writeError(w, err)
		return
	}
	defer release()
	if err := managed.Journal.Ready(); err != nil {
		writeError(w, err)
		return
	}
	if managed.Session.IsStreaming() {
		writeError(w, ErrConflict("Cannot branch while session is streaming"))
		return
	}
	if err := managed.Session.Branch(req.EntryID); err != nil {
		writeError(w, mapSessionError(err))
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":            true,
		"leaf_id":       nullableString(managed.Session.LeafID()),
		"message_count": len(managed.Session.Messages()),
	})
}

func handleCompactSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req CompactRequest
	if err := decodeOptionalJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	release, err := managed.TryReserve()
	if err != nil {
		writeError(w, err)
		return
	}
	defer release()
	if err := managed.Journal.Ready(); err != nil {
		writeError(w, err)
		return
	}
	if managed.Session.IsStreaming() {
		writeError(w, ErrConflict("Cannot compact while session is streaming"))
		return
	}
	res, err := managed.Session.CompactNow(r.Context(), req.CustomInstructions)
	if err != nil {
		writeError(w, mapSessionError(err))
		return
	}
	if res == nil {
		writeJSON(w, http.StatusOK, map[string]any{
			"ok":                  true,
			"entry_id":            nil,
			"summary":             nil,
			"tokens_before":       0,
			"first_kept_entry_id": nil,
		})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":                  true,
		"entry_id":            nullableString(managed.Session.LeafID()),
		"summary":             res.Summary,
		"tokens_before":       res.TokensBefore,
		"first_kept_entry_id": res.FirstKeptEntryID,
	})
}

func handlePromptSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req PromptRequest
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	key, err := parseIdempotencyKey(r)
	if err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	release, err := managed.TryReserve()
	if err != nil {
		writeError(w, err)
		return
	}
	if req.TopicID != "" && (managed.classifyTopics == nil || managed.topicView(managed.Session.SessionManager().GetBranch()).byID[req.TopicID] == nil) {
		release()
		writeError(w, ErrNotFound("Unknown topic for this chat"))
		return
	}
	action, err := managed.beginTurn(req.Message, req.Budget, key, req.TopicID)
	if err != nil {
		release()
		writeError(w, err)
		return
	}
	streamRunSSE(w, r, managed, release, action)
}

func handleResumeSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req ResumeRequest
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	release, err := managed.TryReserve()
	if err != nil {
		writeError(w, err)
		return
	}
	action, err := managed.resumeTurn(req)
	if err != nil {
		release()
		writeError(w, err)
		return
	}
	streamRunSSE(w, r, managed, release, action)
}

func executeRun(ctx context.Context, managed *ManagedSession, action StartAction) error {
	switch action.Kind {
	case StartPrompt:
		if err := managed.Session.Prompt(ctx, action.Prompt); err != nil {
			return mapSessionError(err)
		}
	case StartRetryPrompt:
		if action.Leaf != "" {
			if err := managed.Session.Branch(action.Leaf); err != nil {
				return mapSessionError(err)
			}
		} else {
			managed.Session.SessionManager().ResetLeaf()
			var sysMsgs []ai.Message
			for _, m := range managed.Session.Messages() {
				if m.Role == "system" {
					sysMsgs = append(sysMsgs, m)
				}
			}
			managed.Session.Agent().ReplaceMessages(sysMsgs)
		}
		if err := managed.Session.Prompt(ctx, action.Prompt); err != nil {
			return mapSessionError(err)
		}
	case StartResume:
		rec := action.Recovery
		if rec == nil {
			return ErrInternal("missing recovery payload")
		}
		if rec.Continuation != nil {
			// Continue after output_limit: keep the truncated answer (attempt 1) intact,
			// append the continuation reminder user message, and generate the next step!
			if err := managed.Session.PromptMessages(ctx, *rec.Continuation); err != nil {
				return mapSessionError(err)
			}
		} else {
			// Rebuild a pending tool batch from the recorded assistant answer.
			// This also replaces provisional errors with verified receipts.
			replay := rec.Answer == nil || len(rec.Answer.ToolCalls()) != 0
			if rec.Leaf != "" && replay {
				if err := managed.Session.Branch(rec.Leaf); err != nil {
					return mapSessionError(err)
				}
			}
			if replay && rec.Answer != nil && len(rec.Results) == len(rec.Answer.ToolCalls()) {
				// All effects are accounted for. A receipt remains valid even if
				// the host has since removed the entire tool or MCP connection.
				sm := managed.Session.SessionManager()
				last, err := sm.AppendMessage(*rec.Answer)
				if err != nil {
					return mapSessionError(err)
				}
				for _, call := range rec.Answer.ToolCalls() {
					last, err = sm.AppendMessage(rec.Results[call.ID])
					if err != nil {
						return mapSessionError(err)
					}
				}
				if err := managed.Session.Branch(last); err != nil {
					return mapSessionError(err)
				}
			} else if replay {
				managed.replay.Store(rec)
				defer managed.replay.Store(nil)
			}
			managed.Journal.Emit(managed.Broker, "step_start")
			if err := managed.Session.Continue(ctx); err != nil {
				return mapSessionError(err)
			}
		}
	}
	if err := managed.Session.SessionManager().Checkpoint(); err != nil {
		return mapSessionError(err)
	}
	return nil
}

// runManaged owns the same lifecycle, execution and journal finalization for
// interactive requests and unattended schedule occurrences.
func runManaged(runCtx context.Context, managed *ManagedSession, action StartAction) error {
	startKind := "run_resume"
	if action.Kind == StartPrompt {
		startKind = "run_start"
	}
	managed.Journal.Emit(managed.Broker, startKind)

	runErr := executeRun(runCtx, managed, action)

	managed.endMu.Lock()
	endEv := managed.lastEnd
	managed.lastEnd = nil
	managed.endMu.Unlock()

	extractMsgText := func(m ai.Message) string {
		var b strings.Builder
		for _, blk := range m.Content {
			if blk.Text != "" {
				if b.Len() > 0 {
					b.WriteByte('\n')
				}
				b.WriteString(blk.Text)
			}
		}
		return b.String()
	}
	var lastStop ai.StopReason
	var lastUserText, lastAsstText string
	msgs := managed.Session.Messages()
	for i := len(msgs) - 1; i >= 0; i-- {
		if lastAsstText == "" && msgs[i].Role == "assistant" {
			lastStop = msgs[i].StopReason
			lastAsstText = extractMsgText(msgs[i])
		} else if lastUserText == "" && msgs[i].Role == "user" {
			lastUserText = extractMsgText(msgs[i])
		}
		if lastAsstText != "" && lastUserText != "" {
			break
		}
	}
	if managed.app != nil && managed.app.Store() != nil && (lastUserText != "" || lastAsstText != "") {
		if st, sErr := managed.app.Store().Get(); sErr == nil {
			now := nowMillis()
			sid := managed.Session.SessionID()
			_ = st.AppendTurnPair(sid, fmt.Sprintf("%s-u-%d", sid, now), lastUserText, fmt.Sprintf("%s-a-%d", sid, now), lastAsstText, now)
		}
	}
	failed := runErr != nil || endEv == nil
	finishErr := managed.Journal.Finish(failed, lastStop == ai.StopReasonAborted, managed.Memory)
	if runErr == nil {
		runErr = finishErr
	}
	managed.Journal.Emit(managed.Broker, "run_end")
	if runErr != nil {
		managed.Broker.Publish(NewErrorEvent(runErr.Error()))
	} else if endEv != nil {
		managed.Broker.Publish(NewAgentEvent(*endEv))
	}
	return runErr
}

func streamRunSSE(w http.ResponseWriter, r *http.Request, managed *ManagedSession, release func(), action StartAction) {
	evCh, unsub := managed.Broker.Subscribe()
	defer unsub()

	w.Header().Set("Content-Type", "text/event-stream; charset=utf-8")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.Header().Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)

	flusher, _ := w.(http.Flusher)
	if flusher != nil {
		flusher.Flush()
	}

	doneCh := make(chan error, 1)
	// Run decoupled from HTTP disconnect so an active run finishes cleanly or is explicitly aborted.
	runCtx, runCancel := context.WithCancel(context.Background())

	go func() {
		defer runCancel()
		defer release()

		doneCh <- runManaged(runCtx, managed, action)
	}()

	ticker := time.NewTicker(15 * time.Second)
	defer ticker.Stop()

	writeSSE := func(ev ServerEvent) bool {
		data, err := ev.ToJSONBytes()
		if err != nil {
			return true
		}
		if _, err := fmt.Fprintf(w, "event: %s\ndata: %s\n\n", ev.EventType, string(data)); err != nil {
			return false
		}
		if flusher != nil {
			flusher.Flush()
		}
		return true
	}

	var runDone bool
	var promptErr error
	for {
		if runDone {
			// Drain any buffered events after run completion.
			select {
			case ev, ok := <-evCh:
				if !ok {
					return
				}
				if !writeSSE(ev) {
					return
				}
				if ev.EventType == "agent_end" || ev.EventType == "error" {
					return
				}
				continue
			default:
				if promptErr != nil {
					_ = writeSSE(NewErrorEvent(promptErr.Error()))
				}
				return
			}
		}

		select {
		case <-r.Context().Done():
			return
		case ev, ok := <-evCh:
			if !ok {
				return
			}
			if !writeSSE(ev) {
				return
			}
			if ev.EventType == "agent_end" || ev.EventType == "error" {
				return
			}
		case err := <-doneCh:
			runDone = true
			promptErr = err
		case <-ticker.C:
			if _, err := fmt.Fprint(w, ": keep-alive\n\n"); err != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
	}
}

func handleInboxEnqueue(state *AppState, w http.ResponseWriter, r *http.Request, kind InboxKind) {
	var req struct {
		Message string  `json:"message"`
		Turn    *uint64 `json:"turn,omitempty"`
	}
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	key, err := parseIdempotencyKey(r)
	if err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	receipt, err := managed.Journal.Enqueue(kind, req.Message, key, req.Turn)
	if err != nil {
		writeError(w, err)
		return
	}
	// Also enqueue on Agent for immediate live delivery if streaming!
	if managed.Session.IsStreaming() {
		userMsg := ai.Message{
			Role:      "user",
			Content:   []ai.ContentBlock{ai.TextBlock(req.Message)},
			Timestamp: nowMillis(),
		}
		if kind == InboxFollowUp {
			managed.Session.FollowUp(userMsg)
		} else {
			managed.Session.Steer(userMsg)
		}
	}
	writeJSON(w, http.StatusOK, receipt)
}

func handlePauseSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req struct {
		Turn uint64 `json:"turn"`
	}
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	cursor, accepted, err := managed.Journal.Pause(req.Turn)
	if err != nil {
		writeError(w, err)
		return
	}
	if accepted {
		managed.Broker.Publish(NewLifecycleEvent("pause_requested", cursor))
	}
	writeJSON(w, http.StatusOK, cursor)
}

func handleAbortSession(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req struct {
		Turn *uint64 `json:"turn,omitempty"`
	}
	if err := decodeOptionalStrictJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	if err := managed.Journal.Abort(req.Turn, func() {
		managed.ApprovalGate.CancelAll()
		managed.Session.Abort()
	}); err != nil {
		writeError(w, err)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"ok": true})
}

func handleConfirmToolCall(state *AppState, w http.ResponseWriter, r *http.Request) {
	var req ConfirmRequest
	if err := decodeJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	managed, err := state.GetOrOpenSession(r.PathValue("id"))
	if err != nil {
		writeError(w, err)
		return
	}
	var decision ApprovalDecision
	switch strings.ToLower(strings.TrimSpace(req.Decision)) {
	case "approve":
		decision = ApprovalDecision{Approve: true, UpdatedArgs: req.UpdatedArgs}
	case "allow_session":
		decision = ApprovalDecision{Approve: true, AllowSession: true, UpdatedArgs: req.UpdatedArgs}
	case "reject":
		reason := req.Reason
		if strings.TrimSpace(reason) == "" {
			reason = "Tool execution rejected by user"
		}
		decision = ApprovalDecision{Approve: false, Reason: reason}
	default:
		writeError(w, ErrBadRequest(fmt.Sprintf("invalid decision '%s' (expected 'approve', 'allow_session' or 'reject')", strings.TrimSpace(req.Decision))))
		return
	}
	if strings.TrimSpace(req.ApprovalID) == "" {
		writeError(w, ErrBadRequest("Missing approval_id. Use the current approval_required event or pending_approvals."))
		return
	}
	if !managed.ApprovalGate.Resolve(req.ToolCallID, req.ApprovalID, decision) {
		writeError(w, ErrConflict("Approval is stale, mismatched or already resolved"))
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":           true,
		"tool_call_id": req.ToolCallID,
		"approval_id":  req.ApprovalID,
		"decision":     req.Decision,
	})
}

func parseIdempotencyKey(r *http.Request) (string, error) {
	vals := r.Header.Values("Idempotency-Key")
	if len(vals) == 0 {
		return "", nil
	}
	key := strings.TrimSpace(vals[0])
	if key == "" || len(key) > 128 {
		return "", ErrBadRequest("Invalid Idempotency-Key")
	}
	return key, nil
}

func decodeJSON(body io.Reader, dst any) error {
	raw, err := io.ReadAll(io.LimitReader(body, 4*1024*1024))
	if err != nil {
		return ErrBadRequest(fmt.Sprintf("Failed to read body: %v", err))
	}
	if err := json.Unmarshal(raw, dst); err != nil {
		return ErrBadRequest(fmt.Sprintf("Invalid JSON: %v", err))
	}
	return nil
}

func decodeStrictJSON(body io.Reader, dst any) error {
	raw, err := io.ReadAll(io.LimitReader(body, 4*1024*1024))
	if err != nil {
		return ErrBadRequest(fmt.Sprintf("Failed to read body: %v", err))
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(dst); err != nil {
		return ErrBadRequest(fmt.Sprintf("Invalid JSON: %v", err))
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return ErrBadRequest("Trailing data in JSON body")
	}
	return nil
}

func decodeOptionalJSON(body io.Reader, dst any) error {
	raw, err := io.ReadAll(io.LimitReader(body, 4*1024*1024))
	if err != nil {
		return ErrBadRequest(fmt.Sprintf("Failed to read body: %v", err))
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	if err := json.Unmarshal(raw, dst); err != nil {
		return ErrBadRequest(fmt.Sprintf("Invalid JSON: %v", err))
	}
	return nil
}

func decodeOptionalStrictJSON(body io.Reader, dst any) error {
	raw, err := io.ReadAll(io.LimitReader(body, 4*1024*1024))
	if err != nil {
		return ErrBadRequest(fmt.Sprintf("Failed to read body: %v", err))
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(dst); err != nil {
		return ErrBadRequest(fmt.Sprintf("Invalid JSON: %v", err))
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return ErrBadRequest("Trailing data in JSON body")
	}
	return nil
}

func handleSetPermissionMode(state *AppState, w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	var req struct {
		PermissionMode string `json:"permissionMode"`
	}
	if err := decodeStrictJSON(r.Body, &req); err != nil {
		writeError(w, err)
		return
	}
	mode := NormalizePermissionMode(req.PermissionMode)
	if mode == PermissionLegacy {
		writeError(w, ErrBadRequest("permissionMode must be 'default', 'yolo', or 'strict'"))
		return
	}
	managed, err := state.GetOrOpenSession(id)
	if err != nil {
		writeError(w, err)
		return
	}
	if err := managed.SetPermissionMode(mode); err != nil {
		writeError(w, err)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"permissionMode": mode})
}

func nullableString(s string) any {
	if s == "" {
		return nil
	}
	return s
}
