package server

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestInboxDelivery(t *testing.T) {
	type send struct{ path, key, text string }
	steer := send{"steer", "s", "改为按季度汇总"}
	interrupt := send{"interrupt", "i", "先停下核对币种"}
	follow := send{"follow-up", "f", "最后列出来源"}
	for _, tc := range []struct {
		name            string
		idle, toolFirst bool
		send            []send
		// Receipt key for each model request. An empty key means no inbox input.
		steps []string
	}{
		{"interrupt_before_steer", false, false, []send{steer, interrupt}, []string{"", "i", "s"}},
		{"follow_up_after_tools", false, true, []send{follow}, []string{"", "", "f"}},
		{"mixed", false, false, []send{follow, steer, interrupt}, []string{"", "i", "s", "f"}},
		{"fifo", false, false, []send{steer, {"steer", "s2", "标明每个季度的增长率"}}, []string{"", "s", "s2"}},
		{"retry", false, false, []send{steer, steer}, []string{"", "s"}},
		{"same_text_distinct_ids", false, false, []send{steer, {"steer", "s2", steer.text}}, []string{"", "s", "s2"}},
		{"idle", true, false, []send{follow, steer}, []string{"s", "f"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state, ts, faux := newTestServer(t, nil)
			s, err := state.CreateSession(CreateSessionRequest{})
			if err != nil {
				t.Fatal(err)
			}
			url := ts.URL + "/sessions/" + s.Session.SessionID()
			ids := map[string]uint64{}
			texts := map[string]string{}
			enqueue := func() {
				t.Helper()
				for _, msg := range tc.send {
					body := map[string]any{"message": msg.text}
					if !tc.idle {
						body["turn"] = 1
					}
					r := timelineAPI(t, "POST", url+"/"+msg.path, body, msg.key, http.StatusOK)
					id := uint64(r["id"].(float64))
					if prev := ids[msg.key]; prev != 0 && prev != id {
						t.Fatalf("retry %q changed receipt from %d to %d", msg.key, prev, id)
					}
					ids[msg.key], texts[msg.key] = id, msg.text
				}
			}

			// Hold the first model call until every live HTTP request has a receipt.
			entered, release := make(chan struct{}), make(chan struct{})
			faux.QueueFunc(func(ctx context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) (ai.Message, error) {
				close(entered)
				select {
				case <-release:
				case <-ctx.Done():
					return ai.Message{}, ctx.Err()
				}
				if tc.toolFirst {
					return ai.Message{Role: "assistant", StopReason: ai.StopReasonToolUse,
						Content: []ai.ContentBlock{ai.ToolCallBlock("c1", "current_time", map[string]any{})}}, nil
				}
				return ai.Message{Role: "assistant", StopReason: ai.StopReasonStop,
					Content: []ai.ContentBlock{ai.TextBlock("first answer")}}, nil
			})
			for range tc.steps[1:] {
				faux.QueueText("next answer")
			}
			if tc.idle {
				enqueue()
			}
			resp, err := http.Post(url+"/prompt", "application/json", strings.NewReader(`{"message":"initial request"}`))
			if err != nil {
				t.Fatal(err)
			}
			defer resp.Body.Close()
			func() {
				defer close(release)
				if resp.StatusCode != http.StatusOK {
					t.Fatalf("prompt: %s", resp.Status)
				}
				select {
				case <-entered:
				case <-time.After(5 * time.Second):
					t.Fatal("model never called")
				}
				if !tc.idle {
					enqueue()
				}
			}()
			if _, err := io.Copy(io.Discard, resp.Body); err != nil {
				t.Fatal(err)
			}

			reqs := faux.Requests()
			if len(reqs) != len(tc.steps) {
				t.Errorf("model calls = %d, want %d", len(reqs), len(tc.steps))
			}
			inbox := s.Journal.Inbox()
			if len(inbox) != len(ids) {
				t.Errorf("inbox = %+v, want %d distinct entries", inbox, len(ids))
			}
			var want []string
			for i, key := range tc.steps {
				step := i + 1
				if key != "" {
					want = append(want, texts[key])
					idx := slices.IndexFunc(inbox, func(it InboxItem) bool { return it.ID == ids[key] })
					if idx < 0 || inbox[idx].Consumed == nil || inbox[idx].Consumed.Turn != 1 || inbox[idx].Consumed.Step != step {
						t.Errorf("inbox ID %d should be consumed in turn 1 step %d, got %+v", ids[key], step, inbox)
					}
				}
				if i >= len(reqs) {
					continue
				}
				snap, err := s.Journal.StepSnapshot(1, step)
				if err != nil {
					t.Fatal(err)
				}
				if id, _ := snap["inboxId"].(uint64); id != ids[key] {
					t.Errorf("step %d prepared with ID %d, want %d", step, id, ids[key])
				}
				got := reqs[i].Context.Messages
				prepared, err := json.Marshal(snap["messages"])
				if err != nil {
					t.Fatal(err)
				}
				if sent, err := json.Marshal(got); err != nil || !bytes.Equal(prepared, sent) {
					t.Errorf("step %d prepared input differs from model input: %v", step, err)
				}
				inputs := inboxUserTexts(got)
				if len(inputs) != len(want) {
					t.Errorf("step %d model inputs = %q, want %q", step, inputs, want)
				} else {
					for j, text := range want {
						if !strings.Contains(inputs[j], text) {
							t.Errorf("step %d model input %d = %q, want %q", step, j, inputs[j], text)
						}
					}
				}
			}
			if tc.name == "retry" {
				receipt := timelineAPI(t, "POST", url+"/steer", map[string]any{"turn": 1, "message": steer.text}, steer.key, http.StatusOK)
				pos, _ := receipt["consumed"].(map[string]any)
				if receipt["id"] != float64(ids[steer.key]) || pos["turn"] != float64(1) || pos["step"] != float64(2) || len(s.Journal.PendingInbox()) != 0 {
					t.Fatalf("retry of a delivered message must return the original delivery: %v", receipt)
				}
			}
			if got := inboxUserTexts(s.Session.Messages()); !slices.Equal(got, want) {
				t.Errorf("raw transcript = %q, want %q", got, want)
			}
			if status := s.Journal.Cursor()["status"]; status != StatusCompleted {
				t.Errorf("status = %v, pending = %+v", status, s.Journal.PendingInbox())
			}
		})
	}
}

func inboxUserTexts(msgs []ai.Message) []string {
	var texts []string
	for _, m := range msgs {
		if m.Role == "user" && !strings.HasPrefix(m.PlainText(), "initial request") {
			texts = append(texts, m.PlainText())
		}
	}
	return texts
}
