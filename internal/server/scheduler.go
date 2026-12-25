package server

import (
	"context"
	"errors"
	"log"
	"strconv"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/robfig/cron/v3"
	"github.com/wuonhai/XGbot/internal/session"
)

type scheduleRunner struct {
	once    sync.Once
	ctx     context.Context
	cancel  context.CancelFunc
	workers sync.WaitGroup
}

func (a *AppState) startScheduler() {
	r := &a.scheduler
	r.once.Do(func() {
		r.ctx, r.cancel = context.WithCancel(context.Background())
		r.workers.Go(func() {
			tick := time.NewTicker(time.Second)
			defer tick.Stop()
			var previous string
			for {
				if err := a.dispatchDue(time.Now()); err != nil {
					if err.Error() != previous {
						log.Printf("scheduler: %v", err)
						previous = err.Error()
					}
				} else {
					previous = ""
				}
				a.maybeRunThresholdConsolidation()
				select {
				case <-r.ctx.Done():
					return
				case <-tick.C:
				}
			}
		})
	})
}

func (r *scheduleRunner) stop() {
	if r.cancel != nil {
		r.cancel()
	}
	r.workers.Wait()
}

// maybeRunThresholdConsolidation periodically checks Grok Build v2 / Codex
// consolidation thresholds (pending >= 10, oldest >= 24h, or idle explicit user note).
func (a *AppState) maybeRunThresholdConsolidation() {
	if a.memoryNotes == nil || a.config.StreamFn != nil {
		return
	}
	now := nowMillis()
	elig := a.memoryNotes.Eligibility(now)
	if !elig.Eligible {
		return
	}
	if elig.Reason == "user_note" {
		// Wait briefly (30s) after active turn so quick follow-ups batch cleanly.
		lastAct := a.lastActivityMs.Load()
		if lastAct > 0 && now-lastAct < 30_000 {
			return
		}
	}
	a.sessionsMu.RLock()
	for _, m := range a.sessions {
		if m.Session != nil && m.Session.IsStreaming() {
			a.sessionsMu.RUnlock()
			return
		}
	}
	a.sessionsMu.RUnlock()
	a.MaybeStartConsolidation("threshold")
}

func (job scheduledJob) due(now time.Time) bool {
	return job.Enabled && (job.PendingAt != 0 || job.NextAt > 0 && job.NextAt <= now.UnixMilli())
}

// The fast read avoids opening sessions or taking a workspace lock on idle
// ticks. Under the timeline lock always reload to see edits and peer claims.
func (a *AppState) dispatchDue(now time.Time) error {
	file, err := a.readSchedules()
	if err != nil {
		return err
	}
	for _, job := range file.Jobs {
		if job.due(now) {
			return a.dispatchLocked(now)
		}
	}
	return nil
}

func (a *AppState) dispatchLocked(now time.Time) error {
	unlock, err := a.lockTimeline()
	if err != nil {
		return err
	}
	defer unlock()
	file, err := a.readSchedules()
	if err != nil {
		return err
	}
	view, err := a.readTimeline()
	if err != nil {
		return err
	}
	var failures error
	for i := range file.Jobs {
		job := &file.Jobs[i]
		if !job.due(now) || (a.scheduler.ctx != nil && a.scheduler.ctx.Err() != nil) {
			continue
		}
		if view.ID == "" || job.TimelineID != view.ID {
			failures = errors.Join(failures, ErrConflict("Missing timeline for schedule"))
			continue
		}
		if err := a.dispatchJob(file, job, view, now); err != nil {
			failures = errors.Join(failures, err)
		}
	}
	return failures
}

func (job scheduledJob) binding() session.TimelineBinding {
	key := job.ID + "/" + strconv.FormatInt(job.PendingAt, 10)
	return session.TimelineBinding{
		TimelineID: job.TimelineID, ScheduleID: job.ID, ScheduledAt: job.PendingAt,
		TaskID: uuid.NewSHA1(uuid.NameSpaceOID, []byte("scheduled/"+key)).String(),
	}
}

// Find the latest missed minute in logarithmic time, including long outages
// of a per-minute job. Each bound is an absolute instant, even across DST.
func latestSlot(plan cron.Schedule, first, until int64) int64 {
	if plan == nil {
		return first
	}
	for until-first >= time.Minute.Milliseconds() {
		mid := first + (until-first)/2
		slot := plan.Next(time.UnixMilli(mid).UTC())
		if slot.IsZero() || slot.UnixMilli() > until {
			until = mid
		} else {
			first = slot.UnixMilli()
		}
	}
	return first
}

