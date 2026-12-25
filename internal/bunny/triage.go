package bunny

import (
	"strings"
	"unicode/utf8"
)

// SideLaneRoute indicates whether a user message should be answered silently on Bunny's
// zero-pollution side-lane or sent to the main conversation/task loop.
type SideLaneRoute string

const (
	RouteMainLoop SideLaneRoute = "main"
	RouteSideLane SideLaneRoute = "side_lane"
)

// SideLaneDecision is the output of ClassifySideLaneQuery.
type SideLaneDecision struct {
	Route    SideLaneRoute `json:"route"`
	Question string        `json:"question"`
	Reason   string        `json:"reason,omitempty"`
}

// ClassifySideLaneQuery automatically routes quick side-questions to Bunny's zero-pollution
// read-only side-lane without forcing the user to learn or type a `/btw` command.
//
// Rules:
//  1. Explicit `/btw <question>` still works silently for backward compatibility.
//  2. If the user is steering, aborting, editing, or issuing a task instruction, NEVER divert
//     from the main loop.
//  3. When a main task is currently busy running, short lookup/recall/clarification questions
//     ("顺便问下...", "对了...", "之前那个...", "查一下...") automatically route to the
//     non-interrupting side-lane so the running task continues untouched and context stays clean.
func ClassifySideLaneQuery(sessionBusy bool, raw string) SideLaneDecision {
	msg := strings.TrimSpace(raw)
	if msg == "" {
		return SideLaneDecision{Route: RouteMainLoop, Question: ""}
	}

	// Backward-compatible explicit /btw prefix (unadvertised in UI).
	if len(msg) >= 4 && strings.EqualFold(msg[:4], "/btw") && (len(msg) == 4 || msg[4] == ' ' || msg[4] == '\t') {
		q := strings.TrimSpace(msg[4:])
		if q != "" {
			return SideLaneDecision{Route: RouteSideLane, Question: q, Reason: "explicit_side_lane"}
		}
		return SideLaneDecision{Route: RouteMainLoop, Question: msg}
	}

	// Only auto-triage when a main task is actively running, or when the user explicitly
	// starts with a natural conversational side-question phrase ("顺便问下", "对了问下").
	if utf8.RuneCountInString(msg) > 120 || strings.Contains(msg, "\n") {
		return SideLaneDecision{Route: RouteMainLoop, Question: msg}
	}

	low := strings.ToLower(msg)

	// Never divert steering, cancellation, or direct execution imperatives.
	for _, steer := range []string{
		"停一下", "暂停", "取消", "停止", "算了", "别做了", "改成", "换个", "跳过",
		"帮我写", "帮我改", "修改", "删除", "部署", "提交", "运行", "执行", "创建",
		"stop", "cancel", "abort", "pause", "instead", "change to", "delete", "commit",
	} {
		if strings.Contains(low, steer) {
			return SideLaneDecision{Route: RouteMainLoop, Question: msg}
		}
	}

	// Conversational side-question prefixes always route cleanly when busy, or even idle for quick recall.
	for _, prefix := range []string{
		"顺便问下", "顺便问一下", "顺便查一下", "顺便看下", "顺便问",
		"对了，问下", "对了问下", "对了，之前", "对了之前", "btw ",
	} {
		if strings.HasPrefix(low, prefix) {
			q := strings.TrimSpace(strings.TrimLeft(msg[len(prefix):], "：:,， "))
			if q == "" {
				q = msg
			}
			return SideLaneDecision{Route: RouteSideLane, Question: q, Reason: "conversational_side_question"}
		}
	}

	if !sessionBusy {
		return SideLaneDecision{Route: RouteMainLoop, Question: msg}
	}

	// While a task is running, short factual / recall questions are answered non-intrusively.
	for _, cue := range []string{
		"之前", "上次", "记得", "叫什么", "在哪", "是什么", "有多少", "查一下", "看下", "帮我查",
		"what was", "where is", "remember", "remind me", "quick question",
	} {
		if strings.Contains(low, cue) {
			return SideLaneDecision{Route: RouteSideLane, Question: msg, Reason: "busy_non_interrupting_lookup"}
		}
	}
	if strings.HasSuffix(msg, "？") || strings.HasSuffix(msg, "?") {
		return SideLaneDecision{Route: RouteSideLane, Question: msg, Reason: "busy_quick_question"}
	}

	return SideLaneDecision{Route: RouteMainLoop, Question: msg}
}
