# 时间线、任务与断点恢复

## 在浏览器中使用

打开首页会进入工作区的主聊天。顶部 BOT 按钮打开任务面板，包含任务、主题、权限和身份。左上角的历史按钮可以找回旧会话。旧链接 `#session/{sessionId}` 和 `#demo` 仍可使用。

- **普通聊天**　直接在主界面发送消息。打开「主题」可以查看已整理的主题、搜索标题、核对原文，也可以手动触发一批提取。选择「继续聊」后，输入框上方显示当前主题。关闭主题标签即可回到普通聊天。
- **新建任务**　在「任务」中选择「新建任务」，或在主题详情中选择「创建任务」。默认用已归档的资料，勾选「先用模型整理最近的聊天」会先尝试整理待归档消息。创建后可在输入框上方查看关联的任务简报。发送第一条消息才开始执行。
- **并行执行**　运行期间可以回到主聊天或切换到另一任务。时间线在轮次之间插入任务卡片，展示状态、步骤、近期工具和输出片段。点击「进入任务」查看完整记录，在所属任务内审批、补充指令、暂停或恢复。输入框上方的快捷入口可以直接切换到正在执行或待处理的任务。草稿按任务或主题分别保留在当前页面。
- **较早任务**　默认展开 24 小时内最近的 3 项普通任务，其余折叠为单行摘要。执行中、等待审批和待恢复的任务优先展开展示。点击卡片标题展开或折叠，进入任务可以读取原会话。折叠只影响显示。
- **刷新页面**　页面通过时间线获取服务端已打开任务的状态和步骤数，针对运行中的任务重新读取会话快照，约每 1.2 秒刷新一次，直到结束。不会再次发送原指令。任务回答摘录仅保留在当前页面，刷新后的历史卡片使用已有的首条消息摘要。服务重启后，尚未重新打开的历史任务需要进入任务查看准确的恢复状态。

任务卡片与工具进度不会写入主聊天的消息数组，也不会作为提示词送给模型。

## BOT 身份与权限

点击顶部 BOT 的「身份」或头像旁的编辑按钮，可以设置名称、角色与职责、长期需求和话术偏好。同一工作区的聊天、普通任务和预定任务共用这些设置。旧的本机名称只用于初次展示，保存后以服务端为准。长期需求由用户直接维护，与自动提取的记忆分开。

「权限」面板包含三类工作区设置。

- **工具**　每项工具可以继承现有权限策略、要求每次审批或禁用。继承仍受服务端工具集和会话模式限制。每次审批不接受历史的同类放行。子代理无法直接完成需要人工审批的操作，须交回主任务。会话模式仍可单独切换，变更写入运行日志。
- **Skill**　沿用原有目录和 `--skill-dir`，默认保留已加载的技能。关闭后不再向新的模型步骤提供该项说明。只清理模型请求中的旧技能目录，不改写聊天原文或历史工具回执。技能开关管理上下文，不能替代文件访问控制或操作系统隔离。
- **MCP**　通过 `--mcp-config` 指定受信任的 TOML 文件。服务默认关闭，开启后每个服务只有一个工具入口。模型请求 `list`、`describe` 或 `run` 时才连接，复用 Tool Hub 做发现和参数检查。`run` 必须逐次审批。连接配置变化后标识也会变化，需要重新启用。

例如在服务端准备以下配置文件，按需保留其中一项并替换成本机实际地址或命令。

```toml
[servers.finance]
url = "http://127.0.0.1:8800/mcp"

[servers.documents]
command = 'C:\Tools\documents-mcp.exe'
args = ["--stdio"]
```

```powershell
go run ./cmd/xgbot --mcp-config "C:\XGbot\mcp.toml" --skill-dir "C:\XGbot\skills"
```

支持 Streamable HTTP 和 stdio。每次操作使用独立连接，不保留跨调用的远端会话。命令在服务端工作目录以服务进程的身份执行，请只加载可信的配置和程序。切勿把配置文件交给不可信的写入方。浏览器只接收服务名称和标识，不能通过 BOT 接口提交 URL、命令或参数。这里的权限针对单个工作区，不提供多账户隔离。

### 运行中和恢复时的处理

