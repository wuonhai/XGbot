package server

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"net/http/httptest"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func waitForScheduledTask(t *testing.T, ts *httptest.Server, status string) map[string]any {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	var view map[string]any
	for time.Now().Before(deadline) {
		view = timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)
		for _, row := range view["tasks"].([]any) {
			if task := row.(map[string]any); task["status"] == status {
				return task
			}
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("no %s task: %v", status, view)
	return nil
}

func TestScheduleRunsWithoutBrowser(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	when := time.Now().Add(350 * time.Millisecond).UnixMilli()
	f.QueueText("done")
	spec := map[string]any{"timelineId": id, "at": when, "title": "盘点", "prompt": "核对库存"}
	job := timelineAPI(t, "POST", ts.URL+"/schedules", spec, "once", 201)
	task := waitForScheduledTask(t, ts, "completed")
	if task["scheduleId"] != job["id"] || task["scheduledAt"] != float64(when) || task["title"] != "盘点" {
		t.Fatalf("bad task binding: %v", task)
	}
	snapshot := timelineAPI(t, "GET", ts.URL+"/sessions/"+task["sessionId"].(string), nil, "", 200)
	raw, _ := json.Marshal(snapshot["messages"])
	if !bytes.Contains(raw, []byte("核对库存")) || !bytes.Contains(raw, []byte("done")) {
		t.Fatal("missing scheduled conversation")
	}
	_, restarted := reopenTestServer(t, state, ts, nil)
	timelineAPI(t, "POST", restarted.URL+"/schedules", spec, "once", 200)
	saved := timelineAPI(t, "GET", restarted.URL+"/schedules", nil, "", 200)["schedules"].([]any)[0].(map[string]any)
	if saved["enabled"] != false || saved["lastTaskId"] != task["id"] || f.CallCount() != 1 {
		t.Fatalf("one-shot should be consumed: %v", saved)
	}
}

func TestScheduleCompetingServersClaimOnce(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	due := time.Now().Add(time.Hour)
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "盘点", "prompt": "盘点", "at": due.UnixMilli()}, "shared", 201)
	peer, err := NewAppState(state.Config())
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	peer.startScheduler()
	f.QueueText("one")
	start := make(chan struct{})
	var wg sync.WaitGroup
	for _, host := range []*AppState{state, peer} {
		wg.Go(func() {
			<-start
			err := host.dispatchDue(due)
			var se *ServerError
			if err != nil && (!errors.As(err, &se) || se.Kind != ErrKindConflict) {
				t.Error(err)
			}
		})
	}
	close(start)
	wg.Wait()
	for _, host := range []*AppState{state, peer} {
		if err := host.dispatchDue(due); err != nil {
			t.Fatal(err)
		}
	}
	deadline := time.Now().Add(3 * time.Second)
	for f.CallCount() == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	state.scheduler.stop()
	peer.scheduler.stop()
	tasks := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)["tasks"].([]any)
	if len(tasks) != 1 || f.CallCount() != 1 {
		t.Fatalf("got %d tasks, %d calls", len(tasks), f.CallCount())
	}
}

func TestScheduleEditingPromptPreservesMissedSlot(t *testing.T) {
	state, ts, _ := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	state.scheduler.stop()
	spec := map[string]any{"timelineId": id, "title": "报表", "prompt": "旧内容", "cron": "0 * * * *"}
	job := timelineAPI(t, "POST", ts.URL+"/schedules", spec, "report", 201)
	file, err := state.readSchedules()
	if err != nil {
		t.Fatal(err)
	}
	file.Jobs[0].NextAt -= time.Hour.Milliseconds()
	if err = state.saveSchedules(file); err != nil {
		t.Fatal(err)
	}
	spec["prompt"] = "新内容"
	edited := timelineAPI(t, "PUT", ts.URL+"/schedules/"+job["id"].(string), spec, "", 200)
	if edited["nextAt"] != float64(file.Jobs[0].NextAt) {
		t.Fatalf("editing a prompt dropped the missed occurrence: %v", edited)
	}
	spec["prompt"] = ""
	timelineAPI(t, "PUT", ts.URL+"/schedules/"+job["id"].(string), spec, "", 400)
}

