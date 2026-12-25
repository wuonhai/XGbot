package server

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
)

func TestBunnyRoutesTimelineLinkageFTSAndAVX2Grep(t *testing.T) {
	tmp := t.TempDir()
	cfg := DefaultServerConfig()
	cfg.Cwd = tmp
	cfg.SessionsDir = filepath.Join(tmp, ".xgbot", "sessions")
	cfg.DBPath = filepath.Join(tmp, ".xgbot", "xgbot.db")
	cfg.CoalesceMs = 50
	cfg.MemoryEnabled = false

	state, err := NewAppState(cfg)
	if err != nil {
		t.Fatalf("NewAppState failed: %v", err)
	}
	defer state.Close()

	h := NewHandler(state)

	doJSON := func(method, path string, body any) *httptest.ResponseRecorder {
		var rdr *bytes.Reader
		if body != nil {
			b, _ := json.Marshal(body)
			rdr = bytes.NewReader(b)
		} else {
			rdr = bytes.NewReader(nil)
		}
		req := httptest.NewRequest(method, path, rdr)
		if body != nil {
			req.Header.Set("Content-Type", "application/json")
		}
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		return rec
	}

	// 1. Fast cached /health includes SIMD & Bunny telemetry.
	rec := doJSON("GET", "/health", nil)
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `"bunny_always_on":true`) {
		t.Fatalf("unexpected /health response: %d %s", rec.Code, rec.Body.String())
	}

	// 2. Formal verification endpoint passes all 4 BFS models.
	rec = doJSON("GET", "/bunny/verify", nil)
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `"all_passed":true`) {
		t.Fatalf("unexpected /bunny/verify response: %d %s", rec.Code, rec.Body.String())
	}

	// 3. Space Brief OCC: wrong revision returns 409 Conflict, exact revision succeeds.
	rec = doJSON("GET", "/bunny/spaces/default/brief", nil)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET brief failed: %d", rec.Code)
	}
	var briefResp struct {
		Revision string `json:"revision"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &briefResp)
	if len(briefResp.Revision) != 12 {
		t.Fatalf("expected 12-hex revision, got %q", briefResp.Revision)
	}
	conflictRec := doJSON("PUT", "/bunny/spaces/default/brief", map[string]any{
		"expected_revision": "bad000000000",
		"sections":          map[string]string{"Goal": "- stale update"},
	})
	if conflictRec.Code != http.StatusConflict {
		t.Fatalf("expected 409 Conflict for stale revision, got %d", conflictRec.Code)
	}
	okRec := doJSON("PUT", "/bunny/spaces/default/brief", map[string]any{
		"expected_revision": briefResp.Revision,
		"sections":          map[string]string{"Goal": "- Ship Go 1.28 AVX2 Always-On Bunny"},
	})
	if okRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on valid revision update, got %d %s", okRec.Code, okRec.Body.String())
	}

	// 4. Timeline Task creation automatically binds a Bunny Assignment!
	tlRec := doJSON("PUT", "/timeline", nil)
	if tlRec.Code != http.StatusCreated && tlRec.Code != http.StatusOK {
		t.Fatalf("PUT /timeline failed: %d %s", tlRec.Code, tlRec.Body.String())
	}
	var tl struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(tlRec.Body.Bytes(), &tl)

	taskRec := doJSON("POST", "/tasks", map[string]any{
		"timelineId": tl.ID,
		"title":      "Production security migration verification",
	})
	if taskRec.Code != http.StatusCreated {
		t.Fatalf("POST /tasks failed: %d %s", taskRec.Code, taskRec.Body.String())
	}
	var taskOut Task
	_ = json.Unmarshal(taskRec.Body.Bytes(), &taskOut)
	if taskOut.BunnyAssignmentID == "" || taskOut.BunnyTier != "heavy" {
		t.Fatalf("expected linked heavy Bunny Assignment on Timeline Task, got %+v", taskOut)
	}

	// 5. Deliver + strict claim_verdict lock via REST.
	delRec := doJSON("POST", "/bunny/assignments/"+taskOut.BunnyAssignmentID+"/deliver", map[string]any{
		"output": "Security migration verified cleanly with zero vulnerabilities.",
	})
	if delRec.Code != http.StatusOK {
		t.Fatalf("deliver failed: %d %s", delRec.Code, delRec.Body.String())
	}
	var delOut struct {
		Assignment struct {
			Status        string `json:"status"`
			ClaimRevision string `json:"claim_revision"`
		} `json:"assignment"`
	}
	_ = json.Unmarshal(delRec.Body.Bytes(), &delOut)
	if delOut.Assignment.Status != "claim_pending" || delOut.Assignment.ClaimRevision == "" {
		t.Fatalf("expected claim_pending with claim_revision, got %+v", delOut)
	}
	staleClaim := doJSON("POST", "/bunny/assignments/"+taskOut.BunnyAssignmentID+"/claim", map[string]any{
		"expected_revision": "stale",
		"approve":           true,
	})
	if staleClaim.Code != http.StatusConflict {
		t.Fatalf("expected 409 on stale claim_revision, got %d", staleClaim.Code)
	}
	goodClaim := doJSON("POST", "/bunny/assignments/"+taskOut.BunnyAssignmentID+"/claim", map[string]any{
		"expected_revision": delOut.Assignment.ClaimRevision,
		"approve":           true,
	})
	if goodClaim.Code != http.StatusOK || !strings.Contains(goodClaim.Body.String(), `"status":"completed"`) {
		t.Fatalf("expected claim confirmation to complete assignment, got %d %s", goodClaim.Code, goodClaim.Body.String())
	}

	// 6. Dual-column CJK FTS5 index + /btw zero-pollution side-lane recall.
	idxRec := doJSON("POST", "/bunny/fts/index", map[string]any{
		"docs": []map[string]any{
			{"msg_id": "m1", "session_id": "s1", "role": "user", "content": "禁止在生产库运行未经备份的 OMEGA_MIGRATION_88", "created_ms": 1700000000000},
		},
	})
	if idxRec.Code != http.StatusOK {
		t.Fatalf("fts index failed: %d %s", idxRec.Code, idxRec.Body.String())
	}
	btwRec := doJSON("POST", "/bunny/btw", map[string]any{
		"space_id": "default",
		"question": "/btw 查一下 OMEGA_MIGRATION_88 的规定",
	})
	if btwRec.Code != http.StatusOK || !strings.Contains(btwRec.Body.String(), `"zero_pollution":true`) || !strings.Contains(btwRec.Body.String(), "OMEGA_MIGRATION_88") {
		t.Fatalf("unexpected /btw response: %d %s", btwRec.Code, btwRec.Body.String())
	}
}
