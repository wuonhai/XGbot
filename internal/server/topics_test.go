package server

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func topicChat(t *testing.T, ts *httptest.Server) (string, string) {
	t.Helper()
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	return main["id"].(string), main["chatSessionId"].(string)
}

func TestTopicIdleRecallAndPreparedRetry(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	s, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	for _, msg := range []string{"南城小馆月租两万", "隔壁小馆月租九万"} {
		id, err := s.Session.SessionManager().AppendMessage(ai.Message{Role: "user", Content: []ai.ContentBlock{ai.TextBlock(msg)}, Timestamp: time.Now().Add(-48 * time.Hour).UnixMilli()})
		if err != nil {
			t.Fatal(err)
		}
		if err := s.Session.Branch(id); err != nil {
			t.Fatal(err)
		}
	}
	f.QueueText(`{"groups":[{"title":"南城小馆","sources":[1]},{"title":"隔壁小馆","sources":[2]}]}`).QueueError("temporary disconnect")
	path := "/sessions/" + chat
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "南城小馆的月租是多少？"})
	if f.CallCount() != 2 {
		t.Fatalf("expected delayed extraction and one answer, got %d requests", f.CallCount())
	}
	before, _ := json.Marshal(f.Requests()[1].Context)
	if !bytes.Contains(before, []byte("两万")) || bytes.Contains(before, []byte("九万")) || !bytes.Contains(before, []byte("topicId")) {
		t.Fatalf("wrong recalled facts: %.600s", before)
	}
	view := timelineAPI(t, "GET", ts.URL+"/topics?q=南城小馆", nil, "", 200)
	if len(view["topics"].([]any)) != 1 {
		t.Fatalf("unexpected recall candidates %v", view)
	}
	a := findTopic(t, view, "南城小馆")
	_, restarted := reopenTestServer(t, state, ts, nil)
	f.QueueText("两万元")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	if f.CallCount() != 3 {
		t.Fatalf("retry reclassified messages: %d", f.CallCount())
	}
	after, _ := json.Marshal(f.Requests()[2].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("topic snapshot changed on retry")
	}
	b := findTopic(t, timelineAPI(t, "GET", restarted.URL+"/topics", nil, "", 200), "隔壁小馆")
	f.QueueText("九万")
	runTestStep(t, restarted.URL+path+"/prompt", map[string]any{"message": "那这家呢？", "topicId": b["id"]})
	raw, _ := json.Marshal(f.Requests()[3].Context.Messages)
	if !bytes.Contains(raw, []byte("九万")) || bytes.Contains(raw, []byte("两万")) || bytes.Contains(raw, []byte(a["id"].(string))) {
		t.Fatalf("explicit topic switch leaked data: %s", raw)
	}
	timelineAPI(t, "POST", restarted.URL+path+"/prompt", map[string]string{"message": "unknown", "topicId": "invalid"}, "", 404)
}

func TestTopicBatchStartsOnNextTurn(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	for range 6 {
		say(t, ts, f, chat, "项目星河需要审查", "好的")
	}
	if f.CallCount() != 6 {
		t.Fatalf("classified per message: %d", f.CallCount())
	}
	f.QueueText(`{"groups":[{"title":"星河","sources":[1,3,5,7,9,11]}],"skip":[2,4,6,8,10,12]}`)
	say(t, ts, f, chat, "星河的进度呢", "处理中")
	if f.CallCount() != 8 {
		t.Fatalf("missing deferred classification, requests=%d", f.CallCount())
	}
	view := timelineAPI(t, "GET", ts.URL+"/topics", nil, "", 200)
	if findTopic(t, view, "星河")["revision"] != float64(6) || view["pending"] != float64(2) {
		t.Fatalf("classified an unfinished turn %v", view)
	}
}