func TestScheduleMisfiresAfterDowntime(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	now := time.Now().UTC()
	// Keep the minute of the hour far away from the live clock.
	minute := (now.Minute() + 30) % 60
	spec := map[string]any{"timelineId": id, "title": "hourly", "prompt": "sales", "cron": fmt.Sprintf("%d * * * *", minute)}
	job := timelineAPI(t, "POST", ts.URL+"/schedules", spec, "hourly", 201)
	spec["misfire"] = "skip"
	timelineAPI(t, "POST", ts.URL+"/schedules", spec, "skip", 201)
	ts.Close()
	state.Close()
	file, err := state.readSchedules()
	if err != nil {
		t.Fatal(err)
	}
	next := time.UnixMilli(int64(job["nextAt"].(float64)))
	for i := range file.Jobs {
		file.Jobs[i].NextAt = next.Add(-365 * 24 * time.Hour).UnixMilli()
	}
	if err := state.saveSchedules(file); err != nil {
		t.Fatal(err)
	}
	f.QueueText("only latest")
	_, restarted := reopenTestServer(t, state, ts, nil)
	task := waitForScheduledTask(t, restarted, "completed")
	if task["scheduleId"] != job["id"] || task["scheduledAt"] != float64(next.Add(-time.Hour).UnixMilli()) {
		t.Fatalf("wrong catch-up slot %v", task)
	}
	list := timelineAPI(t, "GET", restarted.URL+"/schedules", nil, "", 200)["schedules"].([]any)
	for _, row := range list {
		s := row.(map[string]any)
		if s["nextAt"] != job["nextAt"] || s["pendingAt"] != nil || s["misfire"] == "skip" && s["lastTaskId"] != nil {
			t.Errorf("wrong cursor %v", s)
		}
	}
	if f.CallCount() != 1 {
		t.Fatalf("replayed backlog: %d", f.CallCount())
	}
}

