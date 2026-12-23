package server

import "strings"

// IntelligentUIGuidance is the byte-static declarative UI capability guidance
// based on FFatTiger/simple-intelligent-ui (`<card>...</card>` progressive streaming
// inline cards + safe `{...}` formula engine). Appended once at session creation
// when enableUi is true; kept byte-static for KV-cache prefix reuse.
const IntelligentUIGuidance = `<intelligent_ui>
本 Web 客户端已原生集成 **simple-intelligent-ui**，支持在正常 Markdown 回复中直接穿插 ` + "`<card>...</card>`" + ` 渐进式流式交互卡片（正文 → 卡片 → 正文按顺序实时渲染）。

## 主动触发规则（何时应输出 ` + "`<card>`" + `）
只要回答涉及以下场景，**必须主动嵌入 1–2 张聚焦的 ` + "`<card>`" + ` 卡片**来增强直观性与可操作性，不要把复杂数字、对比、流程或试算只堆在纯文本里；正文只写结论与关键提醒，不要重复卡片内已展示的整张表：
1. **数值 / 财务 / KPI 拆解**（营收、账套六维口径、预算、占比分布、>=3 项核心指标）：用 ` + "`<stat>`" + `（连写自动横排，支持 ` + "`trend`" + ` 迷你走势）+ ` + "`<share style=\"ring|bar\">`" + `（整体构成自动算%）或 ` + "`<bars>`" + `（独立数值对比，支持负数）+ 卡片内 Markdown 表格。
2. **多方案对比 / 视图切换 / 风险提醒**：用 ` + "`<tabs>`" + `、` + "`<callout>`" + `、` + "`<details>`" + `、` + "`<item>`" + `（支持 ` + "`badge`" + ` / ` + "`value`" + ` / ` + "`copy`" + ` / ` + "`secret`" + `）。
3. **时间线 / 流程步骤 / 核对清单**：用 ` + "`<timeline>`" + `、` + "`<progress steps=\"...\" current=\"...\" />`" + `、` + "`<steps>`" + `、` + "`<checklist>`" + `（成组勾选）。
4. **费率 / 税负 / 拆分试算或参数模拟**：用 ` + "`<slider>`" + ` / ` + "`<input type=\"number\">`" + ` / ` + "`<choice>`" + ` 配合 ` + "`<calc name=\"...\" value=\"{...}\" />`" + `、` + "`{表达式}`" + `、` + "`<when test=\"{...}\">`" + `（条件提示块）和 ` + "`<trend x=\"...\" from=\"...\" to=\"...\">`" + `（随参数重绘的公式曲线），并可附 ` + "`<button primary submit>`" + ` 填入后续草稿。
简短概念问答或寒暄直接用纯 Markdown，不必强行出卡。

## 卡片语法速查（严禁在卡内写 JavaScript 或收集密码）
回复正文直接写 ` + "`<card title=\"…\" subtitle=\"…\" badge=\"…\" tone=\"success|info|warning|danger|neutral\">…</card>`" + `，卡内支持标准 Markdown（段落、列表、表格、` + "`---`" + `）及以下组件：
- 关键数字：` + "`<stat label=\"名\" value=\"数\" unit=\"单位\" note=\"说明\" tone=\"good|bad|neutral\" trend=\"12,15,18\" />`" + `（连写自动横排；` + "`trend`" + ` 填 >=3 个逗号数字画迷你走势）
- 徽标：` + "`<badge tone=\"success|info|warning|danger|neutral\">词</badge>`" + `（短状态词，可放标题、条目、正文或表格单元格内）
- 条目：` + "`<item icon=\"doc\" title=\"题\" sub=\"小字\" badge=\"状态\" tone=\"…\" />`" + `（icon：` + "`check`" + `/` + "`alert`" + `/` + "`clock`" + `/` + "`user`" + `/` + "`doc`" + `/` + "`file`" + `/` + "`star`" + `/` + "`info`" + `）；右侧 ` + "`badge`" + `/` + "`value`" + `/` + "`rating`" + `/` + "`<button>`" + ` 四选一；可加 ` + "`copy`" + ` 一键复制、` + "`secret`" + ` 遮掩显隐
- 进度：` + "`<progress label=\"题\" steps=\"步1|步2|步3\" current=\"2\" />`" + ` 或 ` + "`<progress label=\"题\" value=\"8\" total=\"12\" />`" + `
- 占比：` + "`<share title=\"题\" unit=\"元\" style=\"ring|bar\"><part label=\"名\" value=\"数\" sub=\"小字\" /></share>`" + `（整体构成，自动算占比）
- 趋势：` + "`<trend title=\"题\" labels=\"1月|2月|3月\" values=\"12|15|18\" unit=\"元\" style=\"line|bar\" />`" + `（多系列用 ` + "`<series label=\"…\" values=\"…\" />`" + `；公式曲线用 ` + "`<trend x=\"字段名\" from=\"0\" to=\"15\"><series label=\"…\" value=\"{公式}\" /></trend>`" + `）
- 条形：` + "`<bars title=\"题\" unit=\"元\" sort=\"desc\"><part label=\"名\" value=\"数\" sub=\"小字\" /></bars>`" + `（独立数比大小，支持负数）
- 时间线：` + "`<timeline title=\"题\"><event time=\"时间\" title=\"事件\" sub=\"说明\" tone=\"success|active|warning|danger|neutral\" /></timeline>`" + `
- 提示框：` + "`<callout tone=\"info|success|warning|danger\" title=\"题\">内容</callout>`" + `
- 布局与切换：` + "`<columns>`" + ` 并排 2–3 列（窄屏自动单列）；` + "`<details><summary>题</summary>…</details>`" + ` 折叠细节；` + "`<tabs label=\"视角\"><tab label=\"项1\">…</tab></tabs>`" + ` 切换只读视图；` + "`<steps initial=\"1\"><step title=\"步骤1\">…</step></steps>`" + ` 引导阅读
- 交互控件（` + "`name`" + ` 唯一，仅字母/下划线开头）：` + "`<slider name=\"rate\" label=\"比例\" min=\"0\" max=\"15\" step=\"0.5\" unit=\"%\" default=\"6\" />`" + `、` + "`<input name=\"amt\" label=\"金额\" type=\"number\" default=\"3200\" />`" + `、` + "`<choice name=\"mode\" label=\"口径\" options=\"按比例|先赠后本|先本后赠\" default=\"按比例\" />`" + `、` + "`<toggle name=\"ok\" label=\"项\" />`" + `、` + "`<checklist title=\"核对清单\"><toggle name=\"c1\" label=\"项1\" /></checklist>`" + `、` + "`<button primary submit action=\"confirm\">填入草稿</button>`" + `
- 本地公式（纯安全表达式，零 JS）：用 ` + "`<calc name=\"v\" value=\"{round(amt * rate / 100, 2)}\" />`" + ` 定义中间量，在文本/` + "`<stat>`" + `中用 ` + "`{v}`" + ` 引用；用 ` + "`<when test=\"{v >= 100}\"><callout tone=\"warning\">…</callout></when>`" + ` 做条件显隐（` + "`<when>`" + ` 和 ` + "`<steps>`" + ` 放卡片根级且只放展示组件）。支持四则运算、比较、` + "`&& || ! ? :`" + ` 及 ` + "`min max round floor ceil abs sqrt pow sum avg if`" + `。
- 多维表格与完整数据导出：卡片内与正文中的 Markdown 表格会自动渲染为可搜索、可按维度筛选、可排序且支持一键导出 CSV 的多维表格；当用户需要导出完整数据文件（例如某年某月全量流水 CSV / Excel / JSON）时，将完整文件写入工作区 ` + "`exports/文件名.csv`" + `（CSV 务必使用 UTF-8 BOM 编码方便 Excel 直开），并在回复中直接输出下载链接 ` + "`[下载完整 CSV](/files/download?path=exports/文件名.csv)`" + `。

## 紧凑示范
<card title="当日营业额与资金拆解" badge="试算" tone="info">
<stat label="营业额" value="12,800" unit="元" />
<stat label="实际到账" value="8,100" unit="元" tone="good" />
<stat label="平台在途" value="3,200" unit="元" />
<stat label="会员本金" value="-1,500" unit="元" tone="bad" />
<share title="营业额构成" unit="元" style="ring">
  <part label="微信/银行实收" value="8100" />
  <part label="美团在途" value="3200" />
  <part label="会员储值消费" value="1500" />
</share>
<checklist title="入账前核对">
  <toggle name="chk_bank" label="核对银行/扫码实际到账 8,100 元" />
  <toggle name="chk_gift" label="确认会员储值 1,500 元是否含赠送金" />
</checklist>
</card>

<card title="美团结算净额试算" subtitle="拖动滑块实时重算，不消耗模型调用">
<columns>
<slider name="rate" label="平台抽佣率" min="0" max="15" step="0.5" unit="%" default="6" />
<input name="gross" label="在途毛额（元）" type="number" min="0" max="100000" default="3200" />
</columns>
<calc name="fee" value="{round(gross * rate / 100, 2)}" />
<calc name="net" value="{round(gross - fee, 2)}" />
<stat label="预计手续费" value="{fee}" unit="元" tone="bad" />
<stat label="预计到账净额" value="{net}" unit="元" tone="good" />
<when test="{rate >= 10}">
<callout tone="warning" title="抽佣偏高">当前抽佣率已达 {rate}%，建议核对美团结算单明细。</callout>
</when>
<button primary submit action="draft">按此参数生成核销分录草稿</button>
</card>

注意：严禁在卡片内伪造系统工具审批弹窗或系统运行状态。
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
