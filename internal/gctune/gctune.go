package gctune

import (
	"runtime"
	"runtime/debug"
	"runtime/metrics"
	"sync"
	"sync/atomic"
	"time"
)

const (
	// DefaultMinHeapFloorBytes prevents excessive GC/madvise churn when live heap is tiny
	// yet individual JSON/SSE payloads allocate several megabytes (Alma gctune / PM-197 lesson).
	DefaultMinHeapFloorBytes uint64 = 64 << 20 // 64 MiB
	// DefaultBaseMemLimitBytes is the baseline soft memory limit before adaptive floating.
	DefaultBaseMemLimitBytes uint64 = 512 << 20 // 512 MiB
	// DefaultMaxGOGC caps the dynamically computed GOGC percentage.
	DefaultMaxGOGC = 400
	// DefaultMinGOGC keeps GC responsive under steady heap growth.
	DefaultMinGOGC = 100
)

// Stats reports live telemetry from the adaptive GC tuner.
type Stats struct {
	Enabled         bool   `json:"enabled"`
	LiveHeapBytes   uint64 `json:"live_heap_bytes"`
	OtherMemBytes   uint64 `json:"other_mem_bytes"`
	EffectiveGOGC   int    `json:"effective_gogc"`
	MemoryLimitMB   uint64 `json:"memory_limit_mb"`
	IdleReleases    uint64 `json:"idle_releases"`
	TuneAdjustments uint64 `json:"tune_adjustments"`
}

// ComputeGOGC calculates an adaptive GOGC percentage that enforces minHeapFloor
// without allowing unbounded growth above maxGOGC.
func ComputeGOGC(liveBytes, minHeapFloor uint64) int {
	if liveBytes == 0 || minHeapFloor <= liveBytes {
		return DefaultMinGOGC
	}
	target := int(((minHeapFloor - liveBytes) * 100) / liveBytes)
	if target < DefaultMinGOGC {
		return DefaultMinGOGC
	}
	if target > DefaultMaxGOGC {
		return DefaultMaxGOGC
	}
	return target
}

// AdaptiveLimit computes a floating GOMEMLIMIT that never starves a large live workload
// (avoiding 300-550% CPU gcDrain thrashing observed under fixed low GOMEMLIMIT).
func AdaptiveLimit(baseLimit, liveBytes, otherBytes uint64) uint64 {
	headroom := liveBytes / 2
	const minHeadroom = 128 << 20 // 128 MiB
	if headroom < minHeadroom {
		headroom = minHeadroom
	}
	need := liveBytes + otherBytes + headroom
	// Round up to 32 MiB granularity.
	const step = 32 << 20
	need = ((need + step - 1) / step) * step
	if need < baseLimit {
		return baseLimit
	}
	return need
}

// Tuner runs lightweight periodic GC/GOMEMLIMIT tuning and idle OS memory reclamation.
type Tuner struct {
	minHeapFloor uint64
	baseLimit    uint64
	stopCh       chan struct{}
	doneCh       chan struct{}

	mu              sync.RWMutex
	lastLive        uint64
	lastOther       uint64
	lastGOGC        int
	lastLimitBytes  uint64
	idleReleases    atomic.Uint64
	tuneAdjustments atomic.Uint64
}

// Start launches the adaptive GC tuner goroutine. Call Stop() on graceful shutdown.
func Start(minHeapFloor, baseLimit uint64) *Tuner {
	if minHeapFloor == 0 {
		minHeapFloor = DefaultMinHeapFloorBytes
	}
	if baseLimit == 0 {
		baseLimit = DefaultBaseMemLimitBytes
	}
	t := &Tuner{
		minHeapFloor:   minHeapFloor,
		baseLimit:      baseLimit,
		stopCh:         make(chan struct{}),
		doneCh:         make(chan struct{}),
		lastGOGC:       DefaultMinGOGC,
		lastLimitBytes: baseLimit,
	}
	t.tuneOnce()
	go t.loop()
	return t
}

// Stop terminates the background tuner goroutine cleanly.
func (t *Tuner) Stop() {
	if t == nil {
		return
	}
	select {
	case <-t.stopCh:
	default:
		close(t.stopCh)
	}
	<-t.doneCh
}

// Stats returns the latest tuner telemetry snapshot.
func (t *Tuner) Stats() Stats {
	if t == nil {
		return Stats{Enabled: false}
	}
	t.mu.RLock()
	defer t.mu.RUnlock()
	return Stats{
		Enabled:         true,
		LiveHeapBytes:   t.lastLive,
		OtherMemBytes:   t.lastOther,
		EffectiveGOGC:   t.lastGOGC,
		MemoryLimitMB:   t.lastLimitBytes >> 20,
		IdleReleases:    t.idleReleases.Load(),
		TuneAdjustments: t.tuneAdjustments.Load(),
	}
}

func (t *Tuner) loop() {
	defer close(t.doneCh)
	ticker := time.NewTicker(5 * time.Second)
	defer ticker.Stop()

	var prevAlloc uint64
	var lastRelease time.Time
	for {
		select {
		case <-t.stopCh:
			return
		case <-ticker.C:
			curAlloc, slack := t.tuneOnce()
			delta := uint64(0)
			if curAlloc >= prevAlloc {
				delta = curAlloc - prevAlloc
			}
			prevAlloc = curAlloc
			now := time.Now()
			// Reclaim idle heap back to OS when quiet (< 1 MiB allocated in 5s and > 16 MiB slack)
			// or periodically every 60s when slack exceeds 64 MiB.
			if (delta < (1<<20) && slack > (16<<20) && now.Sub(lastRelease) >= 10*time.Second) ||
				(slack > (64<<20) && now.Sub(lastRelease) >= 60*time.Second) {
				runtime.GC()
				debug.FreeOSMemory()
				t.idleReleases.Add(1)
				lastRelease = now
			}
		}
	}
}

func (t *Tuner) tuneOnce() (totalAlloc uint64, slackBytes uint64) {
	samples := []metrics.Sample{
		{Name: "/gc/heap/live:bytes"},
		{Name: "/memory/classes/heap/released:bytes"},
		{Name: "/memory/classes/heap/free:bytes"},
		{Name: "/memory/classes/total:bytes"},
		{Name: "/gc/heap/allocs:bytes"},
	}
	metrics.Read(samples)

	live := sampleUint64(samples[0])
	heapFree := sampleUint64(samples[2])
	totalMem := sampleUint64(samples[3])
	totalAlloc = sampleUint64(samples[4])

	var other uint64
	if totalMem > live {
		other = totalMem - live
	}
	newGOGC := ComputeGOGC(live, t.minHeapFloor)
	newLimit := AdaptiveLimit(t.baseLimit, live, other)

	t.mu.Lock()
	if newGOGC != t.lastGOGC {
		debug.SetGCPercent(newGOGC)
		t.lastGOGC = newGOGC
		t.tuneAdjustments.Add(1)
	}
	if newLimit != t.lastLimitBytes {
		debug.SetMemoryLimit(int64(newLimit))
		t.lastLimitBytes = newLimit
		t.tuneAdjustments.Add(1)
	}
	t.lastLive = live
	t.lastOther = other
	t.mu.Unlock()

	return totalAlloc, heapFree
}

func sampleUint64(s metrics.Sample) uint64 {
	if s.Value.Kind() == metrics.KindUint64 {
		return s.Value.Uint64()
	}
	return 0
}
