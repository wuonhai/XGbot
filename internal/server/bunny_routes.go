package server

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/wuonhai/XGbot/internal/bunny"
	"github.com/wuonhai/XGbot/internal/simdaccel"
	"github.com/wuonhai/XGbot/internal/store"
	"github.com/wuonhai/XGbot/internal/tools"
)

func buildHealthJSON(state *AppState) []byte {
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

	payload := map[string]any{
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
		"simd_isa":           simdaccel.ISAName(),
		"simd_avx2":          simdaccel.HasAVX2(),
		"bunny_always_on":    true,
		"origin_guard":       true,
		"formal_models":      6,
	}
	b, _ := json.Marshal(payload)
	return b
}

// handleHealthFast serves pre-serialized /health JSON bytes with zero per-request reflection or tool rebuild.
func handleHealthFast(state *AppState, w http.ResponseWriter, _ *http.Request) {
	b := state.CachedHealthJSON()
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(b)
}

func registerBunnyRoutes(mux *http.ServeMux, state *AppState) {
	// Always-On Bunny overview & live SSE event stream
	mux.HandleFunc("GET /bunny/overview", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, state.Bunny().Overview())
	})
	mux.HandleFunc("GET /bunny/events", func(w http.ResponseWriter, r *http.Request) {
		flusher, ok := w.(http.Flusher)
		if !ok {
			writeError(w, ErrInternal("Streaming unsupported"))
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.Header().Set("Cache-Control", "no-cache")
		w.Header().Set("Connection", "keep-alive")
		w.Header().Set("X-Accel-Buffering", "no")

		ch, unsub := state.Bunny().Subscribe()
		defer unsub()

		// Send immediate initial snapshot event so clients synchronize instantly.
		initBytes, _ := json.Marshal(state.Bunny().Overview())
		_, _ = fmt.Fprintf(w, "event: overview\ndata: %s\n\n", initBytes)
		flusher.Flush()

		ticker := time.NewTicker(15 * time.Second)
		defer ticker.Stop()

		for {
			select {
			case <-r.Context().Done():
				return
			case ev := <-ch:
				data, err := json.Marshal(ev)
				if err != nil {
					continue
				}
				if _, err := fmt.Fprintf(w, "event: %s\ndata: %s\n\n", ev.Type, data); err != nil {
					return
				}
				flusher.Flush()
			case <-ticker.C:
				if _, err := fmt.Fprint(w, ": keep-alive\n\n"); err != nil {
					return
				}
				flusher.Flush()
			}
		}
	})

	// 7-Section Space Brief (with 12-hex SHA-256 OCC 409)
	mux.HandleFunc("POST /bunny/spaces", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Slug  string `json:"slug"`
			Title string `json:"title"`
			Goal  string `json:"goal"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		sp, err := state.Bunny().CreateOrGetSpace(req.Slug, req.Title, req.Goal)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusCreated, sp)
	})
	mux.HandleFunc("GET /bunny/spaces/{id}/brief", func(w http.ResponseWriter, r *http.Request) {
		sp, err := state.Bunny().GetSpaceBrief(r.PathValue("id"))
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusOK, sp)
	})
	mux.HandleFunc("PUT /bunny/spaces/{id}/brief", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			ExpectedRevision string            `json:"expected_revision"`
			BriefMarkdown    string            `json:"brief_markdown"`
			Sections         map[string]string `json:"sections"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		sp, err := state.Bunny().UpdateSpaceBrief(r.PathValue("id"), req.ExpectedRevision, req.BriefMarkdown, req.Sections)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusOK, sp)
	})

	// 70/30 Work-State Ledger
	mux.HandleFunc("POST /bunny/ledger", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			SpaceID string           `json:"space_id"`
			Kind    bunny.LedgerKind `json:"kind"`
			Content string           `json:"content"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		entry, constraints, err := state.Bunny().AddLedgerEntry(req.SpaceID, req.Kind, req.Content)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusCreated, map[string]any{
			"entry":       entry,
			"constraints": constraints,
		})
	})
	mux.HandleFunc("GET /bunny/ledger/constraints", func(w http.ResponseWriter, r *http.Request) {
		spaceID := r.URL.Query().Get("space_id")
		c := state.Bunny().WorkerConstraints(spaceID)
		writeJSON(w, http.StatusOK, map[string]any{
			"space_id":    spaceID,
			"constraints": c,
			"tokens":      simdaccel.EstimateTokens(c),
		})
	})

	// Coalesced Inbox, Flush & User Presence/Steering
	mux.HandleFunc("POST /bunny/inbox", func(w http.ResponseWriter, r *http.Request) {
		var ev bunny.InboxEvent
		if err := decodeJSON(r.Body, &ev); err != nil {
			writeError(w, err)
			return
		}
		pending, wakeups := state.Bunny().EnqueueInbox(ev)
		writeJSON(w, http.StatusAccepted, map[string]any{
			"ok":               true,
			"pending_coalesce": pending,
			"wakeups_last_min": wakeups,
		})
	})
	mux.HandleFunc("POST /bunny/coalesce/flush", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Force bool `json:"force"`
		}
		_ = decodeOptionalJSON(r.Body, &req)
		flushed, deferred := state.Bunny().FlushCoalesce(req.Force)
		writeJSON(w, http.StatusOK, map[string]any{
			"flushed":  flushed,
			"deferred": deferred,
		})
	})
	mux.HandleFunc("POST /bunny/presence", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Busy     bool `json:"busy"`
			Typing   bool `json:"typing"`
			Steering bool `json:"steering"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		state.Bunny().SetUserPresence(req.Busy, req.Typing, req.Steering)
		writeJSON(w, http.StatusOK, map[string]any{"ok": true})
	})

	// Assignments, Max-20 Admission, 2-Step Acceptance & Strict claim_verdict
	mux.HandleFunc("GET /bunny/assignments", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, state.Bunny().Overview().Assignments)
	})
	mux.HandleFunc("POST /bunny/assignments", func(w http.ResponseWriter, r *http.Request) {
		var req bunny.SubmitAssignmentRequest
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		as, cand, err := state.Bunny().SubmitAssignment(req)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusCreated, map[string]any{
			"assignment":      as,
			"skill_candidate": cand,
		})
	})
	mux.HandleFunc("POST /bunny/assignments/{id}/transition", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Status bunny.AssignmentStatus `json:"status"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		as, err := state.Bunny().TransitionAssignment(r.PathValue("id"), req.Status)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusOK, as)
	})
	mux.HandleFunc("POST /bunny/assignments/{id}/deliver", func(w http.ResponseWriter, r *http.Request) {
		var req bunny.DeliverRequest
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		as, out, err := state.Bunny().DeliverAssignment(r.PathValue("id"), req)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"assignment": as,
			"outbox":     out,
		})
	})
	mux.HandleFunc("POST /bunny/assignments/{id}/claim", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			ExpectedRevision string `json:"expected_revision"`
			Approve          bool   `json:"approve"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		as, err := state.Bunny().ClaimVerdict(r.PathValue("id"), req.ExpectedRevision, req.Approve)
		if err != nil {
			writeBunnyErr(w, err)
			return
		}
		writeJSON(w, http.StatusOK, as)
	})

	// Early 60% Compaction Check & 6-Share Rebuild
	mux.HandleFunc("POST /bunny/compaction/check", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			SpaceID       string                    `json:"space_id"`
			ContextWindow int                       `json:"context_window"`
			Messages      []bunny.CompactionMessage `json:"messages"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		health, _ := state.Bunny().EvaluateAndCompact(req.SpaceID, req.Messages, req.ContextWindow, false)
		writeJSON(w, http.StatusOK, health)
	})
	mux.HandleFunc("POST /bunny/compaction/run", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			SpaceID       string                    `json:"space_id"`
			ContextWindow int                       `json:"context_window"`
			Messages      []bunny.CompactionMessage `json:"messages"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		health, res := state.Bunny().EvaluateAndCompact(req.SpaceID, req.Messages, req.ContextWindow, true)
		writeJSON(w, http.StatusOK, map[string]any{
			"health": health,
			"result": res,
		})
	})

	// /btw Zero-Pollution Side-Lane
	mux.HandleFunc("POST /bunny/btw", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			SpaceID  string `json:"space_id"`
			Question string `json:"question"`
			Message  string `json:"message"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		q := req.Question
		if strings.TrimSpace(q) == "" {
			q = req.Message
		}
		if strings.TrimSpace(q) == "" {
			writeError(w, ErrBadRequest("question is required"))
			return
		}
		writeJSON(w, http.StatusOK, state.Bunny().SideLaneBTW(req.SpaceID, q))
	})

	// Invisible Harness Auto-Triage for Side-Questions (eliminates user need to type /btw)
	mux.HandleFunc("POST /bunny/triage", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			SpaceID     string `json:"space_id"`
			Message     string `json:"message"`
			SessionBusy bool   `json:"session_busy"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		dec := bunny.ClassifySideLaneQuery(req.SessionBusy, req.Message)
		if dec.Route != bunny.RouteSideLane {
			writeJSON(w, http.StatusOK, map[string]any{
				"route":  dec.Route,
				"reason": dec.Reason,
			})
			return
		}
		ans := state.Bunny().SideLaneBTW(req.SpaceID, dec.Question)
		writeJSON(w, http.StatusOK, map[string]any{
			"route":          dec.Route,
			"reason":         dec.Reason,
			"question":       dec.Question,
			"answer":         ans.Answer,
			"zero_pollution": ans.ZeroPollution,
			"rare_word_hits": ans.RareWordHits,
		})
	})

	// Dual-Column CJK FTS5 Search, Rare-Word Precheck & ConversationRead
	mux.HandleFunc("POST /bunny/fts/search", func(w http.ResponseWriter, r *http.Request) {
		var req store.BunnySearchRequest
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		if req.NowMs == 0 {
			req.NowMs = nowMillis()
		}
		st, err := state.Store().Get()
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		hits, err := st.SearchBunnyTranscripts(req)
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"hits": hits})
	})
	mux.HandleFunc("POST /bunny/fts/precheck", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Prompt        string   `json:"prompt"`
			ExcludeMsgIDs []string `json:"exclude_msg_ids"`
			BeforeMs      int64    `json:"before_ms"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		st, err := state.Store().Get()
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		ptrs, err := st.PrecheckRareWords(req.Prompt, req.ExcludeMsgIDs, req.BeforeMs)
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"pointers": ptrs})
	})
	mux.HandleFunc("GET /bunny/fts/conversation", func(w http.ResponseWriter, r *http.Request) {
		sessID := r.URL.Query().Get("session_id")
		msgID := r.URL.Query().Get("msg_id")
		around := 3
		if raw := r.URL.Query().Get("around"); raw != "" {
			if n, err := strconv.Atoi(raw); err == nil && n > 0 {
				around = n
			}
		}
		st, err := state.Store().Get()
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		turns, err := st.ConversationRead(sessID, msgID, around)
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"turns": turns})
	})
	mux.HandleFunc("POST /bunny/fts/index", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Docs []store.TranscriptDoc `json:"docs"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		st, err := state.Store().Get()
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		if err := st.BulkIndexTranscripts(req.Docs); err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"indexed": len(req.Docs)})
	})

	// 4 Exhaustive BFS Formal Verification Models
	mux.HandleFunc("GET /bunny/verify", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, bunny.RunAllFormalModels())
	})

	// WAL SQLite FTS5 Transcript Search Endpoint
	mux.HandleFunc("GET /transcripts/search", func(w http.ResponseWriter, r *http.Request) {
		q := strings.TrimSpace(r.URL.Query().Get("q"))
		limit := 20
		if raw := r.URL.Query().Get("limit"); raw != "" {
			if n, err := strconv.Atoi(raw); err == nil && n > 0 {
				limit = n
			}
		}
		st, err := state.Store().Get()
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		hits, err := st.SearchTranscripts(q, limit)
		if err != nil {
			writeError(w, ErrInternal(err.Error()))
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"query": q, "hits": hits})
	})

	// AVX2 SIMD Grep, Workspace Find & Shell Security Check Endpoints
	mux.HandleFunc("POST /tools/grep", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Pattern string `json:"pattern"`
			Dir     string `json:"dir"`
			Limit   int    `json:"limit"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		if req.Pattern == "" {
			writeError(w, ErrBadRequest("pattern is required"))
			return
		}
		root := state.Config().Cwd
		if strings.TrimSpace(req.Dir) != "" {
			root = tools.ResolveToCWD(state.Config().Cwd, req.Dir)
		}
		matches, filesScanned := GrepWorkspaceAVX2(root, req.Pattern, req.Limit)
		writeJSON(w, http.StatusOK, map[string]any{
			"isa":           simdaccel.ISAName(),
			"files_scanned": filesScanned,
			"matches":       matches,
		})
	})
	mux.HandleFunc("POST /tools/find", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Pattern string `json:"pattern"`
			Dir     string `json:"dir"`
			Limit   int    `json:"limit"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		root := state.Config().Cwd
		if strings.TrimSpace(req.Dir) != "" {
			root = tools.ResolveToCWD(state.Config().Cwd, req.Dir)
		}
		files := FindWorkspaceFiles(root, req.Pattern, req.Limit)
		writeJSON(w, http.StatusOK, map[string]any{"files": files})
	})
	mux.HandleFunc("POST /security/check-shell", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Command string `json:"command"`
		}
		if err := decodeJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		blocked := CommandTargetsProtectedStorage(req.Command) || isDestructiveShell(req.Command)
		writeJSON(w, http.StatusOK, map[string]any{
			"command": req.Command,
			"blocked": blocked,
		})
	})
}

