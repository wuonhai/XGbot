package agent

import (
	"strings"

	"github.com/wuonhai/XGbot/internal/simdaccel"
)

const (
	// ReasoningLoopWindowBytes is the sliding tail window inspected for verbatim reasoning loops.
	ReasoningLoopWindowBytes = 32 * 1024
	// ReasoningLoopNeedleBytes is the trailing suffix searched inside the window.
	ReasoningLoopNeedleBytes = 200
	// ReasoningLoopCheckIntervalBytes amortizes checks every 512 bytes streamed.
	ReasoningLoopCheckIntervalBytes = 512
	// ReasoningLoopMinSpanBytes requires repetition across at least 4000 bytes.
	ReasoningLoopMinSpanBytes = 4000
	// ReasoningLoopMinRepeats requires at least 4 verbatim occurrences.
	ReasoningLoopMinRepeats = 4

	// RunawayToolWindowBytes is the tail window scanned for periodic runaway tool arguments.
	RunawayToolWindowBytes = 16 * 1024
	// RunawayToolCheckIntervalBytes checks every 1024 bytes of tool input delta.
	RunawayToolCheckIntervalBytes = 1024
	// RunawayToolMaxPeriod is the maximum repeating byte period checked.
	RunawayToolMaxPeriod = 256
	// RunawayToolMinSpan requires at least 2048 bytes of unbroken periodic repetition.
	RunawayToolMinSpan = 2048
)

// Digit-free, network-word-free terminal messages (Alma runlimits/reasoningloop invariant):
// Never contain digits or words like "timeout"/"connection"/"error" so regex retry classifiers
// cannot mistake a loop-abort for an HTTP 500 or transient transport failure!
const (
	ReasoningLoopAbortMessage  = "Stopped generation because reasoning entered a verbatim repetition cycle."
	RunawayToolInputAbortMsg   = "Stopped tool argument generation because output entered a repeating token cycle."
)

// ReasoningLoopDetector detects silent infinite verbatim thinking loops during streaming
// using Go 1.28 AVX2 simdaccel.IndexLiteral.
type ReasoningLoopDetector struct {
	buf       []byte
	sinceLast int
	tripped   bool
}

// Feed appends a streaming reasoning delta and returns true if a verbatim repetition loop is detected.
func (d *ReasoningLoopDetector) Feed(delta string) bool {
	if d.tripped || len(delta) == 0 {
		return d.tripped
	}
	d.buf = append(d.buf, delta...)
	if len(d.buf) > ReasoningLoopWindowBytes {
		excess := len(d.buf) - ReasoningLoopWindowBytes
		copy(d.buf, d.buf[excess:])
		d.buf = d.buf[:ReasoningLoopWindowBytes]
	}
	d.sinceLast += len(delta)
	if d.sinceLast < ReasoningLoopCheckIntervalBytes || len(d.buf) < ReasoningLoopMinSpanBytes {
		return false
	}
	d.sinceLast = 0

	needle := d.buf[len(d.buf)-ReasoningLoopNeedleBytes:]
	if len(strings.TrimSpace(string(needle))) < 20 {
		return false
	}
	first := -1
	last := -1
	count := 0
	pos := 0
	for pos+len(needle) <= len(d.buf) {
		rel := simdaccel.IndexLiteral(d.buf[pos:], needle)
		if rel < 0 {
			break
		}
		abs := pos + rel
		if first < 0 {
			first = abs
		}
		last = abs
		count++
		pos = abs + len(needle)
	}
	if count >= ReasoningLoopMinRepeats && (last-first)+len(needle) >= ReasoningLoopMinSpanBytes {
		d.tripped = true
		return true
	}
	return false
}

// Reset clears the detector for the next step.
func (d *ReasoningLoopDetector) Reset() {
	d.buf = d.buf[:0]
	d.sinceLast = 0
	d.tripped = false
}

// RunawayToolInputDetector detects degenerate periodic token repetition in streaming tool arguments
// (Alma runaway-tool-input pattern) before wasting the model's entire max output token budget.
type RunawayToolInputDetector struct {
	buf       []byte
	sinceLast int
	tripped   bool
	unit      string
}

// Feed appends a streaming tool-input delta. Returns (tripped, repeatingUnit).
func (d *RunawayToolInputDetector) Feed(delta string) (bool, string) {
	if d.tripped {
		return true, d.unit
	}
	if len(delta) == 0 {
		return false, ""
	}
	d.buf = append(d.buf, delta...)
	if len(d.buf) > RunawayToolWindowBytes {
		excess := len(d.buf) - RunawayToolWindowBytes
		copy(d.buf, d.buf[excess:])
		d.buf = d.buf[:RunawayToolWindowBytes]
	}
	d.sinceLast += len(delta)
	if d.sinceLast < RunawayToolCheckIntervalBytes || len(d.buf) < RunawayToolMinSpan {
		return false, ""
	}
	d.sinceLast = 0

	n := len(d.buf)
	tail := d.buf[n-RunawayToolMinSpan:]
	for p := 1; p <= RunawayToolMaxPeriod; p++ {
		if p*4 > len(tail) {
			break
		}
		ok := true
		// Check periodic invariant tail[i] == tail[i-p] across the full 2048-byte tail.
		for i := len(tail) - 1; i >= p; i-- {
			if tail[i] != tail[i-p] {
				ok = false
				break
			}
		}
		if ok {
			d.tripped = true
			d.unit = readableUnit(string(tail[len(tail)-p:]))
			return true, d.unit
		}
	}
	return false, ""
}

// Reset clears the detector for the next tool call.
func (d *RunawayToolInputDetector) Reset() {
	d.buf = d.buf[:0]
	d.sinceLast = 0
	d.tripped = false
	d.unit = ""
}

func readableUnit(u string) string {
	trimmed := strings.TrimSpace(u)
	if len(trimmed) > 80 {
		return trimmed[:80] + "..."
	}
	return trimmed
}
