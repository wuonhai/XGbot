package server

import (
	"context"
	"testing"
)

func TestStage1TurnCaptureExtractsObservationsAndSkipsTrivial(t *testing.T) {
	state, _, faux := newTestServer(t, func(cfg *ServerConfig) {
		cfg.MemoryEnabled = true
	})

	// 1. Trivial greetings make ZERO LLM calls.
	if !IsTrivialTurn("你好！") || !IsTrivialTurn("ok") || !IsTrivialTurn("继续") {
		t.Fatal("expected greetings to be treated as trivial")
	}
	if IsTrivialTurn("北店美团抽佣为 9%，每月 5 日结清") {
		t.Fatal("expected factual rule not to be trivial")
	}
	saved, err := state.RunTurnCapture(context.Background(), "s1", "谢谢", "不客气")
	if err != nil || len(saved) != 0 || len(faux.Requests()) != 0 {
		t.Fatalf("expected trivial turn to skip LLM, got saved=%v reqs=%d err=%v", saved, len(faux.Requests()), err)
	}

	// 2. Non-trivial turn with noop response writes nothing to inbox.
	faux.QueueText(`{"outcome":"noop","observations":[]}`)
	saved, err = state.RunTurnCapture(context.Background(), "s1", "帮我看一下今天天气怎么样", "今天晴天 22 度")
	if err != nil || len(saved) != 0 {
		t.Fatalf("expected noop to save 0 observations, got %v err=%v", saved, err)
	}

	// 3. Durable fact turn extracts structured observation into inbox/ while rejecting secrets.
	faux.QueueText(`{
		"outcome": "observations",
		"observations": [
			{
				"action": "remember",
				"topic_hint": "北店分账规则",
				"statement": "北店美团抽佣为 9%，每月 5 日结清",
				"keywords": ["北店", "美团", "9%"]
			},
			{
				"action": "remember",
				"topic_hint": "密钥",
				"statement": "api_key = sk-secret1234567890"
			}
		]
	}`)
	saved, err = state.RunTurnCapture(context.Background(), "s1", "核对合同了，北店美团抽佣是 9%，每月 5 日结清", "收到，已按 9% 核对")
	if err != nil {
		t.Fatalf("RunTurnCapture failed: %v", err)
	}
	if len(saved) != 1 || saved[0].Kind != "capture" || saved[0].TopicHint != "北店分账规则" {
		t.Fatalf("expected 1 safe capture observation (secret filtered), got %+v", saved)
	}
	notes, _ := state.MemoryNotes()
	if len(notes.ListInbox()) != 1 || len(notes.ListTopics()) != 0 {
		t.Fatalf("expected single-writer isolation (1 inbox, 0 topics), got inbox=%d topics=%d", len(notes.ListInbox()), len(notes.ListTopics()))
	}
}