func TestScheduleApprovalBlocksOnlyItsOwnPlan(t *testing.T) {
	state, ts, f := newTestServer(t, func(cfg *ServerConfig) {
		cfg.ConfirmTools = []string{"current_time"}
	})
	id, _ := topicChat(t, ts)
	url := ts.URL + "/schedules"
	cron := fmt.Sprintf("%d * * * *", (time.Now().Minute()+30)%60)
	job := timelineAPI(t, "POST", url, map[string]any{"timelineId": id, "title": "审批", "prompt": "检查时间", "cron": cron}, "approval", 201)
	due := time.UnixMilli(int64(job["nextAt"].(float64)))
	f.QueueToolCalls(ai.ToolCallBlock("review-clock", "current_time", map[string]any{}))
	if err := state.dispatchDue(due); err != nil {
		t.Fatal(err)
	}
	task := waitForScheduledTask(t, ts, "running")
	path := ts.URL + "/sessions/" + task["sessionId"].(string)
	var approvalID string
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		info := timelineAPI(t, "GET", path, nil, "", 200)
		if pending, ok := info["pending_approvals"].([]any); ok && len(pending) == 1 {
			approvalID = pending[0].(map[string]any)["approval_id"].(string)
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if approvalID == "" {
		t.Fatal("missing unattended approval")
	}
	next := due.Add(time.Hour)
	other := timelineAPI(t, "POST", url, map[string]any{"timelineId": id, "title": "独立", "prompt": "早报", "at": next.UnixMilli()}, "other", 201)
	f.QueueText("other").QueueText("reviewed")
	if err := state.dispatchDue(next); err != nil {
		t.Fatal(err)
	}
	if done := waitForScheduledTask(t, ts, "completed"); done["scheduleId"] != other["id"] || f.CallCount() != 2 {
		t.Fatalf("wrong task executed: %v", done)
	}
	timelineAPI(t, "DELETE", url+"/"+job["id"].(string), nil, "", 200)
	timelineAPI(t, "POST", path+"/confirm", map[string]any{"tool_call_id": "review-clock", "approval_id": approvalID, "decision": "approve"}, "", 200)
	deadline = time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		tasks := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)["tasks"].([]any)
		if len(tasks) == 2 && tasks[0].(map[string]any)["status"] == "completed" && tasks[1].(map[string]any)["status"] == "completed" && f.CallCount() == 3 {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("deleting the plan disrupted its original task or duplicated a run")
}

func TestScheduleWaitsForRecoveryBeforeNextSlot(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	job := timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "检查", "prompt": "检查文件", "cron": "0 * * * *"}, "hour", 201)
	due := time.UnixMilli(int64(job["nextAt"].(float64))).Add(24 * time.Hour)
	f.QueueError("connection lost")
	if err := state.dispatchDue(due); err != nil {
		t.Fatal(err)
	}
	task := waitForScheduledTask(t, ts, "failed")
	next := due.Add(3 * time.Hour)
	if err := state.dispatchDue(next); err != nil {
		t.Fatal(err)
	}
	if len(timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)["tasks"].([]any)) != 1 {
		t.Fatal("new slot ran over an unfinished task")
	}
	reopened, restarted := reopenTestServer(t, state, ts, nil)
	if err := reopened.dispatchDue(next); err != nil {
		t.Fatal(err)
	}
	if f.CallCount() != 1 {
		t.Fatal("reran interrupted task")
	}
	f.QueueText("resumed")
	runTestStep(t, restarted.URL+"/sessions/"+task["sessionId"].(string)+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	before, _ := json.Marshal(f.Requests()[0].Context)
	after, _ := json.Marshal(f.Requests()[1].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("scheduled retry changed prepared context")
	}
	f.QueueText("next")
	if err := reopened.dispatchDue(next); err != nil {
		t.Fatal(err)
	}
	if err := reopened.dispatchDue(next); err != nil {
		t.Fatal(err)
	}
	view := timelineAPI(t, "GET", restarted.URL+"/timeline", nil, "", 200)
	entries := view["tasks"].([]any)
	if len(entries) != 2 {
		t.Fatalf("expected two distinct slots %v", entries)
	}
	for _, item := range entries {
		if other := item.(map[string]any); other["id"] != task["id"] && (other["scheduledAt"] != float64(next.UnixMilli()) || other["sessionId"] == task["sessionId"]) {
			t.Fatalf("wrong binding %v", other)
		}
	}
}

func TestScheduleCrashBoundaries(t *testing.T) {
	for _, phase := range []string{"claimed", "task_created", "turn_started"} {
		t.Run(phase, func(t *testing.T) {
			state, ts, f := newTestServer(t, nil)
			id, _ := topicChat(t, ts)
			// Freeze an occurrence in the gap before the scheduler acknowledges it.
			state.scheduler.stop()
			timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "检查", "prompt": "只应派发一次", "at": time.Now().Add(time.Hour).UnixMilli()}, "once", 201)
			stored, err := state.readSchedules()
			if err != nil {
				t.Fatal(err)
			}
			job := &stored.Jobs[0]
			job.PendingAt = job.NextAt
			if err := state.saveSchedules(stored); err != nil {
				t.Fatal(err)
			}
			binding := job.binding()
			if phase != "claimed" {
				m, err := state.newTimelineSession(job.Title, binding, nil)
				if err != nil {
					t.Fatal(err)
				}
				if phase == "turn_started" {
					if _, err = m.Journal.Begin(job.Prompt, RunBudget{}, m.Session.LeafID(), "cron/"+binding.TaskID, m.Memory); err != nil {
						t.Fatal(err)
					}
				}
			}
			f.QueueText("done")
			restarted, server := reopenTestServer(t, state, ts, nil)
			if phase == "turn_started" {
				task := waitForScheduledTask(t, server, "interrupted")
				if f.CallCount() != 0 {
					t.Fatal("dispatched without checking old journal")
				}
				runTestStep(t, server.URL+"/sessions/"+task["sessionId"].(string)+"/resume", ResumeRequest{Turn: 1, Step: 0, Attempt: 1})
			}
			task := waitForScheduledTask(t, server, "completed")
			if err := restarted.dispatchDue(time.Now().Add(24 * time.Hour)); err != nil {
				t.Fatal(err)
			}
			view := timelineAPI(t, "GET", server.URL+"/timeline", nil, "", 200)
			if len(view["tasks"].([]any)) != 1 || task["id"] != binding.TaskID || f.CallCount() != 1 {
				t.Fatalf("duplicate after %s", phase)
			}
		})
	}
}

