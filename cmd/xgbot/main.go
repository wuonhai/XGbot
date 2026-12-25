package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
	_ "time/tzdata"

	"github.com/wuonhai/XGbot/internal/bunny"
	"github.com/wuonhai/XGbot/internal/gctune"
	"github.com/wuonhai/XGbot/internal/server"
	"github.com/wuonhai/XGbot/internal/simdaccel"
	"github.com/wuonhai/XGbot/internal/store"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "xgbot: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	args := os.Args[1:]
	if len(args) > 0 {
		switch args[0] {
		case "verify":
			return runVerify()
		case "bench-fts":
			n := 10_000
			if len(args) > 1 {
				if parsed, err := strconv.Atoi(args[1]); err == nil && parsed > 0 {
					n = parsed
				}
			}
			return runBenchFTS(n)
		case "bench-redact":
			n := 50_000
			if len(args) > 1 {
				if parsed, err := strconv.Atoi(args[1]); err == nil && parsed > 0 {
					n = parsed
				}
			}
			return runBenchRedact(n)
		case "bench-sse":
			n := 50_000
			if len(args) > 1 {
				if parsed, err := strconv.Atoi(args[1]); err == nil && parsed > 0 {
					n = parsed
				}
			}
			return runBenchSSE(n)
		case "grep":
			if len(args) < 2 {
				return fmt.Errorf("usage: xgbot grep <pattern> [dir]")
			}
			dir := "."
			if len(args) > 2 {
				dir = args[2]
			}
			matches, scanned := server.GrepWorkspaceAVX2(dir, args[1], 100)
			enc, _ := json.MarshalIndent(map[string]any{
				"isa":           simdaccel.ISAName(),
				"files_scanned": scanned,
				"match_count":   len(matches),
				"matches":       matches,
			}, "", "  ")
			fmt.Println(string(enc))
			return nil
		case "find":
			pat := ""
			dir := "."
			if len(args) > 1 {
				pat = args[1]
			}
			if len(args) > 2 {
				dir = args[2]
			}
			files := server.FindWorkspaceFiles(dir, pat, 200)
			enc, _ := json.MarshalIndent(map[string]any{
				"count": len(files),
				"files": files,
			}, "", "  ")
			fmt.Println(string(enc))
			return nil
		case "serve":
			// Strip optional "serve" subcommand for parity with Rust/Blood CLIs.
			os.Args = append([]string{os.Args[0]}, args[1:]...)
		}
	}

	cli, err := server.ParseCLIArgs()
	if err != nil {
		return err
	}
	if cli == nil {
		return nil
	}

	tuner := gctune.Start(0, 0)
	defer tuner.Stop()

	state, err := cli.IntoAppState()
	if err != nil {
		return err
	}
	defer state.Close()

	cfg := state.Config()
	activeModel := state.ActiveModel()
	toolsCount := len(state.BuildBaseTools())
	skillsCount := len(state.SkillsResult().Skills)
	addr := net.JoinHostPort(cli.Host, fmt.Sprintf("%d", cli.Port))

	listener, err := net.Listen("tcp", addr)
	if err != nil {
		return fmt.Errorf("listen %s: %w", addr, err)
	}

	webMode := "embedded"
	if cfg.WebDir != "" {
		webMode = fmt.Sprintf("disk (%s)", cfg.WebDir)
	}

	fmt.Printf(
		"xgbot listening on http://%s (provider=%s, model=%s, api=%s, simd=%s, bunny=always-on, tools=%d, skills=%d, web=%s, sessions_dir=%s)\n",
		listener.Addr().String(),
		activeModel.Provider,
		activeModel.ID,
		activeModel.API,
		simdaccel.ISAName(),
		toolsCount,
		skillsCount,
		webMode,
		cfg.SessionsDir,
	)

	srv := &http.Server{
		Handler:           server.NewHandler(state),
		ReadHeaderTimeout: 30 * time.Second,
		IdleTimeout:       120 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	errCh := make(chan error, 1)
	go func() {
		if serveErr := srv.Serve(listener); serveErr != nil && !errors.Is(serveErr, http.ErrServerClosed) {
			errCh <- serveErr
		}
		close(errCh)
	}()

	select {
	case <-ctx.Done():
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = srv.Shutdown(shutdownCtx)
		return nil
	case serveErr := <-errCh:
		return serveErr
	}
}

func runVerify() error {
	rep := bunny.RunAllFormalModels()
	enc, _ := json.MarshalIndent(rep, "", "  ")
	fmt.Println(string(enc))
	if !rep.AllPassed {
		return fmt.Errorf("formal verification failed")
	}
	return nil
}

