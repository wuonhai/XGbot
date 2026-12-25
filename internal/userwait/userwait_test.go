package userwait

import (
	"sync/atomic"
	"testing"
	"time"
)

func TestTrackerPausesActiveClockDuringHumanWait(t *testing.T) {
	tr := NewTracker()
	var fired atomic.Bool

	// Start a 120ms active timer.
	stop := tr.AfterActive("sess-1", 120*time.Millisecond, func() {
		fired.Store(true)
	})
	defer stop()

	// After 30ms active, enter human wait for 180ms (longer than total 120ms budget!).
	time.Sleep(30 * time.Millisecond)
	endWait := tr.Begin("sess-1")
	if !tr.IsWaiting("sess-1") || tr.ActiveCount() != 1 {
		t.Fatalf("expected active wait on sess-1")
	}
	time.Sleep(180 * time.Millisecond)
	if fired.Load() {
		t.Fatal("AfterActive fired while paused on human approval wait!")
	}

	// End wait -> remaining ~90ms active time should fire cleanly.
	endWait()
	endWait() // idempotent
	if tr.IsWaiting("sess-1") {
		t.Fatal("expected wait cleared after endWait")
	}
	time.Sleep(160 * time.Millisecond)
	if !fired.Load() {
		t.Fatal("expected AfterActive to fire after active time resumed")
	}
	if tr.PausedDuration("sess-1") < 150*time.Millisecond {
		t.Fatalf("expected paused duration >= 150ms, got %v", tr.PausedDuration("sess-1"))
	}
}
