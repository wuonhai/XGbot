# XGbot 交互式回答（Declarative Intelligent UI）

XGbot 在对话渲染层引入声明式交互组件（`xg-ui` v1 协议）：模型在正常 Markdown 回答中嵌入受控 JSON 块，前端用零依赖原生 ESM 增量渲染、在浏览器本地响应交互并计算结果，用户确认后再将结果作为下一轮草稿提交给 Agent。

## 协议格式

模型输出标准 Markdown，穿插 ` ```xg-ui ` 围栏块：

```xg-ui
{
  "version": 1,
  "id": "report-plan",
  "title": "报告处理计划",
  "children": [
    { "type": "slider", "id": "batchSize", "label": "每批处理数量", "min": 4, "max": 16, "value": 8 },
    { "type": "metric", "label": "总批次数", "value": { "op": "ceilDiv", "args": [48, "$batchSize"] }, "unit": "批" },
    {
      "type": "button",
      "label": "填入执行指令",
      "action": {
        "type": "fill_prompt",
        "template": "请按每批 {{batchSize}} 份（共 {{batches}} 批）处理报告。",
        "vars": { "batches": { "op": "ceilDiv", "args": [48, "$batchSize"] } }
      }
    }
  ]
}
```

- **流式激活**　解析器保留已完成的段落和卡片，只扫描追加的行及未确定的尾行。模型改写前文时重新解析。围栏闭合后挂载，流式追加和轮询时保留控件、焦点与输入值。每个组件只在它读取的字段变化时更新。
- **错误降级**　非法 JSON、未知版本、超限或渲染异常只影响当前卡片。回答结束时未闭合的围栏会显示为原文，后续消息不会跨尝试补齐它。
- **计算与作图**　滑块以最小值为起点，默认值、恢复值、操作写入和草稿都使用同一步长与范围。多条折线按标签首次出现的顺序共享横轴，缺失点留空，单条线的标签须唯一。正负条形以零为界。

## 23 个通用组件

| 类别 | 组件 `type`（兼容 `PascalCase` / `snake_case`） |
| --- | --- |
| 布局 | `stack`、`row`、`grid`、`divider` |
| 信息展示 | `text`、`metric`、`badge`、`progress` |
| 数据展示 | `table`（排序/筛选/选行）、`bar_chart`、`line_chart`（纯 SVG） |
| 用户输入 | `slider`、`select`（分段/下拉）、`checkbox`、`input` |
| 内容组织与比较 | `tabs`、`accordion`、`diff`（行级 LCS 对比）、`compare`（多方案对比选型） |
| 操作与任务 | `button`、`suggestion`、`checklist`、`steps` |

## 本地计算与安全边界

- **零任意 JavaScript 执行**：不使用 `eval`、`new Function` 或 `innerHTML`；仅允许白名单纯表达式（`add`/`sub`/`mul`/`div`/`ceilDiv`/`floorDiv`/`mod`/`round`/`ceil`/`floor`/`abs`/`min`/`max`/`clamp`/`sum`/`avg`/`pct`/`formatNumber`/`formatCurrency`/`formatPercent`/`concat`/`join`/`len`/`eq`/`neq`/`gt`/`gte`/`lt`/`lte`/`and`/`or`/`not`/`if`/`coalesce`/`includes`/`match`/`count`/`countWhere`/`filter`/`sortBy`/`slice`/`pluck`/`mapScale`），内置深度、操作步数与原型污染防护。
- **权限隔离**：按钮动作仅限 `set_state`、`reset_state`、`fill_prompt`、`queue_draft`。模型生成的界面**不能**直接调用工具、批准审批、删除记忆或自动发送消息；所有真实执行仍经由用户确认与原有审批/幂等收件箱链路。

### 资源限制

每段回答文本最多激活 8 张卡，每卡 JSON 不超过 64 KiB、200 个组件节点、14 层嵌套。选项、列表项、页签和列合计不超过 512 项，单个列表最多 256 项。

单表最多 500 行、32 列、2,000 个单元格。条形图最多 200 项，折线图最多 12 个系列共 500 点。同一张卡的表格单元格、条形、折线点及差异行合计最多 4,000 项。重复刷新按当前数量计算。表达式限制为 16 层及 256 次操作，拼接和模板展开结果限制为 65,536 个 UTF-16 代码单元。

## 状态持久化与断点恢复

- **三层隔离**：
  1. 模型原始回答（含 `xg-ui` 原文）留在 `.jsonl` / `.runs`；
  2. 用户交互状态独立保存在会话旁路文件 `<session>.ui.json`（`GET`/`PUT /sessions/{id}/ui-state`，上限 128 KiB，随 `DELETE /sessions/{id}` 同步清理），永不污染模型上下文与压缩摘要；
  3. 已提交指令继续走 Persistent Inbox 与审批流程。
- **回答归属**　状态键为 `<turn>:<step>:<attempt>:<componentId>`。重放运行日志时从原始 Answer 记录恢复回答所属的尝试编号。继续生成保留旧卡片的选择，重新生成使用新的作用域。已提交的回答通过 `answerScopes` 与 `uiState` 恢复。
- **开关**　Web 新会话默认开启，创建前可关闭。API 创建会话时需明确传入 `enableUi: true`。关闭时不注入提示、不挂载组件，服务端拒绝交互状态写入。演示模式只在本地交互。
- **保存与冲突**　蓝点表示状态待保存。页面在本标签页的 `sessionStorage` 中暂存未确认的字段差异，刷新时重新提交。浏览器禁用存储或关闭标签页时，未确认的修改可能丢失。已确认的修改以服务端记录为准。
- **异常恢复**　若读不到交互状态，`uiStateUnavailable` 为真，会话正文仍可访问，本页交互仅临时有效。在「交互组件」设置中选择「备份并重置交互状态」时，`DELETE /sessions/{id}/ui-state` 只会将不可用的文件移为同目录的 `.bak`。健康状态拒绝重置。备份需自行保管。
- **草稿保护**　非空草稿会保留原文，新指令追加到末尾。提示中的「撤销」可以恢复原稿及选择范围。切换会话或继续编辑后，撤销不会覆盖新内容。

页面通过 `PUT /sessions/{id}/ui-state` 仅提交编辑过的字段。例如将已保存的每批数量 8 调到 10 时发送以下请求体。

```json
{"scopeKey":"1:1:1:report-plan","expected":{"batchSize":8},"state":{"batchSize":10}}
```

`expected` 和 `state` 的键的并集决定本次要更新的字段。旧值缺失表示预期字段尚未保存，新值缺失表示删除，显式 `null` 是有效值。不同字段可以合并，已达到目标值的请求可重放。同字段冲突返回 HTTP 409，页面提示用户并重新读取，只重试未冲突字段。省略 `expected` 时兼容旧的整卡替换方式。

## 快速体验与验证

打开本地服务后的 `#demo`（如 `http://127.0.0.1:3000/#demo`），允许编辑审批即可体验“工具调用链 + 流式 `xg-ui` 滑块交互 + 填入指令草稿”，无需配置 API Key。

```powershell
node --test crates/pi-server/web/events.test.mjs crates/pi-server/web/ui/ui.test.mjs
cargo test --locked -p pi-server --test server_test intelligent_ui::
cargo build --locked -p pi-server --bin pi-server
node crates/pi-server/tests/browser/intelligent-ui.cjs
```

浏览器脚本需要 Node.js 22+、Chrome 和 `playwright-core`，可用 `CHROME_PATH`、`PLAYWRIGHT_CORE` 和 `PI_SERVER_BIN` 指定位置。脚本会在独立临时目录启动服务与模拟模型，执行原评审的 16 项检查及撤销、备份重置两项补充检查。它只访问测试会话，无需真实模型密钥。

真实模型抽查可使用相同协议提示，分别要求生成 48 份报告的批次数计算器、两组三个月的数据折线图，以及仅回复“好的”。检查每批从 8 调至 10 时批次数从 6 变为 5、草稿包含当前值、折线图有六个正确的点，简单回复不生成组件。此项与固定样本回归分开记录。
