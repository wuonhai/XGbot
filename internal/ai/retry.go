package ai

import (
	"context"
	"errors"
	"io"
	"math"
	"math/rand/v2"
	"net"
	"net/http"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// Default retry and timeout tuning constants.
const (
	DefaultMaxRetries       = 5
	DefaultSSEIdleTimeoutMs = 300_000

	DeepSeekRetryBaseDelayMs = 500
	DeepSeekRetryMaxDelayMs  = 10_000
	DefaultRetryBaseDelayMs  = 1_000
	DefaultRetryMaxDelayMs   = 60_000
	RetryJitterRatio         = 0.10
)

var nonRetryableLimitPattern = regexp.MustCompile(`(?i)(?:` + strings.Join([]string{
	`GoUsageLimitError`,
	`FreeUsageLimitError`,
	`Monthly usage limit reached`,
	`available balance`,
	`insufficient balance`,
	`insufficient_quota`,
	`out of budget`,
	`quota exceeded`,
	`billing`,
	`invalid_api_key`,
	`authentication_error`,
	`unauthorized`,
	`permission_error`,
	`payment required`,
	`subscription_sharing_usage_limit_exceeded`,
	`subscription_sharing_workplace_individual_usage_limit_exceeded`,
	`"code"\s*:\s*"?1308(?:$|[^0-9])`,
	`reached (?:your monthly|today's) .*?(?:allowance|limit)`,
	`额度不足`,
	`余额不足`,
	`配额已用尽`,
	`超出配额`,
	`已达(?:使用)?上限`,
}, "|") + `)`)

var retryableErrorPattern = regexp.MustCompile(`(?i)(?:` + strings.Join([]string{
	`overloaded`,
	`server_busy`,
	`servers are currently busy`,
	`currently experiencing high demand`,
	`model is at capacity`,
	`admission ceiling`,
	`rate.?limit`,
	`too many requests`,
	`^throttling error:`,
	`rate increased too quickly`,
	`(?:^|[^a-z0-9])(?:408|429|500|502|503|504|52[0-9])(?:$|[^a-z0-9])`,
	`service.?(?:is.?)?(?:temporarily.?)?unavailable`,
	`provider.?(?:is.?)?temporarily.?unavailable`,
	`server.?error`,
	`internal.?error`,
	`provider.?returned.?(?:an.?)?error`,
	`"type"\s*:\s*"api_error"`,
	`upstream.?request.?failed`,
	`upstream_stream_read_error`,
	`stream was interrupted`,
	`http/?2 stream failed`,
	`upstream.?sse.?stream.?failed`,
	`network.?error`,
	`connection.?error`,
	`connection.?lost`,
	`connection.?closed`,
	`connection reset`,
	`other side closed`,
	`fetch failed`,
	`(?:^|[^a-z0-9_])(?:ECONNRESET|ECONNABORTED|ETIMEDOUT|EPIPE)(?:$|[^a-z0-9_])`,
	`socket hang up`,
	`timed? out`,
	`timeout`,
	`sse stream idle timeout`,
	`stream ended before message_stop`,
	`stream ended before a terminal response event`,
	`stream ended without`,
	`stream disconnected before completion`,
	`returned an empty response`,
	`broken pipe`,
	`unexpected eof`,
	`tls handshake`,
	`handshake eof`,
	`http2 error`,
	`goaway`,
	`please retry your request`,
	`try your request again`,
	`ResourceExhausted`,
	`Floating point NaN`,
}, "|") + `)`)

// IsRetryableStatus reports whether an HTTP status code is transient and safe to retry.
// Auth (401) and billing/balance (402) errors are never retried.
func IsRetryableStatus(status int) bool {
	if status == http.StatusUnauthorized || status == http.StatusPaymentRequired {
		return false
	}
	switch status {
	case http.StatusRequestTimeout, // 408
		http.StatusConflict,        // 409
		http.StatusTooManyRequests: // 429
		return true
	}
	return status >= 500
}

// CannotPassRetry reports whether err is structurally unrecoverable (ECONNREFUSED, DNS NXDOMAIN,
// or EN/ZH billing/quota exhaustion) and must fail fast without wasting backoff retries
// (Alma server-go/ai/retry.go pattern).
func CannotPassRetry(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, syscall.ECONNREFUSED) {
		return true
	}
	var dnsErr *net.DNSError
	if errors.As(err, &dnsErr) && dnsErr.IsNotFound {
		return true
	}
	msg := err.Error()
	if msg != "" && nonRetryableLimitPattern.MatchString(msg) {
		return true
	}
	return false
}

// ShouldFailFastRetryAfter reports whether a Retry-After header demands waiting longer than
// maxWait (default 60s), in which case callers should fail fast and surface the reset time.
func ShouldFailFastRetryAfter(retryAfter string, maxWait time.Duration) (bool, time.Duration) {
	if maxWait <= 0 {
		maxWait = time.Duration(DefaultRetryMaxDelayMs) * time.Millisecond
	}
	trimmed := strings.TrimSpace(retryAfter)
	if trimmed == "" {
		return false, 0
	}
	if secs, err := strconv.ParseFloat(trimmed, 64); err == nil && !math.IsNaN(secs) && !math.IsInf(secs, 0) {
		d := time.Duration(math.Round(math.Max(0, secs*1000.0))) * time.Millisecond
		return d > maxWait, d
	}
	if dt, err := http.ParseTime(trimmed); err == nil {
		d := time.Until(dt)
		return d > maxWait, d
	}
	return false, 0
}

