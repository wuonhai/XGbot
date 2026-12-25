package agent

import (
	"errors"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestReasoningLoopAndRunawayToolDetectors(t *testing.T) {
	// 1. Reasoning loop detector trips on verbatim repetition >= 4x over >= 4KB span.
	var rd ReasoningLoopDetector
	chunk := strings.Repeat("Let me reconsider the exact same step again and verify if it is correct. ", 4) // ~292 bytes
	tripped := false
	for i := 0; i < 30; i++ {
		if rd.Feed(chunk) {
			tripped = true
			break
		}
	}
	if !tripped {
		t.Fatal("expected ReasoningLoopDetector to trip on verbatim repetition")
	}

	// Normal varied reasoning must NOT trip.
	rd.Reset()
	for i := 0; i < 30; i++ {
		if rd.Feed(strings.Repeat("distinct reasoning token ", 10) + string(rune('A'+i%26)) + string(rune('a'+(i*7)%26))) {
			t.Fatalf("false positive on varied reasoning at iter %d", i)
		}
	}

	// 2. Runaway tool-input detector trips on periodic repeating argument JSON (>2048B).
	var td RunawayToolInputDetector
	toolTripped := false
	var unit string
	for i := 0; i < 150; i++ {
		if ok, u := td.Feed(`"item":"loop_value",`); ok {
			toolTripped = true
			unit = u
			break
		}
	}
	if !toolTripped || unit == "" {
		t.Fatalf("expected RunawayToolInputDetector to trip, got tripped=%v unit=%q", toolTripped, unit)
	}

	// 3. Alma invariant: abort messages MUST NOT be misclassified as retryable errors!
	if ai.IsRetryableError(errors.New(ReasoningLoopAbortMessage)) {
		t.Fatalf("ReasoningLoopAbortMessage was falsely classified as retryable")
	}
	if ai.IsRetryableError(errors.New(RunawayToolInputAbortMsg)) {
		t.Fatalf("RunawayToolInputAbortMsg was falsely classified as retryable")
	}
}
