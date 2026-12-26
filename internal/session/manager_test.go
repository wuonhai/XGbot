package session

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func userMsg(text string) ai.Message {
	return ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(text)},
		Timestamp: time.Now().UnixMilli(),
	}
}

func assistantMsg(text string) ai.Message {
	return ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock(text)},
		Timestamp:  time.Now().UnixMilli(),
		Provider:   ai.ProviderDeepSeek,
		Model:      ai.DeepSeekAnthropicDefaultModel,
		StopReason: ai.StopReasonStop,
	}
}

func TestSessionManager_JSONLv3WireAndPersistence(t *testing.T) {
	dir := t.TempDir()
	sm, err := Create("/workspace/app", dir, true)
	if err != nil {
		t.Fatalf("Create failed: %v", err)
	}
	if !sm.Header().RequiresRunLog {
		t.Fatalf("expected requiresRunLog=true")
	}
	if sm.Header().Version != CurrentSessionVersion || sm.Header().Type != EntryTypeSession {
		t.Fatalf("unexpected header: %+v", sm.Header())
	}

	u1, err := sm.AppendMessage(userMsg("Hello world"))
	if err != nil {
		t.Fatalf("AppendMessage u1: %v", err)
	}
	if _, err := sm.AppendThinkingLevelChange(ai.ThinkingHigh); err != nil {
		t.Fatalf("AppendThinkingLevelChange: %v", err)
	}
	if _, err := sm.AppendModelChange("deepseek", "deepseek-reasoner"); err != nil {
		t.Fatalf("AppendModelChange: %v", err)
	}
	a1, err := sm.AppendMessage(assistantMsg("Hi there!"))
	if err != nil {
		t.Fatalf("AppendMessage a1: %v", err)
	}
	if _, err := sm.AppendSessionInfo("  My Test\nSession  "); err != nil {
		t.Fatalf("AppendSessionInfo: %v", err)
	}
	if _, err := sm.AppendLabel(a1, "checkpoint-1"); err != nil {
		t.Fatalf("AppendLabel: %v", err)
	}
	if err := sm.Checkpoint(); err != nil {
		t.Fatalf("Checkpoint: %v", err)
	}

	// Verify wire JSON lines match Pi v3 spec
	raw, err := os.ReadFile(sm.SessionFile())
	if err != nil {
		t.Fatalf("ReadFile: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 7 {
		t.Fatalf("expected 7 JSONL lines (1 header + 6 entries), got %d", len(lines))
	}

	var hdrMap map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &hdrMap); err != nil {
		t.Fatalf("header JSON invalid: %v", err)
	}
	if hdrMap["type"] != "session" || hdrMap["version"] != float64(3) || hdrMap["requiresRunLog"] != true {
		t.Fatalf("unexpected header JSON: %v", hdrMap)
	}

	var firstEntry map[string]any
	if err := json.Unmarshal([]byte(lines[1]), &firstEntry); err != nil {
		t.Fatalf("entry JSON invalid: %v", err)
	}
	if firstEntry["type"] != "message" || firstEntry["parentId"] != nil {
		t.Fatalf("expected root message with parentId=null, got %v", firstEntry)
	}

	// Re-open from disk and verify exact state reconstruction
	reopened, err := Open(sm.SessionFile())
	if err != nil {
		t.Fatalf("Open failed: %v", err)
	}
	if reopened.SessionID() != sm.SessionID() {
		t.Fatalf("session ID mismatch: %s != %s", reopened.SessionID(), sm.SessionID())
	}
	if reopened.SessionName() != "My Test Session" {
		t.Fatalf("expected sanitized session name 'My Test Session', got %q", reopened.SessionName())
	}
	lbl, ok := reopened.GetLabel(a1)
	if !ok || lbl != "checkpoint-1" {
		t.Fatalf("expected label checkpoint-1, got %q (%v)", lbl, ok)
	}

	ctx := reopened.BuildSessionContext()
	if ctx.ThinkingLevel != ai.ThinkingHigh {
		t.Fatalf("expected thinking level high, got %s", ctx.ThinkingLevel)
	}
	if ctx.Model == nil || ctx.Model.Provider != ai.ProviderDeepSeek {
		t.Fatalf("unexpected model: %+v", ctx.Model)
	}
	if len(ctx.Messages) != 2 || ctx.Messages[0].PlainText() != "Hello world" || ctx.Messages[1].PlainText() != "Hi there!" {
		t.Fatalf("unexpected context messages: %+v", ctx.Messages)
	}

	// Test Delete cleans up both .jsonl and .idx.json on Windows without handle locks
	sessionPath := sm.SessionFile()
	sidecarPath := SessionSidecarPath(sessionPath)
	if _, err := os.Stat(sidecarPath); err != nil {
		t.Fatalf("expected sidecar at %s: %v", sidecarPath, err)
	}
	if err := Delete(sessionPath); err != nil {
		t.Fatalf("Delete failed: %v", err)
	}
	if _, err := os.Stat(sessionPath); !os.IsNotExist(err) {
		t.Fatalf("expected session file deleted")
	}
	if _, err := os.Stat(sidecarPath); !os.IsNotExist(err) {
		t.Fatalf("expected sidecar file deleted")
	}
	_ = u1
}

