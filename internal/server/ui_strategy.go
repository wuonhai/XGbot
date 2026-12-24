package server

import (
	"fmt"
	"strings"
)

// PresentationPlan captures the per-turn visual presentation routing decision.
type PresentationPlan struct {
	Renderer      string // "text" | "table" | "openblocks" | "advanced_html"
	Visualization string // "text" | "table" | "calculator" | "line_chart" | "bar_chart" | "comparison" | "flowchart" | "advanced_chart"
	Note          string
}

// ClassifyPresentation chooses a lightweight, deterministic presentation strategy
// for the current user prompt. Plain chat / factual questions return Renderer="text"
// with an empty Note so ordinary turns carry zero extra prompt overhead.
func ClassifyPresentation(prompt string, enableUI bool) PresentationPlan {
	if !enableUI {
		return PresentationPlan{Renderer: "text", Visualization: "text"}
	}
	raw := strings.TrimSpace(prompt)
	if raw == "" {
		return PresentationPlan{Renderer: "text", Visualization: "text"}
	}
	lower := strings.ToLower(raw)

	hasAny := func(terms ...string) bool {
		for _, t := range terms {
			if strings.Contains(lower, t) {
				return true
			}
		}
		return false
	}

	// 1. Advanced visual diagrams or chart types beyond OpenBlocks' built-in bar/line primitives.
	if hasAny("流程图", "架构图", "思维导图", "泳道图", "状态图", "时序图", "关系图", "拓扑图", "甘特图",
		"flowchart", "architecture diagram", "sequence diagram", "gantt", "mindmap", "html-widget") {
		return PresentationPlan{
			Renderer:      "advanced_html",
			Visualization: "flowchart",
			Note: buildPresentationNote("advanced_html", "flowchart",
				"Use an isolated ```html-widget block (self-contained HTML/CSS/SVG with zero external CDN links) or ```openblocks <Scene>/<svg> for this diagram. Keep layout responsive and readable in both light and dark themes."),
		}
	}
	if hasAny("饼图", "环形图", "雷达图", "散点图", "箱线图", "热力图", "桑基图", "漏斗图", "瀑布图",
		"pie chart", "donut chart", "radar chart", "scatter plot", "box plot", "heatmap", "sankey", "funnel") {
		return PresentationPlan{
			Renderer:      "advanced_html",
			Visualization: "advanced_chart",
			Note: buildPresentationNote("advanced_html", "advanced_chart",
				"Use an isolated ```html-widget block (self-contained HTML/CSS/SVG/Canvas, zero external CDN links) so the user can inspect and export SVG/PNG/HTML cleanly. Label axes, values, units, and categories clearly."),
		}
	}

	// 2. Interactive calculators / simulators / parameter tuning.
	if hasAny("试算", "计算器", "测算", "模拟", "滑块", "税负", "毛利", "盈亏平衡", "敏感性分析", "复利", "房贷",
		"calculator", "simulator", "what-if", "slider", "sensitivity") {
		return PresentationPlan{
			Renderer:      "openblocks",
			Visualization: "calculator",
			Note: buildPresentationNote("openblocks", "calculator",
				"Use 1-2 focused ```openblocks blocks with useValue() shared state for adjustable inputs, key KPI metrics, and reactive calculation. Guard against blank/NaN/Infinity/zero-divisor inputs and show explicit units and assumptions."),
		}
	}

	// 3. Trend / comparison / interactive charts via OpenBlocks.
	if hasAny("折线图", "走势", "趋势图", "变化趋势", "line chart", "trend chart") {
		return PresentationPlan{
			Renderer:      "openblocks",
			Visualization: "line_chart",
			Note: buildPresentationNote("openblocks", "line_chart",
				"Use ```openblocks with <Chart kind=\"line\" ...> and optional parameter controls. Summarize key takeaways in concise prose without repeating every plotted data point."),
		}
	}
	if hasAny("柱状图", "条形图", "bar chart") {
		return PresentationPlan{
			Renderer:      "openblocks",
			Visualization: "bar_chart",
			Note: buildPresentationNote("openblocks", "bar_chart",
				"Use ```openblocks with <Chart kind=\"bar\" ...> and concise KPI highlights. Do not duplicate the full series in prose."),
		}
	}
	if hasAny("交互图表", "图表", "可视化", "方案对比", "对比不同方案", "多方案对比", "数据分析",
		"interactive chart", "visualization", "compare options", "dashboard") {
		return PresentationPlan{
			Renderer:      "openblocks",
			Visualization: "comparison",
			Note: buildPresentationNote("openblocks", "comparison",
				"Use 1-2 focused ```openblocks blocks (Metric/Grid/Chart/Slider/Tabs) to compare options interactively. Keep surrounding prose concise and avoid repeating data already shown in the UI."),
		}
	}

	// 4. Structured exact tables / ledger breakdowns.
	if hasAny("明细表", "汇总表", "清单表", "账目表", "对账表", "报表", "表格展示", "导出csv", "导出 csv", "markdown 表格", "table") {
		return PresentationPlan{
			Renderer:      "table",
			Visualization: "table",
			Note: buildPresentationNote("table", "table",
				"Use a clean standard Markdown table (the UI adds sorting, search, and one-click CSV export automatically). Keep row widths consistent and include a clear data source/provenance line."),
		}
	}

	return PresentationPlan{Renderer: "text", Visualization: "text"}
}

func buildPresentationNote(renderer, visualization, contract string) string {
	return fmt.Sprintf(
		"Presentation strategy for this turn: renderer=%s; visualization=%s.\n%s\nProvenance & numeric safety: clearly distinguish user-provided values, retrieved workspace/web evidence, calculated outputs, and illustrative sample assumptions (label sample figures explicitly inside the UI); never invent live facts or external writes; guard against NaN, Infinity, and zero-division.",
		renderer, visualization, contract,
	)
}
