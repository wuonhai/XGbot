package tools

import (
	"context"
	"fmt"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const CurrentTimeToolName = "current_time"

// CurrentDateUTC returns today's UTC date formatted as YYYY-MM-DD
// (safe for static daily system prompt prefixes).
func CurrentDateUTC() string {
	return time.Now().UTC().Format("2006-01-02")
}

// CurrentTimeTool returns local and UTC RFC3339 timestamps, date, weekday, timezone, and ISO week.
type CurrentTimeTool struct {
	now func() time.Time
}

// NewCurrentTimeTool creates a CurrentTimeTool using the system clock.
func NewCurrentTimeTool() *CurrentTimeTool {
	return &CurrentTimeTool{now: time.Now}
}

// CreateCurrentTimeTool constructs a CurrentTimeTool as an agent.Tool.
func CreateCurrentTimeTool() agent.Tool {
	return NewCurrentTimeTool()
}

func (t *CurrentTimeTool) Name() string  { return CurrentTimeToolName }
func (t *CurrentTimeTool) Label() string { return CurrentTimeToolName }
func (t *CurrentTimeTool) Description() string {
	return "Return the current UTC and local date, time-of-day, timezone offset, Unix epoch timestamp, weekday, and ISO week number."
}
func (t *CurrentTimeTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }
func (t *CurrentTimeTool) Parameters() map[string]any {
	return map[string]any{
		"type":       "object",
		"properties": map[string]any{},
	}
}

func (t *CurrentTimeTool) Execute(ctx context.Context, _ string, _ map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if err := ctx.Err(); err != nil {
		return agent.ToolResult{}, fmt.Errorf("Operation aborted")
	}

	nowFn := t.now
	if nowFn == nil {
		nowFn = time.Now
	}
	nowLocal := nowFn()
	nowUTC := nowLocal.UTC()

	utcISO := nowUTC.Format(time.RFC3339)
	localISO := nowLocal.Format(time.RFC3339)
	tzName, offsetSecs := nowLocal.Zone()
	utcOffset := formatUTCOffset(offsetSecs)
	unixEpoch := nowUTC.Unix()
	date := nowUTC.Format("2006-01-02")
	weekday := nowUTC.Weekday().String()
	isoYear, isoWeekNum := nowUTC.ISOWeek()
	isoWeek := fmt.Sprintf("%d-W%02d", isoYear, isoWeekNum)

	text := fmt.Sprintf(
		"UTC: %s\nLocal: %s (timezone %s, offset %s)\nDate: %s (%s, %s)\nUnix epoch: %d",
		utcISO, localISO, tzName, utcOffset, date, weekday, isoWeek, unixEpoch,
	)

	details := map[string]any{
		"utcIso8601":    utcISO,
		"localIso8601":  localISO,
		"timezone":      tzName,
		"utcOffset":     utcOffset,
		"unixEpochSecs": unixEpoch,
		"date":          date,
		"weekday":       weekday,
		"isoWeek":       isoWeek,
	}

	return agent.ToolResult{
		Content:           []ai.ContentBlock{ai.TextBlock(text)},
		Details:           details,
		StructuredContent: details,
	}, nil
}

func formatUTCOffset(offsetSecs int) string {
	sign := "+"
	if offsetSecs < 0 {
		sign = "-"
		offsetSecs = -offsetSecs
	}
	hours := offsetSecs / 3600
	mins := (offsetSecs % 3600) / 60
	return fmt.Sprintf("%s%02d:%02d", sign, hours, mins)
}
