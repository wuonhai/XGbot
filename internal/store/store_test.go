package store

import (
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

func TestStoreWALFTS5CJKPrecheckAndConversationRead(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "xgbot_test.db")
	st, err := OpenStore(dbPath)
	if err != nil {
		t.Fatalf("OpenStore failed: %v", err)
	}
	defer st.Close()

	now := int64(1_760_000_000_000)
	if err := st.AppendTurnPair(
		"sess-1",
		"msg-u1", "架构评审决定：禁止使用 MongoDB，必须使用 WAL SQLite 并保留 ZETA_GATEWAY_99 配置。",
		"msg-a1", "已确认：移除 MongoDB 依赖，采用 WAL SQLite + ZETA_GATEWAY_99。",
		now-10*24*3600*1000,
	); err != nil {
		t.Fatalf("AppendTurnPair 1 failed: %v", err)
	}

	// Insert noisy tool/card records between conversational turns.
	if err := st.AppendMessage(TranscriptDoc{
		MsgID: "msg-t1", SessionID: "sess-1", Role: "tool", Content: "noisy bash stdout", CreatedMs: now - 5*3600*1000,
	}); err != nil {
		t.Fatalf("AppendMessage tool failed: %v", err)
	}
	if err := st.AppendMessage(TranscriptDoc{
		MsgID: "msg-c1", SessionID: "sess-1", Role: "card", Content: "noisy ui card", CreatedMs: now - 4*3600*1000,
	}); err != nil {
		t.Fatalf("AppendMessage card failed: %v", err)
	}
	if err := st.AppendTurnPair(
		"sess-1",
		"msg-u2", "今天继续推进前端 Timeline 与 Bunny 状态同步。",
		"msg-a2", "好的，Timeline 卡片将直接展示 L0/L1/L2 门控状态。",
		now,
	); err != nil {
		t.Fatalf("AppendTurnPair 2 failed: %v", err)
	}

	// 1. CJK 3-stage search (hits chars column for Chinese substring).
	hits, err := st.SearchBunnyTranscripts(BunnySearchRequest{
		Query:         "禁止使用",
		Limit:         5,
		ExcludeMsgIDs: []string{"msg-u2"},
		NowMs:         now,
	})
	if err != nil || len(hits) == 0 {
		t.Fatalf("CJK search failed: len=%d err=%v", len(hits), err)
	}
	if hits[0].MsgID != "msg-u1" || !strings.HasPrefix(hits[0].Stage, "cjk_chars") {
		t.Fatalf("expected msg-u1 via cjk_chars stage, got %+v", hits[0])
	}

	// 2. Self-match exclusion via exclude_msg_ids & before_ms.
	excludedHits, err := st.SearchBunnyTranscripts(BunnySearchRequest{
		Query:         "ZETA_GATEWAY_99",
		Limit:         5,
		ExcludeMsgIDs: []string{"msg-u1", "msg-a1"},
		NowMs:         now,
	})
	if err != nil || len(excludedHits) != 0 {
		t.Fatalf("expected self-match exclusion to filter all hits, got %+v err=%v", excludedHits, err)
	}

	// 3. Zero-sort rare-word precheck (DF in 1..5, includes （原文 N 字）).
	ptrs, err := st.PrecheckRareWords("请核对 ZETA_GATEWAY_99 的端口是否变更", []string{"msg-u2"}, now)
	if err != nil || len(ptrs) == 0 {
		t.Fatalf("PrecheckRareWords failed: len=%d err=%v", len(ptrs), err)
	}
	if !strings.Contains(ptrs[0].Label, "（原文") || ptrs[0].DF < 1 || ptrs[0].DF > 5 {
		t.Fatalf("unexpected rare-word pointer: %+v", ptrs[0])
	}

	// 4. ConversationRead skips tool & card noise so veto recall is 100%.
	turns, err := st.ConversationRead("sess-1", "msg-u1", 3)
	if err != nil {
		t.Fatalf("ConversationRead failed: %v", err)
	}
	for _, turn := range turns {
		if turn.Role == "tool" || turn.Role == "card" {
			t.Fatalf("ConversationRead leaked noise role %q", turn.Role)
		}
	}
	if len(turns) != 4 {
		t.Fatalf("expected 4 conversational turns (skipping tool/card), got %d", len(turns))
	}

	// 5. 14-day tombstone & SHA-256 audit chain.
	if err := st.RecordTombstone("pref.mongo", now); err != nil {
		t.Fatalf("RecordTombstone failed: %v", err)
	}
	if dead, err := st.IsTombstoned("pref.mongo", now+1000); err != nil || !dead {
		t.Fatalf("expected active tombstone, got %v err=%v", dead, err)
	}
	if dead, err := st.IsTombstoned("pref.mongo", now+TombstoneTTLMs+1); err != nil || dead {
		t.Fatalf("expected expired tombstone after 14d, got %v err=%v", dead, err)
	}
	for i := 0; i < 3; i++ {
		if _, err := st.AppendAudit(now+int64(i), "bunny", "verdict", fmt.Sprintf("item-%d", i)); err != nil {
			t.Fatalf("AppendAudit failed: %v", err)
		}
	}
	if n, ok, err := st.VerifyAuditChain(); err != nil || !ok || n != 3 {
		t.Fatalf("VerifyAuditChain failed: n=%d ok=%v err=%v", n, ok, err)
	}
}

// TestStorePM415SingleConnNoDeadlock enforces Alma PM-415: with SetMaxOpenConns(1) on both
// read and write handles, concurrent reads + writes + rare-word prechecks MUST NEVER deadlock
// by issuing nested queries while a *sql.Rows cursor is still open.
func TestStorePM415SingleConnNoDeadlock(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "pm415.db")
	st, err := OpenStore(dbPath)
	if err != nil {
		t.Fatalf("OpenStore failed: %v", err)
	}
	defer st.Close()
	st.readDB.SetMaxOpenConns(1)

	now := int64(1_760_000_000_000)
	for i := 0; i < 20; i++ {
		if err := st.AppendTurnPair(
			"pm415-sess",
			fmt.Sprintf("u-%d", i), fmt.Sprintf("PM415_TOKEN_%d concurrent WAL test", i),
			fmt.Sprintf("a-%d", i), fmt.Sprintf("ack %d", i),
			now+int64(i*10),
		); err != nil {
			t.Fatalf("AppendTurnPair %d failed: %v", i, err)
		}
		if _, err := st.PrecheckRareWords("check PM415_TOKEN_0", nil, 0); err != nil {
			t.Fatalf("PrecheckRareWords %d failed: %v", i, err)
		}
		if _, err := st.ConversationRead("pm415-sess", "u-0", 3); err != nil {
			t.Fatalf("ConversationRead %d failed: %v", i, err)
		}
	}
}