func runBenchFTS(n int) error {
	tmpDir, err := os.MkdirTemp("", "xgbot-bench-fts-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmpDir)

	st, err := store.OpenStore(filepath.Join(tmpDir, "bench.db"))
	if err != nil {
		return err
	}
	defer st.Close()

	now := time.Now().UnixMilli()
	docs := make([]store.TranscriptDoc, n)
	for i := 0; i < n; i++ {
		content := fmt.Sprintf("Transcript record #%d discussing distributed architecture and latency budget %d", i, i%97)
		if i == n/2 {
			content = "CRITICAL DECISION: migrate legacy JSONL scanner to WAL SQLite with QUANTUM_NEEDLE_7777 and 数据库迁移禁止停机"
		}
		docs[i] = store.TranscriptDoc{
			MsgID:     fmt.Sprintf("m-%d", i),
			SessionID: fmt.Sprintf("s-%d", i%32),
			Role:      "user",
			Content:   content,
			CreatedMs: now - int64(n-i)*1000,
		}
	}

	t0 := time.Now()
	if err := st.BulkIndexTranscripts(docs); err != nil {
		return err
	}
	indexMs := float64(time.Since(t0).Microseconds()) / 1000.0

	const queries = 100
	t1 := time.Now()
	hitCount := 0
	for i := 0; i < queries; i++ {
		hits, err := st.SearchBunnyTranscripts(store.BunnySearchRequest{
			Query: "QUANTUM_NEEDLE_7777",
			Limit: 10,
			NowMs: now,
		})
		if err != nil {
			return err
		}
		hitCount += len(hits)
	}
	asciiAvgMs := float64(time.Since(t1).Microseconds()) / 1000.0 / float64(queries)

	t2 := time.Now()
	cjkHits := 0
	for i := 0; i < queries; i++ {
		hits, err := st.SearchBunnyTranscripts(store.BunnySearchRequest{
			Query: "数据库迁移",
			Limit: 10,
			NowMs: now,
		})
		if err != nil {
			return err
		}
		cjkHits += len(hits)
	}
	cjkAvgMs := float64(time.Since(t2).Microseconds()) / 1000.0 / float64(queries)

	enc, _ := json.MarshalIndent(map[string]any{
		"docs":         n,
		"isa":          simdaccel.ISAName(),
		"index_ms":     indexMs,
		"ascii_avg_ms": asciiAvgMs,
		"cjk_avg_ms":   cjkAvgMs,
		"ascii_hits":   hitCount / queries,
		"cjk_hits":     cjkHits / queries,
	}, "", "  ")
	fmt.Println(string(enc))
	return nil
}

func runBenchRedact(n int) error {
	clean := strings.Repeat("normal clean log payload without secrets for avx2 vector scanning ", 6)
	dirty := []byte("response header: Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload123456 and key=sk-proj-1234567890abcdefghijklmnop done")
	dst := make([]byte, 0, 256)

	t0 := time.Now()
	for i := 0; i < n; i++ {
		_ = simdaccel.RedactSecrets(clean, nil)
	}
	cleanMs := float64(time.Since(t0).Microseconds()) / 1000.0

	t1 := time.Now()
	for i := 0; i < n; i++ {
		dst, _ = simdaccel.RedactGenericAppend(dst[:0], dirty)
	}
	dirtyMs := float64(time.Since(t1).Microseconds()) / 1000.0

	enc, _ := json.MarshalIndent(map[string]any{
		"iterations":    n,
		"isa":           simdaccel.ISAName(),
		"clean_ms":      cleanMs,
		"dirty_ms":      dirtyMs,
		"total_ms":      cleanMs + dirtyMs,
		"sample_output": string(dst),
	}, "", "  ")
	fmt.Println(string(enc))
	return nil
}

func runBenchSSE(n int) error {
	line := []byte(`data: {"id":"cmpl-123","choices":[{"delta":{"reasoning_content":"analyzing step","content":"hello AVX2 world"}}]}`)
	t0 := time.Now()
	bytesOut := 0
	for i := 0; i < n; i++ {
		if p, done, ok := simdaccel.ParseSSEDataLine(line); ok && !done {
			c, r, _ := simdaccel.ExtractOpenAIDelta(p)
			bytesOut += len(c) + len(r)
		}
	}
	elapsedMs := float64(time.Since(t0).Microseconds()) / 1000.0
	enc, _ := json.MarshalIndent(map[string]any{
		"iterations": n,
		"isa":        simdaccel.ISAName(),
		"elapsed_ms": elapsedMs,
		"bytes_seen": bytesOut,
	}, "", "  ")
	fmt.Println(string(enc))
	return nil
}
