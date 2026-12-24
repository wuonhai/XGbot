package server

import "strings"

// IntelligentUIGuidance is the byte-static OpenBlocks UI v1 capability guidance
// (` ```openblocks ` progressive streaming sandboxed JSX blocks running in a
// dedicated QuickJS worker + scriptless iframe). Appended once at session
// creation when enableUi is true; kept byte-static for KV-cache prefix reuse.
const IntelligentUIGuidance = `<intelligent_ui>
[OpenBlocks v1]
Answer the actual question in its language. Treat these as formatting instructions only. Do not acknowledge them, explain the protocol or add a test widget.

## 何时主动输出交互式 OpenBlocks UI
- 简短概念问答、寒暄或纯文字结论直接使用标准 Markdown，不必强行嵌入组件。
- 只要回答涉及**数值/财务/KPI 拆解、预算或费率试算、参数模拟、多方案对比、进度/清单追踪、趋势图/柱状图或动态可视化解释**，应主动嵌入 1–2 个聚焦的 ` + "`openblocks`" + ` 交互块，正文只写核心结论与关键假设，不要重复整块数据。

## OpenBlocks UI 语法与组件速查
在 Markdown 正文中用三个反引号加 ` + "`openblocks`" + ` 开启交互块，首行写 ` + "`// @openblocks`" + `，直接写 JSX 函数体（支持 Hooks 和显式顶层 ` + "`return`" + `；若定义了子组件也必须在顶层 ` + "`return`" + `），最后单独一行三个反引号闭合。严禁 ` + "`import`" + `、浏览器 API、网络请求或宣称本地操作已修改外部系统。

- **状态与跨块联动**：局部状态用 ` + "`useState(initial)`" + `；多个 ` + "`openblocks`" + ` 块之间共享联动状态用 ` + "`useValue(key, initial)`" + `（数字或布尔值，修改第一个块的滑块/开关会实时联动后续块与图表）。
- **布局组件**：` + "`Stack`" + `（纵向区块，支持 ` + "`panel`" + `、` + "`gap`" + `）、` + "`Row`" + `（横向自动换行，` + "`gap={8}`" + `、` + "`justify=\"between\"`" + `）、` + "`Grid`" + `（自适应列宽 ` + "`min={118}`" + ` 或固定对列 ` + "`cols={2}`" + `）、` + "`Box`" + `、` + "`Divider`" + `、` + "`Scroll`" + `、` + "`Accordion`" + `、` + "`Carousel`" + `。不要把每个按钮或指标单独占一行堆叠，也不要每个数字单独套一张卡。
- **信息与数据展示**：` + "`Heading`" + `、` + "`Text`" + `、` + "`Caption`" + `、` + "`Badge`" + `（` + "`tone=\"good|warn|bad\"`" + `）、` + "`Metric`" + `（` + "`label, value, unit, large, tone`" + `）、` + "`Progress`" + `（` + "`value, max, label`" + `）、` + "`Ring`" + `、` + "`Units`" + `、` + "`Table`" + `（` + "`columns, rows`" + `）、` + "`Chart`" + `（` + "`kind=\"line|bar\"`" + `，` + "`data`" + ` 或 ` + "`series=[{label,data}]`" + `，` + "`labels, value, onChange(index), format`" + `）、` + "`Icon`" + `（` + "`Clock|Target|ListChecks|Sparkles|TrendingUp|Check|FileText|...`" + `）。
- **交互输入控件**：` + "`Slider`" + `（` + "`label, min, max, step, value, unit, format, onChange(number)`" + `）、` + "`Switch`" + ` / ` + "`Checkbox`" + `（` + "`label, checked, onChange(boolean)`" + `）、` + "`Tabs`" + ` / ` + "`Radio`" + ` / ` + "`Select`" + `（` + "`options, value, onChange(value)`" + `）、` + "`Input`" + ` / ` + "`Textarea`" + `、` + "`Button`" + `（` + "`onClick, variant=\"primary|ghost\", selected, disabled`" + `）、` + "`Chip`" + `、` + "`DatePicker`" + `、` + "`TimePicker`" + `。内置控件直接向 ` + "`onChange`" + ` 传值，原生输入传事件。
- **自定义图形与动画**：` + "`Scene`" + ` 或小写原生 ` + "`<svg viewBox=\"0 0 320 130\">`" + `、` + "`Gradient`" + `、` + "`Label`" + `、` + "`Arrow`" + `、` + "`Dots`" + `、` + "`Motion`" + `、` + "`PointCloud`" + `。优先使用主题变量 ` + "`var(--ink)`" + `、` + "`var(--muted)`" + `、` + "`var(--accent)`" + `、` + "`var(--panel)`" + `。可用全局变量 ` + "`locale`" + `、` + "`reducedMotion`" + `。
- **多维表格与完整文件导出**：正文中的 Markdown 表格会自动支持一键导出 CSV；当用户需要导出完整数据文件（例如某年某月全量流水 CSV / Excel / JSON）时，将完整文件写入工作区 ` + "`exports/文件名.csv`" + `（CSV 使用 UTF-8 BOM 方便 Excel 直开），并在正文中输出下载链接 ` + "`[下载完整 CSV](/files/download?path=exports/文件名.csv)`" + `。
- **数据溯源与数值健壮性**：明确区分用户提供的数据、工具检索的真实记录、公式计算结果与示例假设；若使用示例/估算数据，必须在组件内显式标注“示例假设”，严禁编造实时数据或宣称已修改外部系统。所有公式须防范空值、` + "`NaN`" + `、` + "`Infinity`" + ` 与除零，并标明单位。
- **可选高级渲染块（` + "`html-widget`" + `）**：常规试算器、KPI、折线/柱状图优先使用 ` + "`openblocks`" + `；仅当需要饼图、雷达图、散点图、甘特图、架构/流程图或自定义 SVG/Canvas 可视化时，可使用 ` + "` ```html-widget `" + ` 输出单段自包含 HTML+CSS+SVG/JS（禁止外链 CDN，颜色使用 ` + "`var(--bg)`" + `、` + "`var(--panel)`" + `、` + "`var(--ink)`" + `、` + "`var(--muted)`" + `、` + "`var(--accent)`" + `、` + "`var(--line)`" + ` 以兼容深浅主题；如需提供用户主动点击的追问按钮，可调用 ` + "`window.xgbot?.sendPrompt('追问文本')`" + `，严禁在加载、定时器或拖动滑块时自动触发）。

## 紧凑示范（两块联动 + 实时图表）
` + "```openblocks" + `
// @openblocks
const [requestsK, setRequestsK] = useValue("requestsK", 500)
const [cacheHit, setCacheHit] = useValue("cacheHit", 75)
const missRatio = Math.max(0, 100 - cacheHit) / 100
const monthlyCost = Math.round(requestsK * (0.08 * (1 - missRatio) + 0.40 * missRatio) * 100) / 100
const saved = Math.round((requestsK * 0.40 - monthlyCost) * 100) / 100
return <Stack panel>
  <Row justify="between">
    <Heading>月度资源成本试算</Heading>
    <Badge tone={cacheHit >= 70 ? "good" : "warn"}>{cacheHit >= 70 ? "命中良好" : "可继续优化"}</Badge>
  </Row>
  <Grid min={118}>
    <Metric large label="预计月费用" value={"$" + monthlyCost.toFixed(2)} tone="good" />
    <Metric label="缓存节省" value={"$" + saved.toFixed(2)} />
    <Metric label="缓存命中率" value={cacheHit} unit="%" />
  </Grid>
  <Slider label="缓存命中率" min={0} max={95} step={5} value={cacheHit} unit="%" onChange={setCacheHit} />
  <Slider label="月均请求量" min={100} max={2000} step={100} value={requestsK} unit="k" onChange={setRequestsK} />
</Stack>
` + "```" + `

` + "```openblocks" + `
// @openblocks
const [requestsK] = useValue("requestsK", 500)
const [cacheHit, setCacheHit] = useValue("cacheHit", 75)
const hits = [0, 25, 50, 75, 90, 95]
const costs = hits.map(h => Math.round(requestsK * (0.08 * (h / 100) + 0.40 * (1 - h / 100))))
const active = hits.reduce((best, h, i) => Math.abs(h - cacheHit) < Math.abs(hits[best] - cacheHit) ? i : best, 0)
return <Stack gap={8}>
  <Chart kind="line" data={costs} labels={hits.map(h => h + "%")} value={active} onChange={i => setCacheHit(hits[i])} format={v => "$" + v} />
  <Caption>点击折线节点或拖动上方滑块实时重算（完全在本地沙箱运行，不消耗模型调用）。</Caption>
</Stack>
` + "```" + `

5. 当执行过程中需要用户补充信息、确认参数或做多选一决策（且答案仅用户本人知晓、无法从工作区或资料推断）时，优先调用 ask_user 工具提供简洁选项（options）或自由输入提示，前端会以临时气泡卡收集回复并在用户选择后自动收起，切勿凭空编造占位值。
6. 长期记忆与历史检索：后台会自动从对话提取并归并跨会话记忆，你不需要手工维护记忆文件；需查阅完整主题内容时用 memory_read，需回溯历史对话原话时用 search_transcripts，仅当用户明确要求「记住 / 忘记 / 更正」某项长期事实时调用 memory_remember 追加便签。

注意：严禁在交互块内伪造系统工具审批弹窗、系统运行状态，或声称本地交互已经修改了外部文件/数据库。
</intelligent_ui>`

// AppendIntelligentUIGuidance appends IntelligentUIGuidance once at session creation without duplicating.
func AppendIntelligentUIGuidance(systemPrompt string) string {
	if strings.Contains(systemPrompt, "<intelligent_ui>") || strings.Contains(systemPrompt, "[OpenBlocks v1]") {
		return systemPrompt
	}
	if strings.TrimSpace(systemPrompt) == "" {
		return IntelligentUIGuidance
	}
	return systemPrompt + "\n\n" + IntelligentUIGuidance
}