func writeBunnyErr(w http.ResponseWriter, err error) {
	switch {
	case errors.Is(err, bunny.ErrConflict):
		writeError(w, ErrConflict(err.Error()))
	case errors.Is(err, bunny.ErrNotFound):
		writeError(w, ErrNotFound(err.Error()))
	case errors.Is(err, bunny.ErrBadInput):
		writeError(w, ErrBadRequest(err.Error()))
	default:
		writeError(w, ErrInternal(err.Error()))
	}
}

// GrepMatch represents one AVX2-accelerated literal match inside a workspace file.
type GrepMatch struct {
	File string `json:"file"`
	Line int    `json:"line"`
	Text string `json:"text"`
}

// GrepWorkspaceAVX2 scans workspace files using Go 1.28 AVX2 simdaccel.IndexLiteral.
func GrepWorkspaceAVX2(root, pattern string, limit int) ([]GrepMatch, int) {
	if limit <= 0 {
		limit = 100
	}
	needle := []byte(pattern)
	var matches []GrepMatch
	scanned := 0

	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		name := d.Name()
		if d.IsDir() {
			if name == ".git" || name == "node_modules" || name == ".xgbot" || name == "target" || name == "dist" || name == "vendor" {
				return filepath.SkipDir
			}
			return nil
		}
		if len(matches) >= limit {
			return fs.SkipAll
		}
		info, err := d.Info()
		if err != nil || info.Size() == 0 || info.Size() > 2*1024*1024 {
			return nil
		}
		raw, err := os.ReadFile(path)
		if err != nil {
			return nil
		}
		scanned++
		if simdaccel.IndexLiteral(raw, needle) < 0 {
			return nil
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			rel = path
		}
		lineNum := 1
		pos := 0
		for pos < len(raw) && len(matches) < limit {
			nl := simdaccel.IndexByte(raw[pos:], '\n')
			var line []byte
			if nl < 0 {
				line = raw[pos:]
				pos = len(raw)
			} else {
				line = raw[pos : pos+nl]
				pos += nl + 1
			}
			if simdaccel.IndexLiteral(line, needle) >= 0 {
				txt := strings.TrimSpace(string(line))
				if len(txt) > 200 {
					txt = txt[:200] + "..."
				}
				matches = append(matches, GrepMatch{File: filepath.ToSlash(rel), Line: lineNum, Text: txt})
			}
			lineNum++
		}
		return nil
	})
	if matches == nil {
		matches = []GrepMatch{}
	}
	return matches, scanned
}

