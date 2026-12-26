package server

import (
	"encoding/json"
	"math"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
	"github.com/wuonhai/XGbot/internal/tools"
)

func TestJournalPrefixEquality(t *testing.T) {
	msg := ai.Message{
		Role: "assistant", Timestamp: 123, Model: "local", StopReason: "stop",
		Usage:   &ai.Usage{Input: 11, Output: 7},
		Content: []ai.ContentBlock{ai.ThinkingBlock("plan"), ai.TextBlock("同一段回复"), ai.ToolCallBlock("c1", "read", map[string]any{"n": 7})},
	}
	for _, tc := range []struct {
		name  string
		edit  func(*ai.Message)
		equal bool
	}{
		{"replayed number", func(x *ai.Message) { x.Content[2].Arguments["n"] = json.Number("7") }, true},
		{"tool argument", func(x *ai.Message) { x.Content[2].Arguments["n"] = json.Number("8") }, false},
		{"model", func(x *ai.Message) { x.Model = "other" }, false},
		{"usage", func(x *ai.Message) { x.Usage.Input++ }, false},
		{"signature", func(x *ai.Message) { x.Content[0].ThinkingSignature = "other" }, false},
		{"metadata", func(x *ai.Message) { x.StructuredContent = map[string]any{"id": 1} }, false},
		{"changed text", func(x *ai.Message) { x.Content[1].Text += "。" }, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			other := msg.Clone()
			tc.edit(&other)
			if messagesEqual(msg, other) != tc.equal {
				t.Fatalf("expected equality %t", tc.equal)
			}
		})
	}
	a, b := msg.Clone(), msg.Clone()
	a.Details = make(chan int)
	b.Details = func() {}
	if messagesEqual(a, b) {
		t.Error("two encoding errors must not reuse a frozen prefix")
	}
}

func TestJournalPlainPrefixAllocations(t *testing.T) {
	a := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock(strings.Repeat("报告", 1024))}, Timestamp: 1, Usage: &ai.Usage{Input: 128, Output: 48}}
	b := a.Clone()
	if got := testing.AllocsPerRun(100, func() {
		if !messagesEqual(a, b) {
			t.Fatal("lost common prefix")
		}
	}); got != 0 {
		t.Errorf("comparing identical plain messages allocated %.0f times, want zero", got)
	}
}

func TestJournalFlatToolPrefix(t *testing.T) {
	a := ai.Message{Role: "assistant", Content: []ai.ContentBlock{
		ai.ToolCallBlock("x", "read", map[string]any{"path": "a.md", "limit": 64, "numbered": true}),
	}}
	b := a.Clone()
	if got := testing.AllocsPerRun(100, func() {
		if !messagesEqual(a, b) {
			t.Fatal("identical tool arguments changed")
		}
	}); got != 0 {
		t.Errorf("flat tool comparison allocated %.0f times", got)
	}
	for _, tc := range []struct {
		a, b any
		same bool
	}{
		{map[string]any(nil), map[string]any{}, false},
		{map[string]any{"v": math.Copysign(0, -1)}, map[string]any{"v": float64(0)}, false},
		{map[string]any{"v": math.Inf(1)}, map[string]any{"v": math.Inf(1)}, false},
		{json.Number("7"), int64(7), true},
		{map[string]any{"v": []any{json.Number("7")}}, map[string]any{"v": []int{7}}, true},
		{map[string]any{"v": []int{1}}, map[string]any{"v": []int{2}}, false},
		{map[string]any{"v": json.Number("invalid")}, map[string]any{"v": json.Number("invalid")}, false},
	} {
		a.Details, b.Details = tc.a, tc.b
		if messagesEqual(a, b) != tc.same {
			t.Errorf("unexpected equality for %#v and %#v", tc.a, tc.b)
		}
	}
}

// Keep the comparison in sync with the wire schema as fields are added.
func TestJournalPrefixCoversWireFields(t *testing.T) {
	for _, block := range []bool{false, true} {
		base := ai.Message{Content: []ai.ContentBlock{{}}}
		other := base.Clone()
		target := reflect.ValueOf(&other).Elem()
		if block {
			target = reflect.ValueOf(&other.Content[0]).Elem()
		}
		for i := range target.NumField() {
			field := target.Field(i)
			name := target.Type().Field(i).Name
			switch field.Kind() {
			case reflect.String:
				field.SetString("changed")
			case reflect.Int64:
				field.SetInt(1)
			case reflect.Bool:
				field.SetBool(true)
			case reflect.Ptr:
				field.Set(reflect.New(field.Type().Elem()))
			case reflect.Slice:
				field.SetZero()
			case reflect.Interface, reflect.Map:
				field.Set(reflect.ValueOf(map[string]any{"changed": true}))
			default:
				t.Fatalf("add a comparison case for %s.%s", target.Type(), name)
			}
			if messagesEqual(base, other) {
				t.Errorf("missed change to %s.%s", target.Type(), name)
			}
			other = base.Clone()
			if block {
				target = reflect.ValueOf(&other.Content[0]).Elem()
			}
		}
	}
}

func TestJournalStreamLiveMatchesReplay(t *testing.T) {
	var live, replay outputDraft
	for i, blocks := range [][]string{{"文"}, {"文字", "a"}, {"文字", "a🌿"}, {"修订", "b"}, {"修订"}, nil, {"再来"}} {
		patch := computeOutputPatch(live.blocks, blocks)
		data, err := json.Marshal(patch)
		if err != nil {
			t.Fatal(err)
		}
		if i == 1 && string(data) != `{"block":0,"keep":3,"tail":["字","a"]}` {
			t.Fatalf("expected a suffix-only record: %s", data)
		}
		var stored outputPatch
		if err := json.Unmarshal(data, &stored); err != nil {
			t.Fatal(err)
		}
		seq := uint64(i + 1)
		if err := live.apply(seq, *patch); err != nil {
			t.Fatal(err)
		}
		if err := replay.apply(seq, stored); err != nil {
			t.Fatal(err)
		}
		if !slices.Equal(live.blocks, blocks) || !slices.Equal(replay.blocks, blocks) || live.seq != replay.seq {
			t.Fatalf("patch %d: live %v, replay %v, want %v", i, live.blocks, replay.blocks, blocks)
		}
	}
}