| 变化 | 当前轮次与断点 | 下一轮 |
|---|---|---|
| 修改角色、长期需求或话术 | 沿用开始时的身份，已准备的模型请求沿用原始快照 | 使用新身份 |
| 新增工具、开启 Skill 或 MCP、放宽工具审批 | 保留轮次开始时的上限，不在中途提权 | 读取当前配置 |
| 禁用工具或 MCP | 重新检查尚未开始的调用，撤销本服务上对应的待审批请求。已开始的操作正常收尾，保留回执 | 不再提供对应工具 |
| 停用 Skill | 后续新步骤过滤目录，精确重试遇到已停用的快照技能会返回 409 | 使用剩余技能 |
| 已有工具回执 | 恢复时复用，已核实的完整批次即使卸载 MCP 也可继续 | 不重复派发旧操作 |

精确重试或重新生成需要快照中的工具仍然可用且声明一致。如果不满足，恢复接口在推进游标前返回 409。可以恢复原配置再继续，或者新建任务按当前权限处理。旧日志没有身份快照时，只能使用已有的请求快照和当前策略。服务无法撤销外部已经发生的操作，MCP 调用后丢失响应会停在原步骤，先核实远端结果，再通过原有恢复流程继续。

`GET /bot` 返回当前 `profile` 和可选的 `tools`、`skills`、`mcp`。修改时将整个 `profile` 连同原 `revision` 作为 `PUT /bot` 的请求体。并发修改返回 409，重新获取后再编辑。工具映射中的 `ask` 和 `deny` 分别表示逐次审批与禁用，省略表示继承。`disabledSkills` 存技能名，`enabledMcp` 存已启用服务的 ID。配置保存在会话目录的 `.bot-<工作区标识>.json`，每轮开始时的设置保存在原运行日志。请勿在身份资料中写入密钥。

相关实现见[工作区角色和权限](../internal/server/bot.go)、[MCP 适配](../internal/server/mcp.go)和[回归测试](../internal/server/bot_test.go)。

## 预定任务与错过的执行

从顶部 BOT 打开「任务 → 预定任务 → 新建预定任务」。可以选择单次、每天或自定义五段 Cron，填写执行指令，留空时使用任务名称。服务运行时会自动执行，关闭浏览器没有影响。服务停机时无法执行，启动时会检查错过的计划。旧浏览器提醒只显示为「未启用」，逐条确认保存后才会自动执行。

例如，先用 `PUT /timeline` 取得工作区 ID，然后向 `POST /schedules` 发送以下内容。网络重试时沿用同一 `Idempotency-Key` 和请求体。

```json
{
  "timelineId": "<当前时间线 ID>",
  "title": "工作日早报",
  "prompt": "汇总工作区里昨天更新的文档，列出待跟进事项。",
  "cron": "15 8 * * MON-FRI",
  "timezone": "Asia/Shanghai",
  "misfire": "latest"
}
```

该计划在上海时间周一至周五 08:15 触发。五段依次为分、时、日、月、星期，时区使用 IANA 名称，接口默认 UTC。单次计划用未来的 `at` 替换 `cron`，单位为 Unix 毫秒。网页按浏览器本地时间输入单次计划。

| 操作 | 行为 |
|---|---|
| `GET /schedules` | 查看计划、下次触发时间 `nextAt`、上次触发时间 `lastAt`、任务 `lastTaskId` 及最近一次跳过时间 `skippedAt` |
| `PUT /schedules/{id}` | 替换计划定义，保留暂停状态。仅修改名称、指令或补跑策略时保留原触发时间 |
| `PATCH /schedules/{id}` | 传 `{"enabled":false}` 暂停，传 `{"enabled":true}` 恢复。恢复时从未来的时间开始，暂停期间不补跑 |
| `DELETE /schedules/{id}` | 停止后续调度，保留已创建的任务。要中止当前执行，请进入相应任务操作 |