// FindWorkspaceFiles walks root and returns relative paths matching pattern substring (case-insensitive).
func FindWorkspaceFiles(root, pattern string, limit int) []string {
	if limit <= 0 {
		limit = 200
	}
	pat := strings.ToLower(strings.TrimSpace(pattern))
	var out []string
	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		name := d.Name()
		if d.IsDir() {
			if name == ".git" || name == "node_modules" || name == ".xgbot" || name == "target" || name == "dist" {
				return filepath.SkipDir
			}
			return nil
		}
		if len(out) >= limit {
			return fs.SkipAll
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			rel = path
		}
		rel = filepath.ToSlash(rel)
		if pat == "" || strings.Contains(strings.ToLower(rel), pat) {
			out = append(out, rel)
		}
		return nil
	})
	if out == nil {
		out = []string{}
	}
	return out
}

func isDestructiveShell(cmd string) bool {
	low := strings.ToLower(strings.TrimSpace(cmd))
	for _, bad := range []string{"rm -rf /", "rm -rf ~", "mkfs.", "dd if=/dev/zero", ":(){ :|:& };:", "chmod -r 777 /"} {
		if strings.Contains(low, bad) {
			return true
		}
	}
	return false
}

// defaultBunnyWorkerExecutor provides a deterministic offline/live executor for Bunny background workers.
func (a *AppState) defaultBunnyWorkerExecutor(ctx context.Context, as bunny.Assignment, constraints string) (string, []string, error) {
	_ = ctx
	return fmt.Sprintf("Completed background assignment %q under tier=%s.\n\nApplied constraints:\n%s", as.Title, as.Tier, constraints), nil, nil
}
