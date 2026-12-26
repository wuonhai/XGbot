package server

import (
	"bufio"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestInboxDuringApproval(t *testing.T) {
	for _, action := range []string{"interrupt", "pause"} {
		t.Run(action, func(t *testing.T) {
			state, ts, faux := newTestServer(t, func(cfg *ServerConfig) {
				cfg.ToolsMode = ToolsModeCoding
				cfg.ConfirmTools = []string{"write"}
			})
			s, err := state.CreateSession(CreateSessionRequest{})
			if err != nil {
				t.Fatal(err)
			}
			defer s.ApprovalGate.CancelAll()
			url := ts.URL + "/sessions/" + s.Session.SessionID()
			faux.QueueToolCalls(ai.ToolCallBlock("w1", "write", map[string]any{
				"path": "draft.txt", "content": "draft",
			})).QueueText("No file written.")

			client := http.Client{Timeout: 5 * time.Second}
			resp, err := client.Post(url+"/prompt", "application/json", strings.NewReader(`{"message":"Save the draft"}`))
			if err != nil {
				t.Fatal(err)
			}
			defer resp.Body.Close()
			stream := bufio.NewScanner(resp.Body)
			for stream.Scan() && stream.Text() != "event: approval_required" {
			}
			if len(s.ApprovalGate.ListPending()) != 1 {
				t.Fatalf("expected a pending write approval, stream error: %v", stream.Err())
			}
			const change = "Show a preview instead"
			body := map[string]any{"turn": 1}
			if action == "interrupt" {
				body["message"] = change
			}
			receipt := timelineAPI(t, "POST", url+"/"+action, body, "", 200)
			for stream.Scan() {
			}
			if err := stream.Err(); err != nil {
				t.Fatal(err)
			}

			if _, err := os.Stat(filepath.Join(state.Config().Cwd, "draft.txt")); !os.IsNotExist(err) {
				t.Fatalf("expected no file after %s, stat error: %v", action, err)
			}
			step := timelineAPI(t, "GET", url+"/turns/1/steps/1", nil, "", 200)
			call := step["calls"].(map[string]any)["w1"].(map[string]any)
			if call["started"] != false || len(s.ApprovalGate.ListPending()) != 0 {
				t.Fatalf("write was admitted or approval not withdrawn: %v", call)
			}
			status := s.Journal.Cursor()["status"]
			if action == "pause" {
				if status != StatusPaused || call["result"] != nil || faux.CallCount() != 1 {
					t.Fatalf("pause must leave the write pending: status=%v call=%v", status, call)
				}
				return
			}
			if status != StatusCompleted || faux.CallCount() != 2 {
				t.Fatalf("interrupt must continue the turn: status=%v requests=%d call=%v", status, faux.CallCount(), call)
			}
			result, _ := call["result"].(map[string]any)
			details, _ := result["details"].(map[string]any)
			if result["isError"] != true || details["skipped"] != "interrupt" || details["inboxId"] != receipt["id"] {
				t.Fatalf("missing skipped write receipt for interrupt %v: %v", receipt, result)
			}
			msgs := faux.Requests()[1].Context.Messages
			if len(msgs) < 2 || msgs[len(msgs)-2].ToolCallID != "w1" || !strings.Contains(msgs[len(msgs)-1].PlainText(), change) {
				t.Fatalf("next request must include the write receipt and new instruction: %v", msgs)
			}
		})
	}
}
