package tools

import (
	"bytes"
	"encoding/json"
	"reflect"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

// Exercise the message boundary, including the concrete types returned by
// tools. After the test edits the copy, the original wire data must be intact.
func copiedDetails(t *testing.T, details any) any {
	t.Helper()
	m := ai.Message{Role: "toolResult", Details: details}
	before, err := json.Marshal(m)
	if err != nil {
		t.Fatal(err)
	}
	cp := m.Clone()
	if data, err := json.Marshal(cp); err != nil || !bytes.Equal(data, before) || !reflect.DeepEqual(m, cp) {
		t.Fatalf("copy changed %T: %s (%v)", details, data, err)
	}
	t.Cleanup(func() {
		if data, err := json.Marshal(m); err != nil || !bytes.Equal(data, before) {
			t.Errorf("editing a copy changed %T: %s (%v)", details, data, err)
		}
	})
	return cp.Details
}

func TestToolDetailSnapshots(t *testing.T) {
	trunc := &TruncationResult{Content: "saved", Truncated: true}
	limit, clipped := 8, true
	read := copiedDetails(t, ReadToolDetails{Truncation: trunc}).(ReadToolDetails)
	shell := copiedDetails(t, ShellToolDetails{Truncation: trunc}).(ShellToolDetails)
	edit := copiedDetails(t, EditDiff{FirstChangedLine: &limit}).(EditDiff)
	ls := copiedDetails(t, LsToolDetails{Truncation: trunc, EntryLimitReached: &limit}).(LsToolDetails)
	find := copiedDetails(t, FindToolDetails{Truncation: trunc, ResultLimitReached: &limit}).(FindToolDetails)
	grep := copiedDetails(t, GrepToolDetails{Truncation: trunc, MatchLimitReached: &limit, LinesTruncated: &clipped}).(GrepToolDetails)
	for _, tr := range []*TruncationResult{read.Truncation, shell.Truncation, ls.Truncation, find.Truncation, grep.Truncation} {
		tr.Content = "changed"
	}
	for _, n := range []*int{edit.FirstChangedLine, ls.EntryLimitReached, find.ResultLimitReached, grep.MatchLimitReached} {
		*n = 0
	}
	*grep.LinesTruncated = false
	copiedDetails(t, GrepToolDetails{})
}

func BenchmarkToolDetailClone(b *testing.B) {
	m := ai.Message{Role: "toolResult", Details: ShellToolDetails{Truncation: &TruncationResult{Truncated: true, Content: "output"}}}
	b.ReportAllocs()
	for b.Loop() {
		_ = m.Clone()
	}
}
