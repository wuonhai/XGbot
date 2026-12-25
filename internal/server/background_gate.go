package server

import (
	"context"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

const (
	// MaxConcurrentBackgroundTasks bounds active running background tasks.
	// Tasks paused waiting for human approval temporarily release their slot so they never deadlock others.
	MaxConcurrentBackgroundTasks = 20
	// DefaultNotifyCoalesceWindow batches bursty background completion notices into a single calm update.
	DefaultNotifyCoalesceWindow = 2 * time.Second
	// MaxConciseSummaryRunes caps background task completion summaries surfaced on the main timeline.
	MaxConciseSummaryRunes = 420
)

// BackgroundNotice is a coalesced background task notification emitted to clients.
type BackgroundNotice struct {
	TaskID    string `json:"taskId,omitempty"`
	Title     string `json:"title"`
	Summary   string `json:"summary"`
	CreatedAt int64  `json:"createdAt"`
}

// BackgroundGate enforces concurrency limits for background tasks (with slot release during HITL waits)
// and coalesces bursty completion notices so the main chat never gets spammed.
type BackgroundGate struct {
	mu             sync.Mutex
	maxSlots       int
	active         int
	waitingHITL    int
	cond           *sync.Cond
	coalesceWindow time.Duration
	pending        []BackgroundNotice
	timer          *time.Timer
	onFlush        func([]BackgroundNotice)
}

// NewBackgroundGate constructs a lightweight BackgroundGate.
func NewBackgroundGate(maxSlots int, coalesceWindow time.Duration, onFlush func([]BackgroundNotice)) *BackgroundGate {
	if maxSlots <= 0 {
		maxSlots = MaxConcurrentBackgroundTasks
	}
	if coalesceWindow <= 0 {
		coalesceWindow = DefaultNotifyCoalesceWindow
	}
	g := &BackgroundGate{
		maxSlots:       maxSlots,
		coalesceWindow: coalesceWindow,
		onFlush:        onFlush,
	}
	g.cond = sync.NewCond(&g.mu)
	return g
}

// Acquire waits until a background execution slot is available or ctx is cancelled.
// Returns a release function that is safe to call multiple times.
func (g *BackgroundGate) Acquire(ctx context.Context) (func(), error) {
	if g == nil {
		return func() {}, nil
	}
	stopCancel := context.AfterFunc(ctx, func() {
		g.mu.Lock()
		g.cond.Broadcast()
		g.mu.Unlock()
	})
	defer stopCancel()

	g.mu.Lock()
	for g.active >= g.maxSlots && ctx.Err() == nil {
		g.cond.Wait()
	}
	if ctx.Err() != nil {
		g.mu.Unlock()
		return nil, ctx.Err()
	}
	g.active++
	g.mu.Unlock()

	var once sync.Once
	return func() {
		once.Do(func() {
			g.mu.Lock()
			if g.active > 0 {
				g.active--
			}
			g.cond.Signal()
			g.mu.Unlock()
		})
	}, nil
}

// PauseForApproval temporarily releases a running slot while waiting for human confirmation,
// returning a resume function that re-acquires a slot when the user responds.
func (g *BackgroundGate) PauseForApproval(ctx context.Context) (resume func() error) {
	if g == nil {
		return func() error { return nil }
	}
	g.mu.Lock()
	if g.active > 0 {
		g.active--
	}
	g.waitingHITL++
	g.cond.Signal()
	g.mu.Unlock()

	var once sync.Once
	return func() error {
		var retErr error
		once.Do(func() {
			stopCancel := context.AfterFunc(ctx, func() {
				g.mu.Lock()
				g.cond.Broadcast()
				g.mu.Unlock()
			})
			defer stopCancel()

			g.mu.Lock()
			if g.waitingHITL > 0 {
				g.waitingHITL--
			}
			for g.active >= g.maxSlots && ctx.Err() == nil {
				g.cond.Wait()
			}
			if ctx.Err() != nil {
				retErr = ctx.Err()
				g.mu.Unlock()
				return
			}
			g.active++
			g.mu.Unlock()
		})
		return retErr
	}
}

// Stats returns current (active, waitingHITL) slot counts.
func (g *BackgroundGate) Stats() (active int, waitingHITL int) {
	if g == nil {
		return 0, 0
	}
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.active, g.waitingHITL
}

// Notify queues a concise completion notice to be flushed after the coalescing window.
func (g *BackgroundGate) Notify(taskID, title, rawSummary string) {
	if g == nil {
		return
	}
	notice := BackgroundNotice{
		TaskID:    taskID,
		Title:     strings.TrimSpace(title),
		Summary:   ConciseTaskSummary(rawSummary),
		CreatedAt: time.Now().UnixMilli(),
	}
	g.mu.Lock()
	g.pending = append(g.pending, notice)
	if g.timer == nil {
		g.timer = time.AfterFunc(g.coalesceWindow, g.flush)
	}
	g.mu.Unlock()
}

func (g *BackgroundGate) flush() {
	g.mu.Lock()
	batch := g.pending
	g.pending = nil
	g.timer = nil
	cb := g.onFlush
	g.mu.Unlock()
	if len(batch) > 0 && cb != nil {
		cb(batch)
	}
}

// Close cancels any pending notification timer cleanly.
func (g *BackgroundGate) Close() {
	if g == nil {
		return
	}
	g.mu.Lock()
	if g.timer != nil {
		g.timer.Stop()
		g.timer = nil
	}
	g.pending = nil
	g.mu.Unlock()
}

// ConciseTaskSummary trims a verbose assistant output down to a calm, bounded single summary
// suitable for main timeline notifications.
func ConciseTaskSummary(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return "任务已完成"
	}
	// Prefer the first non-empty paragraph if multiple paragraphs exist.
	for _, para := range strings.Split(s, "\n\n") {
		p := strings.TrimSpace(para)
		if p != "" {
			s = p
			break
		}
	}
	if utf8.RuneCountInString(s) <= MaxConciseSummaryRunes {
		return s
	}
	runes := []rune(s)
	return strings.TrimSpace(string(runes[:MaxConciseSummaryRunes-1])) + "…"
}
