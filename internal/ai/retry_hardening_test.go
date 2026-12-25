package ai

import (
	"errors"
	"net"
	"syscall"
	"testing"
	"time"
)

func TestAlmaRetryHardening(t *testing.T) {
	// 1. ECONNREFUSED and DNS NXDOMAIN must short-circuit immediately (cannotPass).
	if IsRetryableError(syscall.ECONNREFUSED) {
		t.Fatal("ECONNREFUSED must not be retried")
	}
	if IsRetryableError(&net.DNSError{Name: "no-such-host.invalid", IsNotFound: true}) {
		t.Fatal("DNS IsNotFound must not be retried")
	}

	// 2. Chinese quota exhaustion must not be retried.
	for _, msg := range []string{"API 错误：账户额度不足，请充值", "余额不足，无法继续调用", "配额已用尽"} {
		if IsRetryableError(errors.New(msg)) {
			t.Fatalf("Chinese quota error %q must not be retried", msg)
		}
	}

	// 3. Fireworks HTTP 400 "Floating point NaN" IS retryable.
	if !IsRetryableError(errors.New("400 Bad Request: Floating point NaN encountered")) {
		t.Fatal("Fireworks Floating point NaN should be retryable")
	}

	// 4. Retry-After > 60s triggers fail-fast.
	if fast, d := ShouldFailFastRetryAfter("180", 60*time.Second); !fast || d != 180*time.Second {
		t.Fatalf("expected Retry-After=180 to fail fast, got fast=%v d=%v", fast, d)
	}
	if fast, _ := ShouldFailFastRetryAfter("15", 60*time.Second); fast {
		t.Fatal("Retry-After=15 should not fail fast")
	}
}