func TestTopicFollowUpAfterSwitchKeepsBoundary(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "北店月租一万。南店月租四万。", "收到")
	f.QueueText(`{"groups":[{"title":"北店","sources":[1]},{"title":"南店","sources":[2]}],"skip":[3]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	say(t, ts, f, chat, "北店月租改成两万。", "已更新")
	_, restarted := reopenTestServer(t, state, ts, nil)
	say(t, restarted, f, chat, "按这个数字算全年", "二十四万")
	say(t, restarted, f, chat, "北店的新租金是多少？", "两万")
	for _, req := range f.Requests()[3:] {
		raw, _ := json.Marshal(req.Context.Messages)
		if bytes.Contains(raw, []byte("四万。")) || !bytes.Contains(raw, []byte("改成两万")) {
			t.Errorf("lost boundary or pending edit: %.350s", raw)
		}
	}
}

func TestTopicPinnedCorrectionBeforeNextBatch(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "北店月租一万元。南店月租四万元。", "收到")
	f.QueueText(`{"groups":[{"title":"北店","sources":[1]},{"title":"南店","sources":[2]}],"skip":[3]}`)
	v := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	id := findTopic(t, v, "北店")["id"].(string)
	f.QueueText("好的")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"topicId": id, "message": "改成三万元。"})
	_, restarted := reopenTestServer(t, state, ts, nil)
	say(t, restarted, f, chat, "北店月租是多少？", "三万元")
	raw, _ := json.Marshal(f.Requests()[3].Context.Messages)
	if !bytes.Contains(raw, []byte("改成三万元")) || bytes.Contains(raw, []byte("四万元")) {
		t.Fatalf("missing selected correction: %.280s", raw)
	}
	say(t, restarted, f, chat, "南店月租是多少？", "四万元")
	raw, _ = json.Marshal(f.Requests()[4].Context.Messages)
	if bytes.Contains(raw, []byte("三万元")) || !bytes.Contains(raw, []byte("四万元")) {
		t.Fatalf("correction leaked: %.280s", raw)
	}
	if f.CallCount() != 5 {
		t.Fatal("indexed a correction before the next batch")
	}
}

func TestTaskBriefPromotesPendingChatOnce(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	tl, chat := topicChat(t, ts)
	say(t, ts, f, chat, "星河预算六万，微光预算一万。", "好的")
	f.QueueText(`{"groups":[{"title":"星河","sources":[1]},{"title":"微光","sources":[2]}],"skip":[3]}`)
	body := map[string]any{"timelineId": tl, "title": "星河预算分析", "extractTopics": true}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", body, "from-chat", 201)
	info := timelineAPI(t, "GET", ts.URL+"/sessions/"+task["sessionId"].(string), nil, "", 200)
	if info["topicId"] != task["topicId"] {
		t.Error("session lacks topic binding")
	}
	brief := timelineAPI(t, "GET", ts.URL+"/tasks/"+task["id"].(string)+"/brief", nil, "", 200)
	raw, _ := json.Marshal(brief)
	if !bytes.Contains(raw, []byte("六万")) || bytes.Contains(raw, []byte("微光")) {
		t.Fatalf("wrong selection: %s", raw)
	}
	say(t, ts, f, chat, "星河先暂停。", "好")
	again := timelineAPI(t, "POST", ts.URL+"/tasks", body, "from-chat", 200)
	if again["id"] != task["id"] || f.CallCount() != 3 {
		t.Fatal("repeated task promotion")
	}
}

func TestTaskBriefNeverFreezesPartialBatch(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	tl, chat := topicChat(t, ts)
	say(t, ts, f, chat, strings.Repeat("好。", 24)+"星河预算六万。", "ok")
	f.QueueText(`{"skip":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24]}`)
	body := map[string]any{"timelineId": tl, "title": "星河预算", "extractTopics": true}
	timelineAPI(t, "POST", ts.URL+"/tasks", body, "promotion", 409)
	v := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)
	if len(v["tasks"].([]any)) != 0 {
		t.Fatal("partial task persisted")
	}
	f.QueueText(`{"groups":[{"title":"星河","sources":[1]}],"skip":[2]}`)
	task := timelineAPI(t, "POST", ts.URL+"/tasks", body, "promotion", 201)
	if task["topicId"] == nil || f.CallCount() != 3 {
		t.Fatal("did not resume pending batch")
	}
}

func TestTopicAbandonedBranchExcludedFromNewTasks(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	tl, chat := topicChat(t, ts)
	say(t, ts, f, chat, "星河预算六万。", "好")
	s, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	base := s.Session.LeafID()
	say(t, ts, f, chat, "蓝天预算两万。", "好")
	f.QueueText(`{"groups":[{"title":"星河","sources":[1]},{"title":"蓝天","sources":[3]}],"skip":[2,4]}`)
	v := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	id := findTopic(t, v, "蓝天")["id"].(string)
	req := map[string]string{"timelineId": tl, "title": "费用", "topicId": id}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", req, "", 201)
	if err := s.Session.Branch(base); err != nil {
		t.Fatal(err)
	}
	timelineAPI(t, "GET", ts.URL+"/topics/"+id, nil, "", 404)
	timelineAPI(t, "POST", ts.URL+"/tasks", req, "", 404)
	b := timelineAPI(t, "GET", ts.URL+"/tasks/"+task["id"].(string)+"/brief", nil, "", 200)
	if b["topicId"] != id || len(b["sources"].([]any)) != 1 {
		t.Fatal("lost original task brief")
	}
}

func TestTopicAutomaticFailureDoesNotBlockChat(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	for range 6 {
		say(t, ts, f, chat, "名为星河的项目", "好")
	}
	f.QueueText("invalid grouping")
	say(t, ts, f, chat, "你好", "你好呀")
	if f.CallCount() != 8 {
		t.Fatalf("normal reply blocked after extraction failure: %d calls", f.CallCount())
	}
	view := timelineAPI(t, "GET", ts.URL+"/topics", nil, "", 200)
	if len(view["topics"].([]any)) != 0 || view["pending"] != float64(14) {
		t.Fatalf("discarded sources after failed extraction: %v", view)
	}
	say(t, ts, f, chat, "最近如何", "很好")
	if f.CallCount() != 9 {
		t.Fatal("retried invalid topic extraction on every ordinary message")
	}
}

func TestTopicCompactionKeepsSubjectsSeparateOnRetry(t *testing.T) {
	state, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.Compaction.Enabled = true
		c.Compaction.ThresholdRatio = 0.0001
		c.Compaction.RetainRatio = 0
	})
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "红茶计划预算350元。蓝莓项目预算280元。", strings.Repeat("ack ", 100))
	f.QueueText(`{"groups":[{"title":"红茶计划","sources":[1]},{"title":"蓝莓项目","sources":[2]}],"skip":[3]}`).QueueError("timeout")
	path := "/sessions/" + chat
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "继续红茶计划"})
	if f.CallCount() != 3 {
		t.Fatalf("expected one batch and one answer, calls=%d", f.CallCount())
	}
	before, _ := json.Marshal(f.Requests()[2].Context)
	if !bytes.Contains(before, []byte("350元")) || bytes.Contains(before, []byte("280元")) || bytes.Contains(before, []byte("蓝莓")) {
		t.Fatalf("cross-topic compression: %.420s", before)
	}
	s, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	if s.Session.CompactionStats().L3Compactions != 1 {
		t.Fatal("compaction did not run")
	}
	group := findTopic(t, timelineAPI(t, "GET", ts.URL+"/topics", nil, "", 200), "蓝莓项目")
	if summary, ok := group["summary"].(string); !ok || !strings.Contains(summary, "280元") || strings.Contains(summary, "350元") {
		t.Fatalf("incorrect separate summary: %v", group)
	}
	_, restarted := reopenTestServer(t, state, ts, nil)
	f.QueueText("好的")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 2, Step: 1, Attempt: 1})
	if f.CallCount() != 4 {
		t.Fatalf("retry did extra work %d", f.CallCount())
	}
	after, _ := json.Marshal(f.Requests()[3].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("topic-compressed replay changed")
	}
}

func TestTopicCompactionDoesNotSplitActiveToolTurn(t *testing.T) {
	_, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.Compaction.Enabled = true
		c.Compaction.ThresholdRatio = 0.0001
		c.Compaction.RetainRatio = 0
	})
	_, chat := topicChat(t, ts)
	f.QueueToolCalls(ai.ToolCallBlock("clock-1", "current_time", map[string]any{})).QueueText("done")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "项目星河核对当前时间"})
	if f.CallCount() != 2 {
		t.Fatalf("classified unfinished turn: %d calls", f.CallCount())
	}
	raw, _ := json.Marshal(f.Requests()[1].Context.Messages)
	if !bytes.Contains(raw, []byte("核对当前时间")) || !bytes.Contains(raw, []byte("toolResult")) {
		t.Fatalf("missing tool context: %.300s", raw)
	}
}

func TestTopicBudgetResumeAfterExtraction(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	for range 6 {
		say(t, ts, f, chat, "星河进度50%", "好")
	}
	f.QueueText(`{"groups":[{"title":"星河","sources":[1,3,5,7,9,11]}],"skip":[2,4,6,8,10,12]}`)
	path := "/sessions/" + chat
	runTestStep(t, ts.URL+path+"/prompt", map[string]any{"message": "星河进度", "budget": map[string]any{"maxModelCalls": 1}})
	if f.CallCount() != 7 {
		t.Fatal("did not respect model budget")
	}
	s, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	if cur := s.Journal.Cursor(); cur["status"] != StatusPaused {
		t.Fatalf("expected budget pause, got %v", cur["status"])
	}
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 409)
	if f.CallCount() != 7 {
		t.Fatal("classified a paused turn")
	}
	_, restarted := reopenTestServer(t, state, ts, nil)
	limit := uint64(2)
	f.QueueText("完成一半")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 7, Step: 1, Attempt: 1, ExtendBudget: &RunBudget{MaxModelCalls: &limit}})
	if f.CallCount() != 8 {
		t.Fatalf("unexpected calls %d", f.CallCount())
	}
	raw, _ := json.Marshal(f.Requests()[7].Context.Messages)
	if !bytes.Contains(raw, []byte("50%")) || !bytes.Contains(raw, []byte("topicId")) {
		t.Fatalf("lost prepared topic: %.320s", raw)
	}
}

func TestTaskBriefSelectsRelevantFactsWithinTopic(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	tl, chat := topicChat(t, ts)
	say(t, ts, f, chat, "北店员工喜欢咖啡。北店月租三万元。", "好")
	f.QueueText(`{"groups":[{"title":"北店","sources":[1,2]}],"skip":[3]}`)
	task := timelineAPI(t, "POST", ts.URL+"/tasks", map[string]any{"timelineId": tl, "title": "核算北店月租", "extractTopics": true}, "", 201)
	brief := timelineAPI(t, "GET", ts.URL+"/tasks/"+task["id"].(string)+"/brief", nil, "", 200)
	raw, _ := json.Marshal(brief)
	if !bytes.Contains(raw, []byte("三万元")) || bytes.Contains(raw, []byte("咖啡")) {
		t.Fatalf("wrong evidence: %s", raw)
	}
}

func TestTopicInvalidGroupsCannotPolluteIndex(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "星河预算一万。蓝天预算三万。", "好")
	for _, bad := range []string{
		`{"groups":[{"title":"星河","sources":[1,2]},{"title":"蓝天","sources":[2]}],"skip":[3]}`,
		`{"groups":[{"id":"foreign","sources":[1]}],"skip":[2,3]}`,
		`{"groups":[{"title":"虚构","sources":[1]}],"skip":[2,3]}`,
		`{"groups":[{"title":"星河","sources":[1]}],"skip":[3]}`,
		`{"groups":[{"title":"星河","sources":[1]},{"title":"蓝天","sources":[2]}],"skip":[4]}`,
	} {
		f.QueueText(bad)
		timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 409)
		state := timelineAPI(t, "GET", ts.URL+"/topics", nil, "", 200)
		if len(state["topics"].([]any)) != 0 || state["pending"] != float64(3) {
			t.Fatalf("partly applied %s", bad)
		}
	}
	f.QueueText(`{"groups":[{"title":"星河","sources":[1]},{"title":"蓝天","sources":[2]}],"skip":[3]}`)
	v := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	id := findTopic(t, v, "星河")["id"].(string)
	say(t, ts, f, chat, "蓝天预算五万。", "好")
	f.QueueText(`{"groups":[{"id":"` + id + `","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 409)
}

func TestTopicUnrelatedUpdateNeedsEvidence(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "Mars costs 5.", "ok")
	f.QueueText(`{"groups":[{"title":"Mars","sources":[1]}],"skip":[2]}`)
	id := findTopic(t, timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200), "Mars")["id"].(string)
	say(t, ts, f, chat, "Marseille costs 33.", "ok")
	raw, _ := json.Marshal(f.Requests()[2].Context.Messages)
	if bytes.Contains(raw, []byte("topicId")) {
		t.Error("partial word triggered recall")
	}
	wrong := `{"groups":[{"id":"` + id + `","sources":[1]}],"skip":[2]}`
	f.QueueText(wrong)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 409)
	f.QueueText(`{"groups":[{"title":"Marseille","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	f.QueueText("ok")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"topicId": id, "message": "New cost 7."})
	f.QueueText(wrong)
	view := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	if findTopic(t, view, "Mars")["revision"] != float64(2) {
		t.Fatal("explicit subject ignored")
	}
}

func TestTopicBoundedBatchAndBrief(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	tl, chat := topicChat(t, ts)
	var msg strings.Builder
	for i := range 27 {
		fmt.Fprintf(&msg, "星河%d%s。", i, strings.Repeat("字", 400))
	}
	say(t, ts, f, chat, msg.String(), "好")
	f.QueueText(`{"groups":[{"title":"星河","sources":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24]}]}`)
	v := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	id := findTopic(t, v, "星河")["id"].(string)
	if v["pending"] != float64(4) || strings.Contains(f.Requests()[1].Context.Messages[0].PlainText(), "星河24") {
		t.Fatal("unbounded batch")
	}
	f.QueueText(`{"groups":[{"id":"` + id + `","sources":[1,2,3]}],"skip":[4]}`)
	v = timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	if v["pending"] != float64(0) || findTopic(t, v, "星河")["revision"] != float64(27) {
		t.Fatal("second batch lost data")
	}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", map[string]string{"timelineId": tl, "title": "星河总结"}, "", 201)
	brief := timelineAPI(t, "GET", ts.URL+"/tasks/"+task["id"].(string)+"/brief", nil, "", 200)
	n := 0
	for _, ref := range brief["sources"].([]any) {
		n += len([]rune(ref.(map[string]any)["text"].(string)))
	}
	if n > 2048 || n == 0 {
		t.Fatalf("unbounded brief: %d", n)
	}
}

func say(t *testing.T, ts *httptest.Server, f *ai.FauxProvider, chat, question, answer string) {
	t.Helper()
	f.QueueText(answer)
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": question})
}

func findTopic(t *testing.T, view map[string]any, title string) map[string]any {
	t.Helper()
	for _, v := range view["topics"].([]any) {
		if row := v.(map[string]any); row["title"] == title {
			return row
		}
	}
	t.Fatalf("missing topic %q in %v", title, view)
	return nil
}

func TestTopicsDelayedGroupingAndRestart(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "南城小馆的月租两万元。海湾旅店的房价三百元。", "收到")
	say(t, ts, f, chat, "南城小馆新招了六名员工。", "建议先核对员工成本。")
	view := timelineAPI(t, "GET", ts.URL+"/topics", nil, "", 200)
	if f.CallCount() != 2 || len(view["topics"].([]any)) != 0 || view["pending"] != float64(5) {
		t.Fatalf("ordinary messages should wait for a batch: %v calls=%d", view, f.CallCount())
	}
	f.QueueText(`{"groups":[{"title":"南城小馆","sources":[1,4,5]},{"title":"海湾旅店","sources":[2]}],"skip":[3]}`)
	view = timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	a := findTopic(t, view, "南城小馆")
	b := findTopic(t, view, "海湾旅店")
	if a["id"] == b["id"] || a["revision"] != float64(3) || view["pending"] != float64(0) {
		t.Fatalf("wrong grouping %v", view)
	}
	if len(f.Requests()[2].Context.Tools) != 0 {
		t.Fatal("classification should not have tools")
	}
	_, restarted := reopenTestServer(t, state, ts, nil)
	next := timelineAPI(t, "POST", restarted.URL+"/topics/extract", nil, "", 200)
	if findTopic(t, next, "南城小馆")["id"] != a["id"] || f.CallCount() != 3 {
		t.Fatal("re-extracted a committed batch")
	}
	detail := timelineAPI(t, "GET", restarted.URL+"/topics/"+a["id"].(string), nil, "", 200)
	raw, _ := json.Marshal(detail)
	if !bytes.Contains(raw, []byte("六名员工")) || !bytes.Contains(raw, []byte("员工成本")) || strings.Contains(string(raw), "海湾旅店") || strings.Contains(string(raw), "system-reminder") {
		t.Fatalf("mixed topic %s", raw)
	}
	refs := detail["sources"].([]any)
	if len(refs) != 3 || refs[0].(map[string]any)["entryId"] == "" || refs[2].(map[string]any)["role"] != "assistant" {
		t.Fatalf("missing evidence: %v", refs)
	}
}

func TestTaskBriefUsesOneTopicAndFreezesSources(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	timeline, chat := topicChat(t, ts)
	say(t, ts, f, chat, "北店月租两万元。南店月租四万元。", "已记录")
	f.QueueText(`{"groups":[{"title":"北店","sources":[1]},{"title":"南店","sources":[2]}],"skip":[3]}`)
	view := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	north, south := findTopic(t, view, "北店"), findTopic(t, view, "南店")
	req := map[string]any{"title": "门店经营分析", "timelineId": timeline, "topicId": north["id"]}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", req, "brief-1", 201)
	if task["topicId"] != north["id"] {
		t.Fatalf("task not linked: %v", task)
	}
	req["topicId"] = south["id"]
	timelineAPI(t, "POST", ts.URL+"/tasks", req, "brief-1", 409)
	req["topicId"] = "unknown"
	timelineAPI(t, "POST", ts.URL+"/tasks", req, "", 404)
	say(t, ts, f, chat, "北店月租改为三万元。", "收到")
	f.QueueText(`{"groups":[{"id":"` + north["id"].(string) + `","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	_, restarted := reopenTestServer(t, state, ts, nil)
	brief := timelineAPI(t, "GET", restarted.URL+"/tasks/"+task["id"].(string)+"/brief", nil, "", 200)
	if brief["chatSessionId"] != chat || brief["revision"] != float64(1) || brief["objective"] != "门店经营分析" {
		t.Fatalf("invalid brief: %v", brief)
	}
	say(t, restarted, f, task["sessionId"].(string), "开始吧", "完成")
	reqs := f.Requests()
	ctx, _ := json.Marshal(reqs[len(reqs)-1].Context.Messages)
	if !bytes.Contains(ctx, []byte("两万元")) || bytes.Contains(ctx, []byte("四万元")) || bytes.Contains(ctx, []byte("三万元")) || !bytes.Contains(ctx, []byte("entryId")) {
		t.Fatalf("unscoped or stale brief: %s", ctx)
	}
	auto := timelineAPI(t, "POST", restarted.URL+"/tasks", map[string]any{"title": "北店预算", "timelineId": timeline}, "", 201)
	if auto["topicId"] != north["id"] {
		t.Fatalf("missed unambiguous topic %v", auto)
	}
	mixed := timelineAPI(t, "POST", restarted.URL+"/tasks", map[string]any{"title": "北店和南店比较", "timelineId": timeline}, "", 201)
	if mixed["topicId"] != nil {
		t.Fatal("ambiguous task silently chose a topic")
	}
}

func TestTopicPrefixSubjectsExtractAndRecallUnambiguously(t *testing.T) {
	_, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	say(t, ts, f, chat, "北店月租两万元。", "好")
	f.QueueText(`{"groups":[{"title":"北店","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)

	// Distinct sub-topic whose Chinese name starts with an existing topic's title.
	say(t, ts, f, chat, "北店二楼装修预算五万元。", "收到")
	f.QueueText(`{"groups":[{"title":"北店二楼","sources":[1]}],"skip":[2]}`)
	view := timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)
	sub := findTopic(t, view, "北店二楼")
	if sub["revision"] != float64(1) {
		t.Fatalf("unexpected subtopic revision: %v", sub)
	}

	// Genuine cross-topic mixing ("北店一楼和北店二楼都要装修") must STILL be rejected!
	say(t, ts, f, chat, "北店一楼和北店二楼都要装修。", "好")
	f.QueueText(`{"groups":[{"id":"` + sub["id"].(string) + `","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 409)
	f.QueueText(`{"skip":[1,2]}`)
	timelineAPI(t, "POST", ts.URL+"/topics/extract", nil, "", 200)

	// Recall on "北店二楼装修预算" should unambiguously pick "北店二楼", not return nil.
	say(t, ts, f, chat, "北店二楼装修预算多少？", "五万元")
	raw, _ := json.Marshal(f.Requests()[len(f.Requests())-1].Context.Messages)
	if !bytes.Contains(raw, []byte("五万元")) || bytes.Contains(raw, []byte("两万元")) {
		t.Fatalf("expected unambiguous recall of '北店二楼', got: %.400s", raw)
	}

	// Query genuinely mentioning BOTH "北店" and "北店二楼" must stay ambiguous (no auto-pick).
	t1 := &Topic{topicLink: topicLink{ID: "t1", Title: "北店"}}
	t2 := &Topic{topicLink: topicLink{ID: "t2", Title: "北店二楼"}}
	tv := topicView{topics: []*Topic{t1, t2}, byID: map[string]*Topic{"t1": t1, "t2": t2}}
	if got := tv.match("北店二楼装修预算", ""); got == nil || got.ID != "t2" {
		t.Fatalf("match('北店二楼装修预算') = %v, want t2", got)
	}
	if got := tv.match("对比北店和北店二楼的费用", ""); got != nil {
		t.Fatalf("genuinely ambiguous query matched %v, want nil", got)
	}

	// Same prefix test for multi-word English subjects ("Project" vs "Project Alpha").
	_, ts2, f2 := newTestServer(t, nil)
	_, chat2 := topicChat(t, ts2)
	say(t, ts2, f2, chat2, "Project costs 10.", "ok")
	f2.QueueText(`{"groups":[{"title":"Project","sources":[1]}],"skip":[2]}`)
	timelineAPI(t, "POST", ts2.URL+"/topics/extract", nil, "", 200)
	say(t, ts2, f2, chat2, "Project Alpha costs 99.", "ok")
	f2.QueueText(`{"groups":[{"title":"Project Alpha","sources":[1]}],"skip":[2]}`)
	v2 := timelineAPI(t, "POST", ts2.URL+"/topics/extract", nil, "", 200)
	findTopic(t, v2, "Project Alpha")
}