func TestSessionManager_TreeBranchAndCompactionContext(t *testing.T) {
	sm := InMemory("/proj")
	u1, _ := sm.AppendMessage(userMsg("turn 1"))
	a1, _ := sm.AppendMessage(assistantMsg("resp 1"))
	u2, _ := sm.AppendMessage(userMsg("turn 2"))
	a2, _ := sm.AppendMessage(assistantMsg("resp 2"))

	// Fork from a1
	if err := sm.Branch(a1); err != nil {
		t.Fatalf("Branch(a1) failed: %v", err)
	}
	if _, err := sm.AppendBranchSummary(a2, "Abandoned turn 2 path", nil); err != nil {
		t.Fatalf("AppendBranchSummary failed: %v", err)
	}
	u2Alt, _ := sm.AppendMessage(userMsg("turn 2 alt"))

	tree := sm.GetTree()
	if len(tree) != 1 || tree[0].Entry.ID != u1 {
		t.Fatalf("expected single root u1, got %+v", tree)
	}
	// a1 should have 2 children (u2 and branch_summary)
	a1Node := tree[0].Children[0]
	if a1Node.Entry.ID != a1 || len(a1Node.Children) != 2 {
		t.Fatalf("expected a1 to have 2 children, got %d", len(a1Node.Children))
	}

	branchMsgs := sm.BuildContext()
	if len(branchMsgs) != 4 {
		t.Fatalf("expected 4 messages on alt branch (u1, a1, branchSummary, u2Alt), got %d", len(branchMsgs))
	}
	if !strings.Contains(branchMsgs[2].PlainText(), "Abandoned turn 2 path") {
		t.Fatalf("expected branch summary in context, got %q", branchMsgs[2].PlainText())
	}

	// Compact keeping from u2Alt onwards
	if _, err := sm.AppendCompaction("Earlier summary of u1+a1", u2Alt, 1200, nil); err != nil {
		t.Fatalf("AppendCompaction failed: %v", err)
	}
	a2Alt, _ := sm.AppendMessage(assistantMsg("resp 2 alt"))

	compacted := sm.BuildContext()
	if len(compacted) != 3 {
		t.Fatalf("expected 3 messages after compaction (summary, u2Alt, a2Alt), got %d", len(compacted))
	}
	if !strings.Contains(compacted[0].PlainText(), "Earlier summary of u1+a1") {
		t.Fatalf("expected compaction summary first, got %q", compacted[0].PlainText())
	}
	if compacted[1].PlainText() != "turn 2 alt" || compacted[2].PlainText() != "resp 2 alt" {
		t.Fatalf("unexpected kept messages: %+v", compacted[1:])
	}

	// Fork to standalone file
	outDir := t.TempDir()
	forkPath, err := sm.CreateBranchedSession(a2Alt, outDir)
	if err != nil {
		t.Fatalf("CreateBranchedSession failed: %v", err)
	}
	forked, err := Open(forkPath)
	if err != nil {
		t.Fatalf("Open forked session: %v", err)
	}
	if len(forked.BuildContext()) != 3 {
		t.Fatalf("expected 3 messages in forked session, got %d", len(forked.BuildContext()))
	}
	_ = u2
}