func TestJournalStreamReusesProviderText(t *testing.T) {
	text := strings.Repeat("答复", 8192)
	old := text[:len(text)-6]
	d := outputDraft{blocks: []string{old}}
	patch := computeOutputPatch(d.blocks, []string{text})
	got := testing.AllocsPerRun(50, func() {
		d.blocks[0] = old
		if err := d.apply(1, *patch); err != nil || d.blocks[0] != text {
			t.Fatalf("invalid append: %v", err)
		}
	})
	if got != 0 {
		t.Errorf("appending a suffix reconstructed the full provider text (%.0f allocations)", got)
	}
}

func TestJournalStreamRejectsInvalidOffsets(t *testing.T) {
	for _, patch := range []outputPatch{{Block: -1}, {Keep: -1}, {Block: 2}, {Keep: 3}, {Keep: 1, Tail: []string{"b"}}} {
		d := outputDraft{seq: 1, blocks: []string{"文"}}
		if err := d.apply(2, patch); err == nil || d.seq != 1 || !slices.Equal(d.blocks, []string{"文"}) {
			t.Errorf("invalid patch %+v changed draft %+v or was accepted", patch, d)
		}
	}
}

// Compare prefix preparation separately from the same work plus a SQLite write.
func BenchmarkJournalPrepare(b *testing.B) {
	for _, name := range []string{"Chat", "Tools", "ToolsSQLite", "NextStepSQLite"} {
		b.Run(name, func(b *testing.B) {
			j := OpenJournalInMemory("benchmark")
			if strings.HasSuffix(name, "SQLite") {
				st, err := store.Open(filepath.Join(b.TempDir(), "benchmark.db"))
				if err != nil {
					b.Fatal(err)
				}
				defer st.Close()
				j, err = OpenJournalInStore(st, "benchmark")
				if err != nil {
					b.Fatal(err)
				}
				defer j.Close()
				if err := j.Initialize(JournalSettings{SessionID: "benchmark", Model: DefaultDeepSeekAnthropicModel()}); err != nil {
					b.Fatal(err)
				}
			}
			if _, err := j.Begin("report", RunBudget{}, "", ""); err != nil {
				b.Fatal(err)
			}
			ctx := ai.Context{SystemPrompt: "local", Messages: make([]ai.Message, 256)}
			wantKeep := len(ctx.Messages)
			if name == "NextStepSQLite" {
				wantKeep--
				for _, tool := range tools.CreateAllTools(b.TempDir()) {
					ctx.Tools = append(ctx.Tools, ai.Tool{Name: tool.Name(), Description: tool.Description(), Parameters: tool.Parameters()})
				}
			}
			text := strings.Repeat("报告与数据 <x>\n", 64)
			for i := range ctx.Messages {
				m := ai.Message{Role: "user", Timestamp: int64(i + 1), Content: []ai.ContentBlock{ai.TextBlock(text)}}
				if i%2 == 1 {
					m.Role = "assistant"
					m.Usage = &ai.Usage{Input: 512, Output: 80}
				}
				if name != "Chat" && i%4 == 1 {
					m.Content = []ai.ContentBlock{ai.ToolCallBlock("x", "read", map[string]any{"path": "notes.md", "limit": 64})}
				}
				if name != "Chat" && i%4 == 2 {
					m.Role = "toolResult"
					m.ToolCallID = "x"
					m.Details = map[string]any{"bytes": len(text)}
				}
				ctx.Messages[i] = m
			}
			prepare := func() {
				if err := j.RecordPrepared("leaf", ctx, ai.ThinkingOff, nil, nil, nil); err != nil {
					b.Fatal(err)
				}
			}
			prepare()
			for i, m := range ctx.Messages {
				ctx.Messages[i] = m.Clone()
			}
			turn := j.h.currentTurn()
			b.ReportAllocs()
			for b.Loop() {
				// Limit retained steps in long runs. Leave the prefix and SQLite log intact.
				turn.steps = turn.steps[:0]
				if name == "NextStepSQLite" {
					ctx.Messages[wantKeep].Timestamp++
				}
				prepare()
			}
			if got := j.h.currentStep().keep; got != wantKeep {
				b.Fatalf("kept %d messages, want %d", got, wantKeep)
			}
		})
	}
}

func BenchmarkJournalStream(b *testing.B) {
	// Providers send growing snapshots. Only the new suffix is persisted.
	text := strings.Repeat("长文本。", 4096)
	msg := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("")}}
	b.ReportAllocs()
	for b.Loop() {
		j := OpenJournalInMemory("stream")
		if _, err := j.Begin("report", RunBudget{}, "", ""); err != nil {
			b.Fatal(err)
		}
		if err := j.RecordPrepared("leaf", ai.Context{}, ai.ThinkingOff, nil, nil, nil); err != nil {
			b.Fatal(err)
		}
		for n := 96; n <= len(text); n += 96 {
			msg.Content[0].Text = text[:n]
			if err := j.RecordOutput(msg); err != nil {
				b.Fatal(err)
			}
		}
		if got := j.h.currentStep().drafts[1].blocks[0]; got != text {
			b.Fatal("corrupt streaming text")
		}
	}
}
