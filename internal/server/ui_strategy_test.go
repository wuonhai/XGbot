package server

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"
)

func TestClassifyPresentationRouting(t *testing.T) {
	cases := []struct {
		name     string
		prompt   string
		enableUI bool
		renderer string
		vis      string
		wantNote bool
	}{
		{"disabled_ui", "帮我做一个税负试算图表", false, "text", "text", false},
		{"plain_greeting", "你好，帮我查一下今天的日期", true, "text", "text", false},
		{"plain_fact", "北店月租是多少？", true, "text", "text", false},
		{"calculator_zh", "帮我做一个小规模纳税人月营业额与税负试算模拟", true, "openblocks", "calculator", true},
		{"calculator_en", "Build a mortgage calculator with adjustable interest rate", true, "openblocks", "calculator", true},
		{"line_chart", "画出近六个月营业额走势折线图", true, "openblocks", "line_chart", true},
		{"bar_compare", "用交互图表对比三个方案的成本差异", true, "openblocks", "comparison", true},
		{"table_breakdown", "把本月收支按科目列一份明细表", true, "table", "table", true},
		{"advanced_flowchart", "画一个财务报销审批流程图，带节点说明", true, "advanced_html", "flowchart", true},
		{"advanced_pie_radar", "用饼图和雷达图展示各门店营收占比和维度评分", true, "advanced_html", "advanced_chart", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			plan := ClassifyPresentation(tc.prompt, tc.enableUI)
			if plan.Renderer != tc.renderer || plan.Visualization != tc.vis {
				t.Fatalf("ClassifyPresentation(%q, %v) = (%q, %q), want (%q, %q)",
					tc.prompt, tc.enableUI, plan.Renderer, plan.Visualization, tc.renderer, tc.vis)
			}
			if (plan.Note != "") != tc.wantNote {
				t.Fatalf("Note presence mismatch: got %q, wantNote=%v", plan.Note, tc.wantNote)
			}
			if tc.wantNote {
				if !strings.Contains(plan.Note, "Provenance") {
					t.Fatalf("expected provenance guidance in note: %s", plan.Note)
				}
			}
		})
	}
}

func TestPresentationStrategyRecordedAndFrozenOnReplay(t *testing.T) {
	state, ts, faux := newTestServer(t, nil)
	enableUI := true
	s, err := state.CreateSession(CreateSessionRequest{EnableUI: &enableUI})
	if err != nil {
		t.Fatal(err)
	}
	sid := s.Session.SessionID()
	path := "/sessions/" + sid

	faux.QueueError("network timeout")
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "帮我做一个毛利与抽佣率试算模型"})
	if faux.CallCount() != 1 {
		t.Fatalf("expected 1 model call, got %d", faux.CallCount())
	}
	firstReq, _ := json.Marshal(faux.Requests()[0].Context)
	if !bytes.Contains(firstReq, []byte("Presentation strategy")) || !bytes.Contains(firstReq, []byte("calculator")) {
		t.Fatalf("expected presentation strategy note in first request: %.600s", firstReq)
	}
	lastCtx := s.Journal.LastContext()
	ctxReport, _ := lastCtx["context"].(map[string]any)
	pres, ok := ctxReport["presentation"].(map[string]any)
	if !ok || pres["renderer"] != "openblocks" || pres["visualization"] != "calculator" {
		t.Fatalf("expected presentation metadata in contextReport, got %+v", lastCtx)
	}

	// Restart and resume: exact prepared snapshot must replay without drift.
	_, restarted := reopenTestServer(t, state, ts, nil)
	faux.QueueText("ok")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	if faux.CallCount() != 2 {
		t.Fatalf("expected 2 model calls total, got %d", faux.CallCount())
	}
	replayed, _ := json.Marshal(faux.Requests()[1].Context)
	if !bytes.Equal(firstReq, replayed) {
		t.Fatal("prepared presentation context drifted on resume")
	}
}