func TestSessionManager_SidecarIndexSelfHealAndListing(t *testing.T) {
	dir := t.TempDir()
	sm, err := Create("/work", dir, false)
	if err != nil {
		t.Fatalf("Create: %v", err)
	}
	if _, err := sm.AppendMessage(userMsg("First question")); err != nil {
		t.Fatalf("AppendMessage: %v", err)
	}
	if _, err := sm.AppendMessage(assistantMsg("First answer")); err != nil {
		t.Fatalf("AppendMessage: %v", err)
	}
	if _, err := sm.AppendSessionInfo("Alpha"); err != nil {
		t.Fatalf("AppendSessionInfo: %v", err)
	}

	// 1. Fresh sidecar hit -> O(1)
	idx, fromSidecar, err := ReadSessionIndex(sm.SessionFile())
	if err != nil || !fromSidecar {
		t.Fatalf("expected fresh sidecar hit, got fromSidecar=%v err=%v", fromSidecar, err)
	}
	if idx.ID != sm.SessionID() || idx.Name != "Alpha" || idx.FirstMessage != "First question" || idx.MessageCount != 2 {
		t.Fatalf("unexpected sidecar index: %+v", idx)
	}
	if idx.CreatedAt == "" || idx.ModifiedAt == "" || idx.FileSize <= 0 {
		t.Fatalf("expected createdAt/modifiedAt/fileSize populated: %+v", idx)
	}

	// 2. Corrupt sidecar -> self-heals
	sidecarPath := SessionSidecarPath(sm.SessionFile())
	if err := os.WriteFile(sidecarPath, []byte("{corrupt json"), 0o600); err != nil {
		t.Fatalf("write corrupt sidecar: %v", err)
	}
	idx2, fromSidecar2, err := ReadSessionIndex(sm.SessionFile())
	if err != nil || fromSidecar2 {
		t.Fatalf("expected rebuild on corrupt sidecar, got fromSidecar=%v err=%v", fromSidecar2, err)
	}
	if idx2.MessageCount != 2 || idx2.FirstMessage != "First question" {
		t.Fatalf("unexpected rebuilt sidecar: %+v", idx2)
	}
	// Next read hits healed sidecar
	_, fromSidecar3, err := ReadSessionIndex(sm.SessionFile())
	if err != nil || !fromSidecar3 {
		t.Fatalf("expected healed sidecar hit, got fromSidecar=%v err=%v", fromSidecar3, err)
	}

	// 3. Missing sidecar -> self-heals
	_ = os.Remove(sidecarPath)
	_, fromSidecar4, err := ReadSessionIndex(sm.SessionFile())
	if err != nil || fromSidecar4 {
		t.Fatalf("expected rebuild on missing sidecar, got fromSidecar=%v err=%v", fromSidecar4, err)
	}

	// 4. Stale sidecar (JSONL modified externally) -> self-heals
	f, err := os.OpenFile(sm.SessionFile(), os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		t.Fatalf("open for external append: %v", err)
	}
	_, _ = f.WriteString("\n")
	_ = f.Close()
	_, fromSidecar5, err := ReadSessionIndex(sm.SessionFile())
	if err != nil || fromSidecar5 {
		t.Fatalf("expected rebuild on stale fileSize, got fromSidecar=%v err=%v", fromSidecar5, err)
	}

	// 5. ListSessions ignores .idx.json and .run.jsonl
	_ = os.WriteFile(filepath.Join(dir, "foo.run.jsonl"), []byte(`{"event":"step_start"}`+"\n"), 0o600)
	list, err := ListSessions(dir)
	if err != nil {
		t.Fatalf("ListSessions: %v", err)
	}
	if len(list) != 1 || list[0].ID != sm.SessionID() {
		t.Fatalf("expected 1 valid session, got %+v", list)
	}
}

func TestSessionManager_OpenRecoversFromTruncatedTrailingLine(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "rust_compat.jsonl")
	content := strings.Join([]string{
		`{"type":"session","version":3,"id":"sess-1","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/app","requiresRunLog":true}`,
		`{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello from rust","timestamp":1700000001000}}`,
		`{"type":"message","id":"trunc","parentId":"m1","mess`,
	}, "\n")
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatalf("WriteFile: %v", err)
	}

	sm, err := Open(path)
	if err != nil {
		t.Fatalf("Open failed: %v", err)
	}
	if len(sm.GetEntries()) != 1 {
		t.Fatalf("expected 1 valid entry, got %d", len(sm.GetEntries()))
	}
	if msgs := sm.BuildContext(); len(msgs) != 1 || msgs[0].PlainText() != "hello from rust" {
		t.Fatalf("expected Rust string content parsed, got %+v", msgs)
	}
	// Appending after recovery must produce a valid line
	if _, err := sm.AppendMessage(assistantMsg("recovered")); err != nil {
		t.Fatalf("AppendMessage after recovery: %v", err)
	}
	reopened, err := Open(path)
	if err != nil {
		t.Fatalf("re-Open after recovery: %v", err)
	}
	if len(reopened.GetEntries()) != 2 {
		t.Fatalf("expected 2 entries after append, got %d", len(reopened.GetEntries()))
	}
}

func TestSessionManager_ConcurrentAccessRaceFree(t *testing.T) {
	dir := t.TempDir()
	sm, err := Create("/race", dir, false)
	if err != nil {
		t.Fatalf("Create: %v", err)
	}

	var wg sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			for j := 0; j < 5; j++ {
				_, _ = sm.AppendMessage(userMsg("concurrent msg"))
				_ = sm.BuildContext()
				_ = sm.GetTree()
				_ = sm.GetBranch()
			}
		}(i)
	}
	wg.Wait()
	if got := len(sm.GetEntries()); got != 40 {
		t.Fatalf("expected 40 entries, got %d", got)
	}
}