func TestScheduleFailedAfterToolResumesAtOriginalStep(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	due := time.Now().Add(time.Hour)
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "核对", "prompt": "检查时间", "at": due.UnixMilli()}, "once", 201)
	f.QueueToolCalls(ai.ToolCallBlock("once", "current_time", map[string]any{})).QueueError("disconnected")
	if err := state.dispatchDue(due); err != nil {
		t.Fatal(err)
	}
	task := waitForScheduledTask(t, ts, "failed")
	restarted, server := reopenTestServer(t, state, ts, nil)
	if err := restarted.dispatchDue(due.Add(time.Hour)); err != nil {
		t.Fatal(err)
	}
	f.QueueText("finished")
	runTestStep(t, server.URL+"/sessions/"+task["sessionId"].(string)+"/resume", ResumeRequest{Turn: 1, Step: 2, Attempt: 1})
	if f.CallCount() != 3 {
		t.Fatalf("unexpected calls %d", f.CallCount())
	}
	original, _ := json.Marshal(f.Requests()[1].Context)
	resumed, _ := json.Marshal(f.Requests()[2].Context)
	if !bytes.Equal(original, resumed) || !bytes.Contains(resumed, []byte("toolResult")) {
		t.Fatal("lost original tool receipt")
	}
}

func TestScheduleProtectsTimelineDuringDispatch(t *testing.T) {
	state, ts, _ := newTestServer(t, nil)
	id, chat := topicChat(t, ts)
	state.scheduler.stop()
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "检查", "prompt": "计划", "cron": "0 * * * *"}, "once", 201)
	timelineAPI(t, "DELETE", ts.URL+"/sessions/"+chat, nil, "", 409)
	saved, err := state.readSchedules()
	if err != nil {
		t.Fatal(err)
	}
	j := &saved.Jobs[0]
	j.PendingAt = j.NextAt
	if err = state.saveSchedules(saved); err != nil {
		t.Fatal(err)
	}
	m, err := state.newTimelineSession(j.Title, j.binding(), nil)
	if err != nil {
		t.Fatal(err)
	}
	timelineAPI(t, "DELETE", ts.URL+"/sessions/"+m.Session.SessionID(), nil, "", 409)
}