- **重启补跑**　默认 `latest` 只补最近一次到期的执行。选择 `skip` 时，如果最近一次已迟到至少 60 秒就跳过，保留一分钟以内的调度容差。单次计划触发或跳过后结束。周期计划进入下一个未来时刻。
- **运行隔离**　一次触发对应一个独立的 Task 和 Session，使用普通任务的默认权限和审批流程。指令应包含必要背景，不自动带入主聊天或按标题关联主题。不同计划可以并行，同一计划的上次执行仍在运行、暂停、等待审批或需要恢复时，后续触发等待，解除阻塞后按同一补跑策略处理。可从 Timeline 卡片或计划内的「查看上次执行」进入原任务。
- **断点恢复**　服务先在工作区计划文件中写入 `pendingAt`，按计划 ID 和计划触发时间生成固定的 Task ID，再写入 Turn 日志。中途重启会继续同一次派发，复用已经建立的 Task。已有 Turn 时不重发原指令。中断的 Turn 在原任务中按现有断点恢复，沿用模型输入快照和已记录的工具结果。外部写入已经发生但工具回执尚未落盘时，仍需核对实际结果，不能仅凭调度记录保证外部操作恰好执行一次。
- **存储**　计划和指令保存在会话目录中的 `.schedules-<工作区标识>.json`。任务的 `scheduleId` 和 `scheduledAt` 写入 Session 头，补跑时保留原计划时间。备份或迁移时请一起保留计划文件、Session 和运行日志。请勿将密钥写在计划指令里。

相关实现见[计划接口](../internal/server/schedules.go)和[服务端调度](../internal/server/scheduler.go)。

## 一个工作区，一条时间线

Go 服务按会话目录和工作目录确定当前工作区。Timeline 只汇总聊天入口和任务引用。普通聊天使用 `chatSessionId`，每项任务拥有独立的 `sessionId`。标题可以用于匹配主题，同名任务仍然可以各自执行。对话历史、工具回执、Inbox、预算、审批和界面状态都沿用原有的 Session 机制。工作区记忆、文件和外部系统仍然共享。

| 请求 | 用途 |
|---|---|
| `PUT /timeline` | 初始化主聊天，首次返回 201，重复调用返回已有映射和 200 |
| `GET /timeline` | 返回 `id`、`chatSessionId` 和按更新时间排列的 `tasks`。已打开且有执行记录的任务附带 `status` 与 `step`，不返回消息原文。未初始化时返回 404 |
| `POST /tasks` | 传入 `timelineId` 和 `title`。可选 `topicId` 指定主题。默认只用已有索引，`extractTopics: true` 先处理一批待归档聊天 |
| `GET /tasks/{taskId}` | 取回任务标题、所属时间线、执行 Session 和时间信息 |
| `GET /tasks/{taskId}/brief` | 查看创建时冻结的目标、主题版本和原文证据。没有关联主题时返回 404 |
| `GET /sessions/{sessionId}` | 查看会话、执行游标和审批，以及适用的 `timelineId`、`taskId`、`topicId` |
| `GET /topics?q=北店` | 按标题查找主题，省略 q 可列出当前聊天分支的全部主题。返回分主题摘要和待提取片段数 `pending` |
| `GET /topics/{topicId}` | 查看主题和每条原文的消息 ID、片段编号、角色与时间 |
| `POST /topics/extract` | 在聊天空闲时处理一批。若仍有 `pending` 可继续调用。已归档的片段不会重新提取 |

例如，在已经启动的本地服务上执行以下 PowerShell 命令。最后一行会向模型发起一次任务请求。

```powershell
$base = 'http://127.0.0.1:3000'
$timeline = Invoke-RestMethod -Method Put -Uri "$base/timeline"
$headers = @{ 'Idempotency-Key' = [guid]::NewGuid().ToString() }
$body = @{ timelineId = $timeline.id; title = '月度经营分析' } | ConvertTo-Json
$task = Invoke-RestMethod -Method Post -Uri "$base/tasks" -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body
$prompt = @{ message = '列出月度经营分析需要收集的字段' } | ConvertTo-Json
Invoke-RestMethod -Method Post -Uri "$base/sessions/$($task.sessionId)/prompt" -ContentType 'application/json; charset=utf-8' -Body $prompt
```

创建请求遇到网络中断时，复用同一个请求头和标题。相同键返回已有任务，标题冲突返回 409。多进程同时更新映射时，未取得锁的一方会收到 409 忙碌提示，可以用原键重试。未传键时每次请求都创建新任务。