// IsRetryableError reports whether an error represents a transient transport, stream,
// or upstream failure safe to retry.
func IsRetryableError(err error) bool {
	if err == nil || CannotPassRetry(err) {
		return false
	}
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		return true
	}
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Timeout() {
		return true
	}

	msg := err.Error()
	if msg == "" {
		return false
	}
	return retryableErrorPattern.MatchString(msg)
}

// RetryDelay computes the backoff delay for a 1-indexed retry attempt, honoring an optional
// HTTP Retry-After header (seconds or HTTP-date) and DeepSeek vs standard backoff bounds.
func RetryDelay(attempt int, retryAfter string, deepseek bool) time.Duration {
	maxDelayMs := float64(DefaultRetryMaxDelayMs)
	baseDelayMs := float64(DefaultRetryBaseDelayMs)
	if deepseek {
		baseDelayMs = float64(DeepSeekRetryBaseDelayMs)
		maxDelayMs = float64(DeepSeekRetryMaxDelayMs)
	}

	if trimmed := strings.TrimSpace(retryAfter); trimmed != "" {
		if secs, err := strconv.ParseFloat(trimmed, 64); err == nil && !math.IsNaN(secs) && !math.IsInf(secs, 0) {
			ms := math.Max(0, secs*1000.0)
			if ms > maxDelayMs {
				ms = maxDelayMs
			}
			return time.Duration(math.Round(ms)) * time.Millisecond
		}
		if dt, err := http.ParseTime(trimmed); err == nil {
			diff := time.Until(dt)
			if diff < 0 {
				return 0
			}
			maxDur := time.Duration(maxDelayMs) * time.Millisecond
			if diff > maxDur {
				return maxDur
			}
			return diff
		}
	}

	if attempt < 1 {
		attempt = 1
	}
	exp := min(attempt-1, 20)
	base := baseDelayMs * math.Pow(2, float64(exp))
	if base > maxDelayMs {
		base = maxDelayMs
	}
	jitterUnit := rand.Float64()*2.0 - 1.0 // [-1.0, 1.0]
	jittered := base * (1.0 + jitterUnit*RetryJitterRatio)
	if jittered < 0 {
		jittered = 0
	}
	return time.Duration(math.Round(jittered)) * time.Millisecond
}

func resolveMaxRetries(opts *StreamOptions) int {
	if opts == nil {
		return DefaultMaxRetries
	}
	if opts.MaxRetries < 0 {
		return 0
	}
	if opts.MaxRetries == 0 {
		return DefaultMaxRetries
	}
	return opts.MaxRetries
}

func extractRetryAfterHeader(h http.Header) string {
	if h == nil {
		return ""
	}
	if rawMs := strings.TrimSpace(h.Get("Retry-After-Ms")); rawMs != "" {
		if ms, err := strconv.ParseFloat(rawMs, 64); err == nil && !math.IsNaN(ms) && !math.IsInf(ms, 0) && ms >= 0 {
			return strconv.FormatFloat(ms/1000.0, 'f', 6, 64)
		}
	}
	return h.Get("Retry-After")
}

func resolveSSEIdleTimeout(opts *StreamOptions) time.Duration {
	if opts != nil && opts.SSEIdleTimeout > 0 {
		return time.Duration(opts.SSEIdleTimeout) * time.Millisecond
	}
	return time.Duration(DefaultSSEIdleTimeoutMs) * time.Millisecond
}

func sleepWithContext(ctx context.Context, d time.Duration) error {
	if d <= 0 {
		return ctx.Err()
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-t.C:
		return nil
	}
}

func defaultHTTPClient() *http.Client {
	transport := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: (&net.Dialer{
			Timeout:   30 * time.Second,
			KeepAlive: 30 * time.Second,
		}).DialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          100,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   15 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}
	return &http.Client{Transport: transport}
}

// idleTimeoutReader wraps a response body and enforces a per-read idle timeout and context
// cancellation by closing the underlying ReadCloser when the watchdog fires.
type idleTimeoutReader struct {
	ctx     context.Context
	rc      io.ReadCloser
	timeout time.Duration
}

func (r *idleTimeoutReader) Read(p []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		_ = r.rc.Close()
		return 0, err
	}
	if r.timeout <= 0 {
		return r.rc.Read(p)
	}

	type readResult struct {
		n   int
		err error
	}
	ch := make(chan readResult, 1)
	go func() {
		n, err := r.rc.Read(p)
		ch <- readResult{n: n, err: err}
	}()

	timer := time.NewTimer(r.timeout)
	defer timer.Stop()

	select {
	case res := <-ch:
		return res.n, res.err
	case <-r.ctx.Done():
		_ = r.rc.Close()
		return 0, r.ctx.Err()
	case <-timer.C:
		_ = r.rc.Close()
		return 0, errors.New("SSE stream idle timeout")
	}
}
