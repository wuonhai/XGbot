package gctune

import "testing"

func TestComputeGOGCAndAdaptiveLimit(t *testing.T) {
	// Tiny live heap (8 MiB) with 64 MiB floor -> caps at DefaultMaxGOGC (400).
	if got := ComputeGOGC(8<<20, 64<<20); got != DefaultMaxGOGC {
		t.Fatalf("expected capped GOGC=%d for small heap, got %d", DefaultMaxGOGC, got)
	}
	// Large live heap (128 MiB) above floor -> stays at DefaultMinGOGC (100).
	if got := ComputeGOGC(128<<20, 64<<20); got != DefaultMinGOGC {
		t.Fatalf("expected min GOGC=%d for large heap, got %d", DefaultMinGOGC, got)
	}

	// AdaptiveLimit must float upward when live+other exceeds baseLimit (512 MiB).
	if got := AdaptiveLimit(512<<20, 40<<20, 20<<20); got != 512<<20 {
		t.Fatalf("expected base limit 512 MiB for small heap, got %d MiB", got>>20)
	}
	if got := AdaptiveLimit(512<<20, 600<<20, 100<<20); got < 1000<<20 {
		t.Fatalf("expected floating limit >= 1000 MiB for 600 MiB live heap, got %d MiB", got>>20)
	}
}

func TestTunerStartStopAndStats(t *testing.T) {
	tuner := Start(DefaultMinHeapFloorBytes, DefaultBaseMemLimitBytes)
	st := tuner.Stats()
	if !st.Enabled || st.MemoryLimitMB < 512 || st.EffectiveGOGC < DefaultMinGOGC {
		t.Fatalf("unexpected tuner stats: %+v", st)
	}
	tuner.Stop()
	tuner.Stop() // idempotent
}