后续追问、暂停、恢复和中途干预继续调用该任务 Session 的现有接口。不同 Session 可以并发运行。同一 Session 正在执行时，通过 `/steer`、`/interrupt` 或 `/follow-up` 追加指令。运行和步骤的 SSE 生命周期事件携带归属 ID，客户端可据此更新对应任务卡片。任务切换不向主聊天注入工具记录。

映射写在 Session JSONL 文件头，沿用可重建的索引。旧会话保留原状。删除任务 Session 后其卡片随之消失。主聊天仍有关联任务时，删除请求返回 409，防止留下找不到归属的任务。

## 主聊天如何归档与召回

Topic 是主聊天当前分支上若干原文片段的索引，同一条消息中的不同句子可以分属不同主题。索引引用原 Session 里的消息，随着运行日志一起恢复。旧分支和工具回执不参与新分支的主题检索。主题版本 `revision` 表示当前分支已归入这个主题的片段数。引用原文时以 `entryId` 和从零开始的 `part` 为准。

主聊天积累 6 轮待处理用户输入，或距离上一次用户消息满 6 小时，会在下一轮问答前尝试提取。L3 压缩也会先归档即将移出的历史。每批最多 24 个片段，每段最多 512 个字符。使用当前会话配置的模型，只发送这批文字与候选主题标签，不提供工具。运行中的提取占用一次模型调用预算，不领取 Inbox，也不增加用户步骤数。没有后台定时器。独立任务和普通旧 Session 保留原压缩流程。

模型只能返回分组和跳过的编号。新主题名必须有用户原文依据。更新已有主题需要明确提及名称或用户指定的主题 ID。重复、越界、缺少来源或与已知主题冲突时，整批不提交。手动提取返回 409，普通问答可以继续。常规批处理会等下一个 6 轮节点再试，空闲召回、压缩和手动提取可提前触发。明确跳过的片段保留在聊天原文中。模型仍有可能误判语义，尤其是同名项目或没有主语的追问。

主聊天的 L3 公共摘要只记录索引提示，每个主题单独从原文选取摘录。待处理前缀未归档完时推迟压缩。跨天再次提到唯一匹配的主题名时取回其摘录，多个匹配不会自动任选一个。也可以向主聊天的 `POST /sessions/{chatSessionId}/prompt` 传入 `{"message":"继续核算租金","topicId":"…"}`。召回时裁剪的是本次请求可见的历史，不删除原文。未切换主题的近期普通聊天依然可以包含多个话题。工作区长期记忆和工作区提示独立于 Topic。

## 从聊天建立任务