func TestSchedulesPersistAndRejectAmbiguousDefinitions(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	url := ts.URL + "/schedules"
	body := map[string]any{"timelineId": id, "title": "早报", "prompt": "整理昨天的销售数据", "cron": "15 8 * * MON-FRI", "timezone": "Asia/Shanghai", "misfire": "latest"}
	job := timelineAPI(t, "POST", url, body, "daily", 201)
	next := time.UnixMilli(int64(job["nextAt"].(float64))).UTC()
	if next.Hour() != 0 || next.Minute() != 15 || next.Weekday() == time.Saturday || next.Weekday() == time.Sunday || job["enabled"] != true {
		t.Fatalf("wrong next time %v", job)
	}
	retry := timelineAPI(t, "POST", url, body, "daily", 200)
	if retry["id"] != job["id"] || f.CallCount() != 0 {
		t.Fatal("scheduling dispatched or duplicated")
	}
	body["prompt"] = "其他工作"
	timelineAPI(t, "POST", url, body, "daily", 409)
	for k, v := range map[string]any{"timezone": "Fake/Zone", "cron": "0 0 31 2 *", "at": time.Now().Add(time.Hour).UnixMilli(), "misfire": "replay-all", "prompt": " "} {
		prior, exists := body[k]
		body[k] = v
		timelineAPI(t, "POST", url, body, "", 400)
		if exists {
			body[k] = prior
		} else {
			delete(body, k)
		}
	}
	path := "/schedules/" + job["id"].(string)
	timelineAPI(t, "PATCH", ts.URL+path, map[string]bool{"enabled": false}, "", 200)
	_, restart := reopenTestServer(t, state, ts, nil)
	list := timelineAPI(t, "GET", restart.URL+"/schedules", nil, "", 200)["schedules"].([]any)
	if len(list) != 1 || list[0].(map[string]any)["enabled"] != false {
		t.Fatalf("lost disabled job: %v", list)
	}
	body["cron"] = "0 20 * * *"
	edited := timelineAPI(t, "PUT", restart.URL+path, body, "", 200)
	if edited["prompt"] != "其他工作" || edited["enabled"] != false {
		t.Fatal("edit altered pause state")
	}
	timelineAPI(t, "PATCH", restart.URL+path, map[string]bool{"enabled": true}, "", 200)
	timelineAPI(t, "DELETE", restart.URL+path, nil, "", 200)
	if len(timelineAPI(t, "GET", restart.URL+"/schedules", nil, "", 200)["schedules"].([]any)) != 0 {
		t.Fatal("schedule survived deletion")
	}
}

func TestScheduleDispatchBeforeStartNoPanic(t *testing.T) {
	dir := t.TempDir()
	faux := ai.NewFauxProvider()
	cfg := DefaultServerConfig()
	cfg.Cwd = dir
	cfg.SessionsDir = filepath.Join(dir, ".xgbot", "sessions")
	cfg.DefaultModel = faux.Model()
	cfg.StreamFn = faux.Stream
	cfg.ToolsMode = ToolsModeReadOnly
	cfg.SubagentRegistry = nil

	state, err := NewAppState(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer state.Close()

	view, _, err := state.timeline(true)
	if err != nil {
		t.Fatal(err)
	}
	due := time.Now().Add(time.Hour)
	if _, _, err := state.editSchedule("POST", "", "k1", scheduleSpec{
		TimelineID: view.ID, Title: "headless", Prompt: "run", At: due.UnixMilli(), Timezone: "UTC", Misfire: "latest",
	}, nil); err != nil {
		t.Fatal(err)
	}
	faux.QueueText("ok")
	if err := state.dispatchDue(due); err != nil {
		t.Fatalf("dispatchDue before startScheduler failed: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for faux.CallCount() == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	state.scheduler.stop()
	if faux.CallCount() != 1 {
		t.Fatalf("expected scheduled run before startScheduler, got %d calls", faux.CallCount())
	}
}

func TestScheduleStaleTimelineDoesNotStarveHealthyJob(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	state.scheduler.stop()
	due := time.Now().Add(time.Hour)
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{
		"timelineId": id, "title": "healthy", "prompt": "run healthy", "at": due.UnixMilli(),
	}, "healthy", 201)

	file, err := state.readSchedules()
	if err != nil {
		t.Fatal(err)
	}
	stale := scheduledJob{
		scheduleSpec: scheduleSpec{
			TimelineID: "stale-timeline-id", Title: "stale", Prompt: "old",
			At: due.UnixMilli(), Timezone: "UTC", Misfire: "latest",
		},
		ID: "stale-job-id", Enabled: true, NextAt: due.UnixMilli(),
	}
	file.Jobs = append([]scheduledJob{stale}, file.Jobs...)
	if err := state.saveSchedules(file); err != nil {
		t.Fatal(err)
	}
	restarted, server := reopenTestServer(t, state, ts, nil)
	f.QueueText("healthy done")
	if err := restarted.dispatchDue(due); err == nil {
		t.Fatal("expected error for stale schedule")
	}
	task := waitForScheduledTask(t, server, "completed")
	if task["title"] != "healthy" || f.CallCount() != 1 {
		t.Fatalf("healthy schedule starved by stale job: task=%v calls=%d", task, f.CallCount())
	}
}
