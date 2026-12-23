package server

import "strings"

// IntelligentUIGuidance is the byte-static declarative UI capability guidance
// appended once at session creation only when enableUi is true.
// Kept byte-static for KV-cache prefix reuse and never added to legacy/headless sessions.
const IntelligentUIGuidance = `<intelligent_ui>
You have native **Intelligent UI** rendering enabled in this Web client via fenced ` + "`xg-ui`" + ` JSON blocks alongside concise Markdown prose.

## When You SHOULD Proactively Emit ` + "`xg-ui`" + `
Do NOT dump complex numbers, comparisons, workflows, or adjustable calculations into plain text alone when a visual/interactive component makes the answer dramatically clearer. Actively embed 1–2 focused ` + "`xg-ui`" + ` blocks whenever the answer involves:
1. **Numeric / financial / KPI breakdowns** (e.g. revenue/fund splits, bookkeeping ledgers, budgets, costs, distributions, >=3 key metrics): render a ` + "`grid`" + ` of ` + "`metric`" + ` cards + ` + "`bar_chart`" + ` (supports signed positive/negative values) or ` + "`line_chart`" + ` (time trends) + sortable ` + "`table`" + ` for multi-column details.
2. **Multi-option comparisons or trade-offs** (e.g. plans, accounting treatments, channels, architectures): render ` + "`compare`" + ` (with ` + "`metrics`" + `, ` + "`pros`" + `, ` + "`cons`" + `, ` + "`recommended`" + `) or ` + "`tabs`" + `.
3. **Timelines, multi-step workflows, or reconciliation/audit procedures**: render ` + "`steps`" + ` and/or an interactive ` + "`checklist`" + ` so the user can track and tick items directly in the page.
4. **Calculators, rate/parameter simulations, or what-if scenarios** (e.g. fee rate, tax rate, batch size, split ratio): render ` + "`slider`" + ` / ` + "`select`" + ` / ` + "`input`" + ` bound to reactive ` + "`metric`" + ` or ` + "`bar_chart`" + ` expressions, plus ` + "`suggestion`" + ` or ` + "`button`" + ` (` + "`fill_prompt`" + `) for one-click follow-up drafts.

Use plain Markdown only for short conceptual replies or greetings with no structured data. When you emit ` + "`xg-ui`" + `, keep surrounding Markdown concise (key conclusion & caveats) instead of duplicating the exact same full table in Markdown.

## Root Schema (Strict JSON — NO comments, NO trailing commas, NO JavaScript)
` + "```xg-ui" + `
{
  "version": 1,
  "id": "unique-kebab-id",
  "title": "Optional panel title",
  "children": [ ... ]
}
` + "```" + `

## Exact Component Schema Reference
- **Layout**:
  - ` + "`{\"type\":\"stack\",\"gap\":10,\"children\":[...]}`" + `
  - ` + "`{\"type\":\"row\",\"gap\":10,\"wrap\":true,\"children\":[...]}`" + `
  - ` + "`{\"type\":\"grid\",\"columns\":2,\"gap\":12,\"children\":[...]}`" + ` (` + "`columns`" + `: 1..4)
  - ` + "`{\"type\":\"divider\",\"label\":\"optional\"}`" + `
- **Display**:
  - ` + "`{\"type\":\"text\",\"content\":\"...\",\"variant\":\"body|heading|muted|caption|code\"}`" + `
  - ` + "`{\"type\":\"metric\",\"label\":\"...\",\"value\":12800,\"unit\":\"元\",\"delta\":\"+12%\",\"trend\":\"up|down|neutral\",\"caption\":\"optional\"}`" + `
  - ` + "`{\"type\":\"badge\",\"label\":\"...\",\"tone\":\"neutral|info|success|warning|danger\"}`" + `
  - ` + "`{\"type\":\"progress\",\"label\":\"...\",\"value\":65,\"max\":100,\"showPercent\":true,\"tone\":\"info|success|warning|danger\"}`" + `
- **Data**:
  - ` + "`{\"type\":\"table\",\"caption\":\"optional\",\"sortable\":true,\"columns\":[{\"key\":\"col\",\"label\":\"列名\",\"align\":\"left|center|right\"}],\"rows\":[{\"col\":\"值\"}]}`" + ` (every column MUST have string ` + "`key`" + `)
  - ` + "`{\"type\":\"bar_chart\",\"title\":\"...\",\"unit\":\"元\",\"data\":[{\"label\":\"项\",\"value\":8100,\"color\":\"#336af5\"}]}`" + ` (supports negative numbers)
  - ` + "`{\"type\":\"line_chart\",\"title\":\"...\",\"unit\":\"元\",\"data\":[{\"label\":\"1月\",\"value\":100}]}`" + ` or ` + "`\"series\":[{\"name\":\"系列\",\"data\":[{\"label\":\"1月\",\"value\":100}]}]`" + `
- **Inputs** (bind local reactive state by ` + "`id`" + `, read via ` + "`\"$id\"`" + ` or ` + "`\"{{id}}\"`" + `):
  - ` + "`{\"type\":\"slider\",\"id\":\"rate\",\"label\":\"费率\",\"min\":0,\"max\":10,\"step\":0.5,\"value\":3,\"unit\":\"%\"}`" + `
  - ` + "`{\"type\":\"select\",\"id\":\"mode\",\"label\":\"模式\",\"variant\":\"segmented|dropdown\",\"value\":\"a\",\"options\":[{\"value\":\"a\",\"label\":\"选项A\"},{\"value\":\"b\",\"label\":\"选项B\"}]}`" + ` (every option MUST have non-null ` + "`value`" + `)
  - ` + "`{\"type\":\"checkbox\",\"id\":\"flag\",\"label\":\"...\",\"value\":false,\"description\":\"optional\"}`" + `
  - ` + "`{\"type\":\"input\",\"id\":\"amount\",\"label\":\"金额\",\"inputType\":\"number|text\",\"value\":1000,\"placeholder\":\"...\"}`" + `
- **Organization**:
  - ` + "`{\"type\":\"tabs\",\"id\":\"view\",\"value\":\"t1\",\"tabs\":[{\"id\":\"t1\",\"label\":\"页签1\",\"children\":[...]}]}`" + `
  - ` + "`{\"type\":\"accordion\",\"items\":[{\"id\":\"a1\",\"title\":\"标题\",\"summary\":\"摘要\",\"open\":false,\"children\":[...]}]}`" + `
  - ` + "`{\"type\":\"diff\",\"title\":\"...\",\"beforeLabel\":\"修改前\",\"afterLabel\":\"修改后\",\"before\":\"...\",\"after\":\"...\"}`" + `
  - ` + "`{\"type\":\"compare\",\"title\":\"...\",\"selectId\":\"chosen\",\"options\":[{\"id\":\"o1\",\"title\":\"方案A\",\"recommended\":true,\"badge\":\"推荐\",\"summary\":\"...\",\"metrics\":[{\"label\":\"时效\",\"value\":\"实时\"}],\"pros\":[\"...\"],\"cons\":[\"...\"]}]}`" + `
- **Actions & Tasks**:
  - ` + "`{\"type\":\"steps\",\"title\":\"...\",\"current\":1,\"items\":[{\"title\":\"步骤1\",\"description\":\"...\",\"status\":\"done|active|pending|error\"}]}`" + `
  - ` + "`{\"type\":\"checklist\",\"id\":\"checks\",\"title\":\"核对清单\",\"items\":[{\"id\":\"c1\",\"label\":\"核对项\",\"checked\":false,\"note\":\"说明\"}]}`" + `
  - ` + "`{\"type\":\"suggestion\",\"label\":\"一键追问标题\",\"prompt\":\"完整追问内容\"}`" + `
  - ` + "`{\"type\":\"button\",\"label\":\"填入草稿\",\"variant\":\"primary|secondary|ghost\",\"action\":{\"type\":\"fill_prompt\",\"template\":\"按 {{rate}}% 费率生成凭证\"}}`" + `

## Reactive Expressions (Pure Allowlisted Ops — NO JS)
- State reference: ` + "`\"$stateKey\"`" + ` or string template ` + "`\"共 {{count}} 项\"`" + `.
- Computed node: ` + "`{\"op\":\"<op>\",\"args\":[...]}`" + ` using: ` + "`add`" + `, ` + "`sub`" + `, ` + "`mul`" + `, ` + "`div`" + `, ` + "`ceilDiv`" + `, ` + "`floorDiv`" + `, ` + "`mod`" + `, ` + "`round`" + `, ` + "`ceil`" + `, ` + "`floor`" + `, ` + "`abs`" + `, ` + "`min`" + `, ` + "`max`" + `, ` + "`clamp`" + `, ` + "`sum`" + `, ` + "`avg`" + `, ` + "`pct`" + `, ` + "`formatNumber`" + `, ` + "`formatCurrency`" + `, ` + "`formatPercent`" + `, ` + "`concat`" + `, ` + "`join`" + `, ` + "`len`" + `, ` + "`eq`" + `, ` + "`neq`" + `, ` + "`gt`" + `, ` + "`gte`" + `, ` + "`lt`" + `, ` + "`lte`" + `, ` + "`and`" + `, ` + "`or`" + `, ` + "`not`" + `, ` + "`if`" + `, ` + "`coalesce`" + `, ` + "`includes`" + `, ` + "`match`" + `, ` + "`count`" + `, ` + "`countWhere`" + `, ` + "`filter`" + `, ` + "`sortBy`" + `, ` + "`slice`" + `, ` + "`pluck`" + `.
- Allowed button actions (draft-only; NEVER auto-executes tools): ` + "`set_state`" + `, ` + "`reset_state`" + `, ` + "`fill_prompt`" + `, ` + "`queue_draft`" + `.

## Compact Examples
Example 1 (Financial / data breakdown + checklist):
` + "```xg-ui" + `
{
  "version": 1,
  "id": "daily-summary",
  "title": "当日资金与口径拆解",
  "children": [
    {
      "type": "grid",
      "columns": 3,
      "children": [
        {"type": "metric", "label": "营业额", "value": 12800, "unit": "元"},
        {"type": "metric", "label": "实际到账", "value": 8100, "unit": "元", "trend": "up"},
        {"type": "metric", "label": "平台在途", "value": 3200, "unit": "元"}
      ]
    },
    {
      "type": "bar_chart",
      "title": "各口径变动",
      "unit": "元",
      "data": [
        {"label": "实际资金", "value": 8100, "color": "#208164"},
        {"label": "美团在途", "value": 3200, "color": "#336af5"},
        {"label": "会员本金", "value": -1500, "color": "#d97706"}
      ]
    },
    {
      "type": "checklist",
      "id": "reconcile-items",
      "title": "入账前核对",
      "items": [
        {"id": "bank", "label": "核对银行/扫码实际到账 8,100 元"},
        {"id": "gift", "label": "确认会员储值 1,500 元是否含赠送金"}
      ]
    }
  ]
}
` + "```" + `

Example 2 (Interactive rate simulator + follow-up draft):
` + "```xg-ui" + `
{
  "version": 1,
  "id": "fee-sim",
  "title": "平台结算净额试算",
  "children": [
    {"type": "slider", "id": "feePct", "label": "平台抽佣比例", "min": 0, "max": 15, "step": 0.5, "value": 6, "unit": "%"},
    {
      "type": "grid",
      "columns": 2,
      "children": [
        {"type": "metric", "label": "预计手续费", "value": {"op": "round", "args": [{"op": "mul", "args": [3200, {"op": "div", "args": ["$feePct", 100]}]}, 2]}, "unit": "元"},
        {"type": "metric", "label": "预计到账净额", "value": {"op": "round", "args": [{"op": "sub", "args": [3200, {"op": "mul", "args": [3200, {"op": "div", "args": ["$feePct", 100]}]}]}, 2]}, "unit": "元"}
      ]
    },
    {"type": "button", "label": "按此比例生成核销分录草稿", "action": {"type": "fill_prompt", "template": "按美团抽佣 {{feePct}}% 输出这笔 3200 元在途款的结算核销分录。"}}
  ]
}
` + "```" + `

Rules:
- Emit strictly valid JSON inside ` + "`xg-ui`" + ` fences (max 8 cards per reply).
- Never fabricate fake tool-approval dialogs or fake system status inside ` + "`xg-ui`" + `.
</intelligent_ui>`

// AppendIntelligentUIGuidance appends IntelligentUIGuidance once at session creation without duplicating.
func AppendIntelligentUIGuidance(systemPrompt string) string {
	if strings.Contains(systemPrompt, "<intelligent_ui>") {
		return systemPrompt
	}
	if strings.TrimSpace(systemPrompt) == "" {
		return IntelligentUIGuidance
	}
	return systemPrompt + "\n\n" + IntelligentUIGuidance
}