参考 [OpenBot 的任务委派设计](https://github.com/CopilotKit/OpenBot/blob/8884da6898dc21c8e5184349ce2a6471b2194ff9/shared/orchestration.ts#L112-L117)，新任务只带一份可独立使用的简报，后续追问继续投递到任务自己的 Session。

例如聊天刚提到北店和南店，尚未达到自动归档门槛，可以这样创建任务。

```json
{
  "timelineId": "<当前时间线 ID>",
  "title": "核算北店月租",
  "extractTopics": true
}
```

如返回仍需继续提取的 409，复用原来的 `Idempotency-Key` 再次请求，直到处理完剩余批次。已经创建的任务会直接返回，不再次提取。若已知主题 ID，可显式指定 `topicId`。没有唯一标题匹配且未指定 ID 时会创建不带简报的任务。

Task Brief 从一个主题内按目标相关性、用户来源和时间选取证据，去重后按时间顺序排列，最多 8 段、合计 2048 个原文字符。简报连同创建时的主题版本和来源写入任务运行日志。聊天后续的修改、回退和压缩不会覆盖这份副本。若需更正已创建任务，请在该任务中补充更正。主聊天内，明确选中主题后发送的更正可以在下一批归档前参与该主题的召回，不改变已提交的主题版本。

## 恢复时使用哪个上下文

1. 新步骤先完成压缩和记忆选择，再同步 Session 文件并写入运行日志。日志采用公共前缀和新增消息保存模型输入，系统提示词与工具声明仅在首次出现或变化时写入。摘要调用计入模型调用预算，独立于可恢复的用户步骤。
2. 未得到有效回答的步骤重试，或截断后选择 `regenerate`，都复用已保存的模型输入和思考级别。快照包含已注入的主题摘录或任务简报，步骤报告记录适用的 `chatStart`、`topicId`、`topicRevision` 和 `chatSessionId`。期间跳过压缩、主题提取与召回、记忆检索和 Inbox 领取。重试增加模型调用次数，保持原步骤编号。模型输出仍然可能变化。
3. 选择 `continue` 或进入下一步时使用新的上下文。临时记忆和工作区提示不会作为用户消息写回会话树。
4. 恢复时新增的工具不会进入旧请求。旧工具已移除或声明改变时，服务在推进恢复游标之前返回 409。当前宿主权限检查仍然有效，API 密钥继续从当前配置解析。
5. 旧日志没有保存工具声明时，沿用会话配置和当前工具，复用日志已有的消息。旧日志缺失的信息无法补回。

相关实现见[时间线](../internal/server/timeline.go)、[主题索引与简报](../internal/server/topics.go)、[步骤日志](../internal/server/checkpoint.go)和[请求分派](../internal/server/state.go)。

## 展示策略、交互回传、图表导出与可选高级渲染

- **展示策略与溯源契约**　启用交互式回答（`enableUi: true`）后，服务端在每轮首步执行确定性展示路由（[ui_strategy.go](../internal/server/ui_strategy.go)），按任务意图区分 `text`、`table`、`openblocks`（试算器/折线/柱状/对比）与 `advanced_html`（流程图/饼图/雷达/散点等），并将策略写入 `contextReport["presentation"]` 与步骤快照，保证断点重试完全一致。普通聊天不附加额外提示。
- **语义交互回传与深浅主题同步**　OpenBlocks 主通道自动跟随宿主 `data-theme`（浅色/深色/跟随系统）实时更新调色板，不重载控件且保留已调整值；交互栏自动提取控件中文标签与单位，提供「填入草稿」与需用户主动点击的「按此方案追问」，严禁沙箱脚本自动发送消息。混排的 Markdown 文档卡与快捷追问一并保留。
- **可视化与图表导出**　渲染完成的 OpenBlocks 视图和高级沙箱视图右上角提供「导出」菜单（[openblocks_export.mjs](../web/ui/openblocks_export.mjs)），支持导出 2x PNG 图片、解析主题色后的独立 SVG 矢量图、UTF-8 BOM 数据 CSV、独立离线 HTML 快照及复制 HTML。
- **可选高级渲染沙箱**　在「设置 → 通用与交互」中提供「高级可视化沙箱（可选）」开关。开启后，` ```html-widget ` 块在独立 CSP 的无同源沙箱页面（`/ui/widget-sandbox.html`，`sandbox="allow-scripts"`、`connect-src 'none'`）中运行，通过 nonce 校验的 `postMessage` 桥接支持高度自适应、深浅主题同步、导出及只填草稿的 `window.xgbot.sendPrompt(text)`；关闭后自动降级为普通代码块。

相关实现见[展示策略](../internal/server/ui_strategy.go)、[OpenBlocks 适配](../web/ui/openblocks_adapter.mjs)、[图表导出](../web/ui/openblocks_export.mjs)和[高级沙箱渲染](../web/ui/advanced_widget.mjs)。

## 前端验证

使用已安装 Playwright 和 Chromium 的 Python 环境。可通过 `CHROME_PATH` 指定本机 Chrome。以下四组浏览器检查使用临时工作区和本地模拟模型。

```powershell
node --test "web/*.test.mjs" "web/ui/*.test.mjs"
go build -o "$env:TEMP/xgbot-ui-check.exe" ./cmd/xgbot
python tests/browser/intelligent_ui_e2e_perf.py --bin "$env:TEMP/xgbot-ui-check.exe" --timeline-only
python tests/browser/intelligent_ui_e2e_perf.py --bin "$env:TEMP/xgbot-ui-check.exe" --schedule-only
python tests/browser/intelligent_ui_e2e_perf.py --bin "$env:TEMP/xgbot-ui-check.exe" --bot-only
python tests/browser/intelligent_ui_e2e_perf.py --bin "$env:TEMP/xgbot-ui-check.exe"
```
