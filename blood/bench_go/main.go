package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"time"

	"github.com/wuonhai/XGbot/internal/server"
	"github.com/wuonhai/XGbot/internal/tools"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: bench_go <transcripts|redact|sse|grep|find> ...")
		os.Exit(2)
	}
	cmd := os.Args[1]
	switch cmd {
	case "transcripts":
		numDocs, _ := strconv.Atoi(os.Args[2])
		query := os.Args[3]
		iters, _ := strconv.Atoi(os.Args[4])
		runTranscripts(numDocs, query, iters)
	case "redact":
		iters, _ := strconv.Atoi(os.Args[2])
		runRedact(iters)
	case "sse":
		iters, _ := strconv.Atoi(os.Args[2])
		runSSE(iters)
	case "grep":
		pattern := os.Args[2]
		dir := os.Args[3]
		runGrep(pattern, dir)
	case "find":
		dir := os.Args[2]
		pattern := os.Args[3]
		runFind(dir, pattern)
	default:
		fmt.Fprintf(os.Stderr, "unknown cmd: %s\n", cmd)
		os.Exit(2)
	}
}

func runTranscripts(numDocs int, query string, iters int) {
	tmpDir, err := os.MkdirTemp("", "xgbot-go-transcripts-*")
	if err != nil {
		panic(err)
	}
	defer os.RemoveAll(tmpDir)

	// Store N turns across 40 session files (within Go's 80-file cap so Go scans all N docs fairly)
	numFiles := 40
	if numDocs < numFiles {
		numFiles = numDocs
	}
	if numFiles < 1 {
		numFiles = 1
	}
	perFile := (numDocs + numFiles - 1) / numFiles

	tSetup := time.Now()
	docIdx := 0
	for fIdx := 0; fIdx < numFiles && docIdx < numDocs; fIdx++ {
		path := filepath.Join(tmpDir, fmt.Sprintf("sess-%d.jsonl", fIdx))
		f, err := os.Create(path)
		if err != nil {
			panic(err)
		}
		fmt.Fprintf(f, "{\"type\":\"session\",\"id\":\"sess-%d\",\"timestamp\":\"2026-12-24T00:00:00Z\"}\n", fIdx)
		for j := 0; j < perFile && docIdx < numDocs; j++ {
			var txt string
			if docIdx%250 == 7 {
				txt = fmt.Sprintf("Turn %d: Q4 settlement fee audit for merchant alpha net payout 3008 CNY rate 6 percent", docIdx)
			} else {
				txt = fmt.Sprintf("Turn %d: routine workspace check compiling module %d with latency telemetry and status ok", docIdx, docIdx)
			}
			ts := int64(1735000000000 + docIdx)
			fmt.Fprintf(f, "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"timestamp\":%d,\"content\":[{\"type\":\"text\",\"text\":%q}]}}\n", ts, txt)
			docIdx++
		}
		f.Close()
	}
	setupUs := time.Since(tSetup).Microseconds()

	ctx := context.Background()
	t0 := time.Now()
	totalHits := 0
	for r := 0; r < iters; r++ {
		hits, _, err := tools.SearchTranscriptFiles(ctx, tmpDir, query, time.Time{}, 8)
		if err != nil {
			panic(err)
		}
		totalHits += len(hits)
	}
	totalUs := time.Since(t0).Microseconds()
	avgUs := int64(0)
	if iters > 0 {
		avgUs = totalUs / int64(iters)
	}
	fmt.Printf("{\"docs\":%d,\"setup_us\":%d,\"iters\":%d,\"total_hits\":%d,\"query_total_us\":%d,\"query_avg_us\":%d}\n",
		numDocs, setupUs, iters, totalHits, totalUs, avgUs)
}

func runRedact(iters int) {
	sample := "Tool output: Authorization: Bearer abcdefghijklmnopqrstuvwxyz1234567890 key=sk-proj-1234567890abcdef123456 custom=my-configured-provider-secret-9876 done."
	secrets := []string{"my-configured-provider-secret-9876"}
	t0 := time.Now()
	acc := 0
	for i := 0; i < iters; i++ {
		out := server.RedactSecrets(sample, secrets)
		acc += len(out)
	}
	us := time.Since(t0).Microseconds()
	fmt.Printf("{\"iters\":%d,\"elapsed_us\":%d,\"checksum\":%d}\n", iters, us, acc)
}

type sseChunk struct {
	ID      string `json:"id"`
	Choices []struct {
		Index int `json:"index"`
		Delta struct {
			Content          string `json:"content"`
			ReasoningContent string `json:"reasoning_content"`
		} `json:"delta"`
		FinishReason string `json:"finish_reason"`
	} `json:"choices"`
	Usage *struct {
		PromptTokens     int `json:"prompt_tokens"`
		CompletionTokens int `json:"completion_tokens"`
	} `json:"usage"`
}

func runSSE(iters int) {
	payload := []byte(`{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Platform fee updated to 6%","reasoning_content":"compute"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":240}}`)
	t0 := time.Now()
	acc := 0
	for i := 0; i < iters; i++ {
		var c sseChunk
		if err := json.Unmarshal(payload, &c); err == nil && len(c.Choices) > 0 {
			acc += len(c.Choices[0].Delta.Content)
			if c.Usage != nil {
				acc += c.Usage.CompletionTokens
			}
		}
	}
	us := time.Since(t0).Microseconds()
	fmt.Printf("{\"iters\":%d,\"elapsed_us\":%d,\"checksum\":%d}\n", iters, us, acc)
}

func runGrep(pattern, dir string) {
	tool := tools.CreateGrepTool(dir)
	t0 := time.Now()
	res, err := tool.Execute(context.Background(), "bench", map[string]any{
		"pattern": pattern,
		"limit":   float64(500),
	}, nil)
	if err != nil {
		panic(err)
	}
	us := time.Since(t0).Microseconds()
	bytesOut := 0
	for _, b := range res.Content {
		bytesOut += len(b.Text)
	}
	fmt.Printf("{\"elapsed_us\":%d,\"output_bytes\":%d}\n", us, bytesOut)
}

func runFind(dir, pattern string) {
	tool := tools.CreateFindTool(dir)
	t0 := time.Now()
	res, err := tool.Execute(context.Background(), "bench", map[string]any{
		"pattern": pattern,
		"limit":   float64(10000),
	}, nil)
	if err != nil {
		panic(err)
	}
	us := time.Since(t0).Microseconds()
	bytesOut := 0
	for _, b := range res.Content {
		bytesOut += len(b.Text)
	}
	fmt.Printf("{\"elapsed_us\":%d,\"output_bytes\":%d}\n", us, bytesOut)
}
