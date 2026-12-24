package session

import (
	"strings"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestWarmPrefixCacheGuardDefersUntilHardCeiling(t *testing.T) {
	now := time.Now().UnixMilli()
	warmMsgs := []ai.Message{
		{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("hi")}},
		{
			Role:      "assistant",
			Content:   []ai.ContentBlock{ai.TextBlock("ok")},
			Timestamp: now - 30_000,
			Usage: &ai.Usage{
				Input:     4_000,
				CacheRead: 20_000, // 83% hit rate, >= 8k tokens, < 5 min ago
			},
		},
	}

	warm, ratio := HasWarmPrefixCache(warmMsgs, now)
	if !warm || ratio < 0.8 {
		t.Fatalf("expected warm cache with >=0.8 ratio, got warm=%v ratio=%.2f", warm, ratio)
	}

	settings := DefaultCompactionSettings()
	// DeepSeek 400k window, 128k max out -> available=272k, soft threshold ~206k, hard ceiling ~244k.
	if !ShouldDeferCompactionForWarmCache(210_000, 400_000, 128_000, settings, warmMsgs, now) {
		t.Fatal("expected warm cache to defer premature compaction at 210k/400k")
	}
	// Past hard ceiling (~245k+), must NOT defer compaction.
	if ShouldDeferCompactionForWarmCache(255_000, 400_000, 128_000, settings, warmMsgs, now) {
		t.Fatal("expected compaction to proceed once approaching hard headroom ceiling")
	}

	// Expired cache (> 5 min ago) must NOT defer.
	if ShouldDeferCompactionForWarmCache(210_000, 400_000, 128_000, settings, warmMsgs, now+WarmCacheWindowMs+10_000) {
		t.Fatal("expected expired cache to allow compaction")
	}
}

func TestSummarizeInteractiveBlocksCompactsOpenBlocksAndHtmlWidgets(t *testing.T) {
	raw := "汇总结果如下：\n\n" +
		"```openblocks\n// @openblocks\n" +
		"const [rate, setRate] = useValue(\"rate\", 6)\n" +
		"const [gross, setGross] = useValue(\"gross\", 3200)\n" +
		"return <Stack panel>\n" +
		"  <Heading>美团抽佣净额试算</Heading>\n" +
		"  <Metric label=\"预计到账净额\" value={3008} />\n" +
		"  <Slider label=\"平台抽佣率\" value={rate} />\n" +
		"  <Chart kind=\"line\" data={[1,2,3]} />\n" +
		"</Stack>\n```\n\n" +
		"补充视图：\n\n" +
		"```html-widget\n<h3>渠道营收占比图</h3><svg width=\"400\"></svg><script>console.log(1)</script>\n```"

	got := SummarizeInteractiveBlocks(raw)
	if strings.Contains(got, "const [rate, setRate]") || strings.Contains(got, "<script>") {
		t.Fatalf("expected raw interactive markup to be compacted, got:\n%s", got)
	}
	for _, want := range []string{"[OpenBlocks 视图]", "美团抽佣净额试算", "rate", "gross", "预计到账净额", "line", "[HTML 高级视图] 渠道营收占比图"} {
		if !strings.Contains(got, want) {
			t.Fatalf("expected %q in compacted summary, got:\n%s", want, got)
		}
	}

	// Verify SerializeConversation applies interactive block compaction automatically.
	serialized := SerializeConversation([]ai.Message{
		{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("算一下")}},
		{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock(raw)}},
	})
	if strings.Contains(serialized, "const [rate, setRate]") || !strings.Contains(serialized, "[OpenBlocks 视图]") {
		t.Fatalf("SerializeConversation did not compact interactive blocks:\n%s", serialized)
	}
}
