package userwait

import (
	"sync"
	"time"
)

// Tracker tracks reference-counted human-in-the-loop wait intervals per session
// so tool timeouts, stream inactivity watchdogs, and turn time budgets pause
// whenever an approval or ask_user card is awaiting human action (Alma userwait pattern).
type Tracker struct {
	mu          sync.Mutex
	activeCount map[string]int
	waitStart   map[string]time.Time
	totalPaused map[string]time.Duration
	waiters     map[string][]chan struct{}
}

// NewTracker constructs an empty pause-aware wait tracker.
func NewTracker() *Tracker {
	return &Tracker{
		activeCount: make(map[string]int),
		waitStart:   make(map[string]time.Time),
		totalPaused: make(map[string]time.Duration),
		waiters:     make(map[string][]chan struct{}),
	}
}

// Begin marks the start of a human wait on sessionID and returns an idempotent end function.
func (t *Tracker) Begin(sessionID string) func() {
	if t == nil || sessionID == "" {
		return func() {}
	}
	t.mu.Lock()
	if t.activeCount[sessionID] == 0 {
		t.waitStart[sessionID] = time.Now()
	}
	t.activeCount[sessionID]++
	t.notifyLocked(sessionID)
	t.mu.Unlock()

	var once sync.Once
	return func() {
		once.Do(func() {
			t.mu.Lock()
			if t.activeCount[sessionID] > 0 {
				t.activeCount[sessionID]--
				if t.activeCount[sessionID] == 0 {
					if started, ok := t.waitStart[sessionID]; ok {
						t.totalPaused[sessionID] += time.Since(started)
						delete(t.waitStart, sessionID)
					}
					delete(t.activeCount, sessionID)
				}
			}
			t.notifyLocked(sessionID)
			t.mu.Unlock()
		})
	}
}

func (t *Tracker) notifyLocked(sessionID string) {
	if list := t.waiters[sessionID]; len(list) > 0 {
		for _, ch := range list {
			close(ch)
		}
		delete(t.waiters, sessionID)
	}
}

// IsWaiting reports whether sessionID currently has at least one active human wait.
func (t *Tracker) IsWaiting(sessionID string) bool {
	if t == nil || sessionID == "" {
		return false
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	return t.activeCount[sessionID] > 0
}

// ActiveCount returns the total number of sessions currently paused awaiting human input.
func (t *Tracker) ActiveCount() int {
	if t == nil {
		return 0
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	return len(t.activeCount)
}

// PausedDuration returns the total cumulative human-wait duration recorded for sessionID.
func (t *Tracker) PausedDuration(sessionID string) time.Duration {
	if t == nil || sessionID == "" {
		return 0
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	d := t.totalPaused[sessionID]
	if started, ok := t.waitStart[sessionID]; ok {
		d += time.Since(started)
	}
	return d
}

// ActiveElapsed returns wall elapsed time since start minus time spent waiting on the user.
func (t *Tracker) ActiveElapsed(sessionID string, start time.Time, pausedAtStart time.Duration) time.Duration {
	wall := time.Since(start)
	paused := t.PausedDuration(sessionID) - pausedAtStart
	if paused < 0 {
		paused = 0
	}
	active := wall - paused
	if active < 0 {
		return 0
	}
	return active
}

func (t *Tracker) stateChangeChan(sessionID string) (waiting bool, ch <-chan struct{}) {
	t.mu.Lock()
	defer t.mu.Unlock()
	c := make(chan struct{})
	t.waiters[sessionID] = append(t.waiters[sessionID], c)
	return t.activeCount[sessionID] > 0, c
}

// AfterActive invokes fn after d of *active* (non-user-waiting) time on sessionID.
// Returns a stop function that cancels the timer cleanly.
func (t *Tracker) AfterActive(sessionID string, d time.Duration, fn func()) func() {
	stopCh := make(chan struct{})
	var stopOnce sync.Once
	stop := func() {
		stopOnce.Do(func() { close(stopCh) })
	}
	if t == nil || sessionID == "" {
		timer := time.AfterFunc(d, func() {
			select {
			case <-stopCh:
			default:
				fn()
			}
		})
		return func() {
			stop()
			timer.Stop()
		}
	}

	go func() {
		remaining := d
		for remaining > 0 {
			waiting, changed := t.stateChangeChan(sessionID)
			if waiting {
				select {
				case <-stopCh:
					return
				case <-changed:
					continue
				}
			}
			tickStart := time.Now()
			timer := time.NewTimer(remaining)
			select {
			case <-stopCh:
				timer.Stop()
				return
			case <-timer.C:
				// Double-check we didn't enter wait right as timer fired.
				if !t.IsWaiting(sessionID) {
					fn()
					return
				}
				remaining = time.Millisecond
			case <-changed:
				timer.Stop()
				remaining -= time.Since(tickStart)
				if remaining <= 0 {
					remaining = time.Millisecond
				}
			}
		}
	}()
	return stop
}
