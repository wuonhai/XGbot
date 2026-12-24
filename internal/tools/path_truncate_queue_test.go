package tools

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"
)

func TestPathNormalizeUnicodeSpaces(t *testing.T) {
	in := "hello\u00A0world\u2002foo\u202Fbar\u3000baz"
	got := NormalizeUnicodeSpaces(in)
	want := "hello world foo bar baz"
	if got != want {
		t.Fatalf("NormalizeUnicodeSpaces(%q) = %q, want %q", in, got, want)
	}
}

func TestPathNormalizeMSYSPath(t *testing.T) {
	tempDir := `C:\Users\alice\AppData\Local\Temp`
	cases := []struct {
		in   string
		want string
	}{
		{"/c/Users/alice/foo.txt", `C:\Users\alice\foo.txt`},
		{"/C/src/main.go", `C:\src\main.go`},
		{"/d", `D:\`},
		{"/d/", `D:\`},
		{"/mnt/e/work/a.go", `E:\work\a.go`},
		{"/cygdrive/f/proj/b.go", `F:\proj\b.go`},
		{"/tmp", tempDir},
		{"/tmp/", tempDir},
		{"/tmp/sub/file.log", tempDir + `\sub\file.log`},
		// Untouched cases
		{`C:\Users\alice\foo.txt`, `C:\Users\alice\foo.txt`},
		{"//server/share/file", "//server/share/file"},
		{"/usr/bin/env", "/usr/bin/env"},
		{"relative/path.go", "relative/path.go"},
	}
	for _, tc := range cases {
		got := NormalizeMSYSPath(tc.in, tempDir)
		if got != tc.want {
			t.Errorf("NormalizeMSYSPath(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestPathExpandAndResolveToCWD(t *testing.T) {
	home := homeDir()
	if home == "" {
		t.Skip("no home dir in environment")
	}

	if got := ExpandPath("~"); got != home {
		t.Errorf("ExpandPath(~) = %q, want %q", got, home)
	}
	wantSub := filepath.Join(home, "docs", "a.txt")
	if got := ExpandPath("~/docs/a.txt"); filepath.Clean(got) != filepath.Clean(wantSub) {
		t.Errorf("ExpandPath(~/docs/a.txt) = %q, want %q", got, wantSub)
	}

	tmp := t.TempDir()
	gotRel := ResolveToCWD(tmp, "sub/../file.txt")
	wantRel := filepath.Join(tmp, "file.txt")
	if gotRel != wantRel {
		t.Errorf("ResolveToCWD(%q, sub/../file.txt) = %q, want %q", tmp, gotRel, wantRel)
	}

	if runtime.GOOS == "windows" {
		if got := ResolveToCWD(tmp, "/c/Windows/System32"); got != `C:\Windows\System32` {
			t.Errorf("ResolveToCWD MSYS = %q, want C:\\Windows\\System32", got)
		}
	}
}

func TestPathComparisonKey(t *testing.T) {
	tmp := t.TempDir()
	p1 := filepath.Join(tmp, "Alpha", "File.TXT")
	p2 := filepath.Join(tmp, "alpha", "file.txt")

	k1 := ComparisonKey(p1)
	k2 := ComparisonKey(p2)
	if runtime.GOOS == "windows" {
		if k1 != k2 {
			t.Errorf("expected case-insensitive ComparisonKey on Windows: %q vs %q", k1, k2)
		}
		kExt := ComparisonKey(`\\?\` + p1)
		if kExt != k1 {
			t.Errorf("expected \\\\?\\ prefix stripped: %q vs %q", kExt, k1)
		}
	} else {
		if k1 == k2 {
			t.Errorf("expected case-sensitive ComparisonKey on Unix: %q vs %q", k1, k2)
		}
	}
}

func TestPathReadCandidatesUnicodeSpace(t *testing.T) {
	tmp := t.TempDir()
	target := filepath.Join(tmp, "hello world.txt")
	if err := os.WriteFile(target, []byte("ok"), 0o644); err != nil {
		t.Fatal(err)
	}
	got := ResolveReadPath(tmp, "hello\u00A0world.txt")
	if ComparisonKey(got) != ComparisonKey(target) {
		t.Fatalf("ResolveReadPath with NBSP = %q, want %q", got, target)
	}
}

func TestTruncateHeadAndTailUTF8Safe(t *testing.T) {
	if got := FormatSize(512); got != "512B" {
		t.Errorf("FormatSize(512) = %q", got)
	}
	if got := FormatSize(50 * 1024); got != "50.0KB" {
		t.Errorf("FormatSize(50KB) = %q", got)
	}
	if got := FormatSize(2 * 1024 * 1024); got != "2.0MB" {
		t.Errorf("FormatSize(2MB) = %q", got)
	}

	// Head truncation by lines
	lines := make([]string, 10)
	for i := range lines {
		lines[i] = "line-" + string(rune('a'+i))
	}
	text := strings.Join(lines, "\n")
	res := TruncateHead(text, 3, DefaultMaxBytes)
	if !res.Truncated || res.TruncatedBy != TruncatedByLines || res.OutputLines != 3 || res.TotalLines != 10 {
		t.Fatalf("unexpected head line truncation: %+v", res)
	}
	if res.Content != "line-a\nline-b\nline-c" {
		t.Fatalf("unexpected content: %q", res.Content)
	}

	// Head first line exceeds byte limit
	bigFirst := strings.Repeat("你", 40) // 120 bytes
	resFirst := TruncateHead(bigFirst+"\nsecond", 10, 20)
	if !resFirst.Truncated || !resFirst.FirstLineExceedsLimit || resFirst.Content != "" {
		t.Fatalf("expected FirstLineExceedsLimit, got %+v", resFirst)
	}

	// Tail truncation with multibyte CJK / emoji partial line
	emojiLine := strings.Repeat("🚀中文", 30)
	tailRes := TruncateTail(emojiLine, 10, 25)
	if !tailRes.Truncated || !tailRes.LastLinePartial || tailRes.TruncatedBy != TruncatedByBytes {
		t.Fatalf("unexpected tail partial result: %+v", tailRes)
	}
	if !utf8.ValidString(tailRes.Content) {
		t.Fatalf("tail truncated content is not valid UTF-8: %q", tailRes.Content)
	}
	if len(tailRes.Content) > 25 {
		t.Fatalf("tail content exceeded maxBytes: len=%d", len(tailRes.Content))
	}

	// TruncateLine with surrogate-pair emoji
	longLine := strings.Repeat("🔥", 20) // 40 UTF-16 code units
	truncLine, wasTrunc := TruncateLine(longLine, 5)
	if !wasTrunc || !utf8.ValidString(truncLine) {
		t.Fatalf("TruncateLine failed: %q (wasTrunc=%v)", truncLine, wasTrunc)
	}
	// 5 UTF-16 units fits 2 emojis (4 units), not 3 (6 units)
	if truncLine != "🔥🔥... [truncated]" {
		t.Fatalf("TruncateLine = %q, want 2 emojis + suffix", truncLine)
	}
}

func TestFileMutationQueueSerializationAndParallelism(t *testing.T) {
	q := NewFileMutationQueue()
	tmp := t.TempDir()
	fileA := filepath.Join(tmp, "a.txt")
	fileB := filepath.Join(tmp, "b.txt")

	// 1. Same file executes strictly serially in FIFO order.
	var activeSame atomic.Int32
	var maxActiveSame atomic.Int32
	var order []int
	var orderMu sync.Mutex
	var wg sync.WaitGroup

	startedFirst := make(chan struct{})
	for i := 0; i < 4; i++ {
		idx := i
		wg.Add(1)
		go func() {
			defer wg.Done()
			if idx > 0 {
				<-startedFirst
				time.Sleep(time.Duration(idx) * 5 * time.Millisecond)
			}
			_ = q.WithQueue(fileA, func() error {
				if idx == 0 {
					close(startedFirst)
				}
				cur := activeSame.Add(1)
				for {
					prev := maxActiveSame.Load()
					if cur <= prev || maxActiveSame.CompareAndSwap(prev, cur) {
						break
					}
				}
				time.Sleep(15 * time.Millisecond)
				orderMu.Lock()
				order = append(order, idx)
				orderMu.Unlock()
				activeSame.Add(-1)
				return nil
			})
		}()
	}
	wg.Wait()
	if maxActiveSame.Load() != 1 {
		t.Fatalf("same-file mutations overlapped: maxActive=%d", maxActiveSame.Load())
	}
	if len(order) != 4 || order[0] != 0 {
		t.Fatalf("unexpected execution order: %v", order)
	}

	// 2. Disjoint files run concurrently (rendezvous inside callbacks proves overlap).
	enteredA := make(chan struct{})
	enteredB := make(chan struct{})
	errCh := make(chan error, 2)

	go func() {
		errCh <- q.WithQueue(fileA, func() error {
			close(enteredA)
			select {
			case <-enteredB:
				return nil
			case <-time.After(2 * time.Second):
				return os.ErrDeadlineExceeded
			}
		})
	}()
	go func() {
		errCh <- q.WithQueue(fileB, func() error {
			close(enteredB)
			select {
			case <-enteredA:
				return nil
			case <-time.After(2 * time.Second):
				return os.ErrDeadlineExceeded
			}
		})
	}()

	for i := 0; i < 2; i++ {
		if err := <-errCh; err != nil {
			t.Fatalf("disjoint files did not execute concurrently: %v", err)
		}
	}
}