func TestSessionMessageIsolation(t *testing.T) {
	sm := InMemory(t.TempDir())
	m := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.ToolCallBlock("x", "read", map[string]any{"files": []any{"before"}})}, Details: map[string]any{"n": 123}}
	id, err := sm.AppendMessage(m)
	if err != nil {
		t.Fatal(err)
	}
	mutate := func(m ai.Message) {
		m.Content[0].Arguments["files"].([]any)[0] = "after"
		m.Details.(map[string]any)["n"] = 456
	}
	mutate(m)
	entry, _ := sm.GetEntry(id)
	if entry.Message.Content[0].Arguments["files"].([]any)[0] != "before" {
		t.Error("AppendMessage retained a caller-owned argument")
	}
	mutate(*entry.Message)
	mutate(sm.BuildContext()[0])
	got, _ := sm.GetEntry(id)
	if got.Message.Content[0].Arguments["files"].([]any)[0] != "before" || got.Message.Details.(map[string]any)["n"] != 123 {
		t.Error("a snapshot changed session history")
	}
}

func TestSessionSummaryDetailsIsolation(t *testing.T) {
	sm := InMemory(t.TempDir())
	details := map[string]any{"readFiles": []string{"before"}}
	id, err := sm.AppendCompaction("summary", "", 10, details)
	if err != nil {
		t.Fatal(err)
	}
	details["readFiles"].([]string)[0] = "changed"
	first, _ := sm.GetEntry(id)
	if first.Details.(map[string]any)["readFiles"].([]string)[0] != "before" {
		t.Error("summary retained caller-owned details")
	}
	first.Details.(map[string]any)["readFiles"] = []string{"snapshot"}
	second, _ := sm.GetEntry(id)
	if second.Details.(map[string]any)["readFiles"].([]string)[0] != "before" {
		t.Error("summary snapshot changed session details")
	}
}

func BenchmarkSessionContext(b *testing.B) {
	for _, mode := range []string{"Chat", "Tools"} {
		b.Run(mode, func(b *testing.B) {
			sm := InMemory(b.TempDir())
			for i := range 256 {
				msg := userMsg("summarize this document")
				if i%2 == 1 {
					msg = assistantMsg("answer")
				}
				if mode == "Tools" && i%4 == 1 {
					msg.Content = []ai.ContentBlock{ai.ToolCallBlock("x", "read", map[string]any{"path": "README.md", "limit": 64})}
				}
				if mode == "Tools" && i%4 == 2 {
					msg.Role = "toolResult"
					msg.ToolCallID = "x"
					msg.Details = map[string]any{"hits": []any{map[string]any{"file": "README.md"}}}
				}
				if _, err := sm.AppendMessage(msg); err != nil {
					b.Fatal(err)
				}
			}
			b.ReportAllocs()
			for b.Loop() {
				if len(sm.BuildContext()) != 256 {
					b.Fatal("incomplete context")
				}
			}
		})
	}
}

// Reading a branch needs a detached message snapshot, not an intermediate
// deep copy of every entry before the messages are copied again.
func TestSessionContextSnapshotBudget(t *testing.T) {
	sm := InMemory(t.TempDir())
	const n = 96
	for i := range n {
		msg := userMsg("hello")
		if i%2 == 1 {
			msg = assistantMsg("answer")
		}
		if _, err := sm.AppendMessage(msg); err != nil {
			t.Fatal(err)
		}
	}
	got := testing.AllocsPerRun(20, func() {
		if len(sm.BuildContext()) != n {
			t.Fatal("incomplete history")
		}
	})
	if got > n+16 {
		t.Fatalf("building %d plain messages took %.0f allocations", n, got)
	}
}

func TestSessionContextBranchSelection(t *testing.T) {
	msg := func(id, parent string) SessionEntry {
		m := userMsg(id)
		return SessionEntry{ID: id, ParentID: strPtr(parent), Type: EntryTypeMessage, Message: &m}
	}
	entries := []SessionEntry{msg("one", ""), msg("two", "one"), msg("other", "one"), msg("last", "two")}
	if got := BuildContextEntries(entries, "missing"); got != nil {
		t.Error("unknown leaf selected a different branch")
	}
	entries[0].ParentID = strPtr("two") // cycle in an imported branch
	context := BuildSessionContext(entries, "last")
	if len(context.Messages) != 3 || context.Messages[0].PlainText() != "one" || context.Messages[2].PlainText() != "last" {
		t.Fatalf("wrong branch: %+v", context)
	}
	got := BuildContextEntries(entries, "last")
	got[0].Message.Content[0].Text = "edit"
	if entries[0].Message.PlainText() != "one" {
		t.Fatal("public context returned a borrowed message")
	}
}