func (job *scheduledJob) advance(plan cron.Schedule, after int64) {
	job.PendingAt, job.NextAt = 0, 0
	if plan != nil {
		if next := plan.Next(time.UnixMilli(after).UTC()); !next.IsZero() {
			job.NextAt = next.UnixMilli()
		}
	}
	job.Enabled = job.NextAt > 0
}

func (a *AppState) dispatchJob(file scheduleFile, job *scheduledJob, view Timeline, now time.Time) error {
	plan, err := job.calendar()
	if err != nil {
		return err
	}
	if job.PendingAt == 0 {
		if prev, ok := view.task(job.LastTaskID); ok {
			m, err := a.GetOrOpenSession(prev.SessionID)
			if err != nil {
				return err
			}
			if err := m.Journal.Ready(); err != nil {
				// A running, paused or uncertain previous run keeps ownership.
				// Its normal user-driven resume path resolves the checkpoint.
				var se *ServerError
				if errors.As(err, &se) && se.Kind == ErrKindConflict {
					return nil
				}
				return err
			}
		}
		slot := latestSlot(plan, job.NextAt, now.UnixMilli())
		if job.Misfire == "skip" && now.UnixMilli()-slot >= time.Minute.Milliseconds() {
			job.SkippedAt = slot
			job.advance(plan, now.UnixMilli())
			return a.saveSchedules(file)
		}
		job.PendingAt = slot
		if err := a.saveSchedules(file); err != nil {
			return err
		}
	}
	binding := job.binding()
	var m *ManagedSession
	if task, ok := view.task(binding.TaskID); ok {
		if task.ScheduleID != job.ID || task.ScheduledAt != job.PendingAt {
			return ErrConflict("Schedule binding mismatch")
		}
		m, err = a.GetOrOpenSession(task.SessionID)
	} else {
		fastRoute := a.ResolveModelForRole(ModelRoleFast, a.ActiveModel(), a.config.DefaultThinkingLevel)
		ui := true
		think := fastRoute.Thinking
		m, err = a.createSession(CreateSessionRequest{
			Name:           job.Title,
			EnableUI:       &ui,
			PermissionMode: string(PermissionDefault),
			Provider:       fastRoute.Model.Provider,
			Model:          fastRoute.Model.ID,
			API:            fastRoute.Model.API,
			BaseURL:        fastRoute.Model.BaseURL,
			ThinkingLevel:  &think,
		}, binding)
	}
	if err != nil {
		return err
	}
	release, err := m.TryReserve()
	if err != nil {
		return err
	}

	// Begin is durable before the first dispatch. If an earlier process died
	// after Begin, leave the old cursor for the ordinary /resume path.
	var action StartAction
	start := m.Journal.Cursor() == nil
	if start {
		action, err = m.beginTurn(job.Prompt, RunBudget{}, "cron/"+binding.TaskID, "")
		if err != nil {
			release()
			return err
		}
	}
	job.LastAt, job.LastTaskID = job.PendingAt, binding.TaskID
	job.advance(plan, max(now.UnixMilli(), job.LastAt))
	err = a.saveSchedules(file)
	if start {
		runCtx := a.scheduler.ctx
		if runCtx == nil {
			runCtx = context.Background()
		}
		// Even if acknowledging fails, the pending slot and journal have been
		// synced. The next tick reconciles the same task without a second Begin.
		title := job.Title
		taskID := binding.TaskID
		a.scheduler.workers.Go(func() {
			defer release()
			releaseSlot, slotErr := a.bgGate.Acquire(runCtx)
			if slotErr != nil {
				return
			}
			defer releaseSlot()
			m.ApprovalGate.SetBackgroundGate(a.bgGate)
			defer m.ApprovalGate.SetBackgroundGate(nil)
			if err := runManaged(runCtx, m, action); err != nil {
				log.Printf("scheduled task %s failed: %v", taskID, err)
				a.bgGate.Notify(taskID, title, "定时任务执行失败："+err.Error())
				return
			}
			var summary string
			msgs := m.Session.Messages()
			for i := len(msgs) - 1; i >= 0; i-- {
				if msgs[i].Role == "assistant" {
					if txt := msgs[i].PlainText(); txt != "" {
						summary = txt
						break
					}
				}
			}
			a.bgGate.Notify(taskID, title, summary)
		})
	} else {
		release()
	}
	return err
}
