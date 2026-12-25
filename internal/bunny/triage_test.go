package bunny

import "testing"

func TestClassifySideLaneQuery(t *testing.T) {
	// 1. Conversational side-questions route to side_lane even when idle or busy.
	for _, msg := range []string{
		"顺便问下，上周那个会议纪要在哪？",
		"对了，之前决定的发布时间是什么时候",
		"/btw 查一下历史决策",
	} {
		dec := ClassifySideLaneQuery(false, msg)
		if dec.Route != RouteSideLane {
			t.Fatalf("expected side_lane for %q, got %+v", msg, dec)
		}
	}

	// 2. When busy, short recall/lookup questions route to side_lane without interrupting task.
	for _, msg := range []string{
		"上次的方案叫什么？",
		"帮我查一下之前的端口配置",
		"现在进度怎么样?",
	} {
		dec := ClassifySideLaneQuery(true, msg)
		if dec.Route != RouteSideLane {
			t.Fatalf("expected busy side_lane for %q, got %+v", msg, dec)
		}
	}

	// 3. Steering / cancellation / execution imperatives MUST NEVER divert from main loop even when busy.
	for _, msg := range []string{
		"停一下，改成用 PostgreSQL",
		"跳过这一步直接提交",
		"帮我修改 router.go",
		"stop and delete the temp file",
	} {
		dec := ClassifySideLaneQuery(true, msg)
		if dec.Route != RouteMainLoop {
			t.Fatalf("expected main loop for steering/action %q, got %+v", msg, dec)
		}
	}

	// 4. Normal idle prompt stays on main loop.
	dec := ClassifySideLaneQuery(false, "帮我整理今天的工作日报")
	if dec.Route != RouteMainLoop {
		t.Fatalf("expected main loop when idle for normal prompt, got %+v", dec)
	}
}

func TestVerifyConnectorCapabilityAndTaintModel(t *testing.T) {
	res := VerifyConnectorCapabilityAndTaintModel()
	if !res.Passed {
		t.Fatalf("ConnectorCapabilityAndTaintModel failed: %s", res.Violation)
	}
	if res.States == 0 || res.Transitions == 0 {
		t.Fatalf("expected non-empty state space, got %+v", res)
	}
	suite := RunAllFormalModels()
	if !suite.AllPassed || len(suite.Models) != 6 {
		t.Fatalf("expected 6 passing formal models, got %d passed=%v", len(suite.Models), suite.AllPassed)
	}
}
