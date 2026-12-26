# XGbot 的轮次、步骤与故障恢复

Go 服务的任务归属、接口示例和快照兼容规则见[时间线、任务与断点恢复](timeline-and-recovery.md)。

## 从一次记账任务看恢复边界

用户让 XGbot 读取账单、追加一条账目并生成摘要。服务接受一次 `POST /sessions/{id}/prompt`，创建一个 Turn。每次准备好一份新的模型输入，就形成一个 Step。用已冻结的输入重新请求模型时，仍属于同一个 Step。一个 Step 可以有零个、一个或多个工具调用。单个调用有自己的执行记录，能区分同一批中已经完成、尚未开始和结果不确定的操作。

```text
Turn 1
  Step 1    请求 → 回答 → read 账单 → 返回文件内容
  Step 2    请求 → 回答 → A 保存附件、B 追加账目、C 生成报告
                            ✓ 收到回执   ? 进程退出   · 尚未开始
  Step 3    请求 → 生成摘要
```

如果在 B 已写入，但回执尚未存入本地时退出，重启后应核对 B。若外部账本已存在对应记录，就把单号作为结果补录。服务复用 Step 2 已完成的模型回答和 A 的回执，按原有调用顺序组装 A、B、C 的结果，只实际执行 C。随后模型接收 Step 3 的输入。若 Step 3 的请求断线，则重发该步已准备好的输入，前两步不再执行。

## 同一步的工具如何分组

调度器沿模型声明顺序扫描。相邻且明确声明 `ToolExecutionMode::Parallel` 的工具每组最多 4 个。每组全部结算后，再开始下一组。内置 read、grep、find、ls、current_time 允许并发。write、edit、Shell、tool_hub、子 Agent 以及没有声明的扩展工具默认独占。全局 `Sequential` 仍强制一次执行一个调用。独占范围限于当前循环的这一批调用，多个会话之间仍需要文件写入队列或业务锁。

例如，`read A → grep B → write C → read C` 的前两项可以同时执行。第三项等待审批期间，最后一次读取尚未开始。批准并写入后读取新内容，拒绝后读取原内容。若写入结果不确定，后面的读取保持待执行，等核对后再恢复。

工具完成事件和回执随完成顺序产生。传给模型的结果和轨迹中的调用按原始声明排序。恢复使用同一分组算法，已完成的调用占据原位置，直接复用回执，不重新执行工具或审批。新日志在请求准备时记录允许并发的工具名单，恢复时核对声明，发生变化时返回 409，游标保持不变。旧日志没有这份名单，仍可按当前声明恢复。

扩展作者需独立判断两个问题。允许与其他调用同时运行时才声明 `Parallel`。允许在进程退出、缺失回执后再执行一次时才声明 `ToolReplayPolicy::Safe`。两者互不推导。

分组参考 DeepSeek Harness 的[批量调度](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/tools/src/batch.ts#L39-L80)和[并发声明](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/tools/src/pipeline.ts#L162-L180)。XGbot 采用固定大小的分组，便于恢复时复现边界。

## 在安全边界暂停

给 `/prompt` 附上 `budget` 可限制本轮步骤数、模型请求数、工具启动次数或截止时间。也可以对运行中的轮次调用 `/pause`。等待现有操作收尾后，通过 `/resume` 继续。详见[单轮预算与安全暂停](run-budget.md)。

## 达到模型输出上限

对有状态的 HTTP 会话，模型返回 `length` 时，保留已有回答。即使工具参数看似完整，也跳过该回答中的全部工具，并为每次调用配对一条未执行的错误结果。此时不自动请求模型，也不提交本轮的记忆计划。

在 `run_end`、会话的 `run` 和 `/turns` 中，可区分以下字段。

| 字段 | 截断时的值 | 含义 |
|---|---|---|
| `stopReason` | `length` | 最近一次模型回复的停止原因 |
| `stepStatus` | `truncated` | 这一步已保存截断回答并结算跳过的调用 |
| `status` | `incomplete` | 整个任务尚未完成，等待用户决定 |
| `endReason` | `output_limit` | 本次运行停下的原因 |

运行中的 `endReason` 为空。其他结束原因有 `stop`、`tool_terminated`、`model_error`、`needs_review`、`failed`、`aborted`、`interrupted`、`user_pause`、`budget_exhausted`、`pre_step`、`loop_guard` 和 `request_error`。优先依据 `status` 判断任务是否完成，检查 `needsReview` 确定是否需核对工具结果。

在网页中选择“继续生成”或“重新生成这一步”。使用 API 时，将最新游标和所选的 `action` 一同 POST 到 `/sessions/{id}/resume`。例如，以下请求会继续生成。

```json
{"turn":1,"step":2,"attempt":1,"action":"continue"}
```

- `continue` 保留截断内容与跳过回执，附上一次续写指令，进入同一 Turn 的新 Step。模型可以在新回复中重新提出完整调用。
- `regenerate` 从本 Step 冻结的模型输入重新生成，增加 Attempt，保持 Step 编号。原截断回答和跳过回执保存在步骤快照的 `truncatedAttempts` 中。此前 Step 已完成的工具不会被重放。

两种选择都先写入运行日志。若在决定落盘后再次崩溃，按最新 `interrupted` 游标做普通恢复即可。只有 `incomplete` 需要 `action`，普通恢复应省略它。旧游标不能重复提交。若续写再次达到输出上限，需再次决定。重新生成沿用原始输出上限，不能保证模型返回相同内容。

截断处理参考 oh-my-pi 的[跳过回执](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/agent/src/agent-loop.ts#L1966-L1995)和 DeepSeek Harness 的[整轮结束原因](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/agent-loop/src/agent.ts#L353-L361)。上述手动选择适用于带运行日志的会话。直接调用不带 StepRecorder 的底层 Pi 循环时，截断的工具调用仍会配对错误结果并按原有流程请求下一次模型回复。

## 运行中追加指令

向 `POST /sessions/{id}/steer` 或 `POST /sessions/{id}/follow-up` 发送消息。前者在下一次新模型请求前投递，后者等本次工具循环和调整指令收尾，再进入后续步骤。两者仍属于原来的服务端 Turn。调整指令不会撤销已经发出的请求或已执行的工具。

要跳过本批剩余调用并优先调整，请用 `POST /sessions/{id}/interrupt`，必须携带运行中的 `turn` 和 `message`。干预与普通调整共享收件箱和幂等键。若检测到连续无进展，服务也会在下一步请求前暂停，允许通过 `/steer` 调整后再恢复。详见[无进展检测和批次干预](loop-guard.md)。

三种指令都只写入当前会话的 Journal 收件箱。Agent 在每个新步骤前最多领取一条，优先级依次为 `interrupt`、`steer`、`follow_up`，同类按接收顺序处理。领取只做临时保留。写入 `Prepared` 时，SQLite 在同一事务内保存用户原文、会话分支位置、消息 ID 和本步模型输入。事务提交后才向订阅者发布用户消息。模型使用的临时提醒不会写进用户原文。

```powershell
$key = [guid]::NewGuid().ToString()
$body = @{ turn = 1; message = "先检查日期" } | ConvertTo-Json
Invoke-RestMethod "$session/steer" -Method Post -ContentType "application/json; charset=utf-8" -Headers @{ "Idempotency-Key" = $key } -Body $body
Invoke-RestMethod "$session/inbox"
```

网页会自动携带当前 `turn` 和投递键。指定 `turn` 可防止迟到的请求进入下一轮，目标轮次已结束时返回 409。`/steer` 或 `/follow-up` 省略 `turn` 时可以在空闲期间预先排队。网络断开、未收到回执时请重用原键、目标和正文。相同键重发会返回同一 ID，已消费时还会返回首次消费的轮次和步骤。改换指令类型或正文再用同一键会被拒绝。不同键或未带键的两次提交视为两条指令，正文相同也如此。

| 退出时点 | 重启后的行为 |
|---|---|
| 入队记录已同步，HTTP 回执尚未收到 | 重发同一键可查询原回执 |
| 已从队列领取，尚未写入 `Prepared` | 消息仍待处理，恢复后重新领取 |
| `Prepared` 已同步，模型尚未回复 | 消息 ID 与请求一起提交，重试只重发原冻结输入 |
| 回答已写入 Journal，会话历史尚未写入 | 恢复时先补齐已保存的回答，再处理待投递消息 |
| 最后一次收件箱检查之后、任务结束记录之前接收了新消息 | 任务保留为可恢复的 `interrupted`，恢复时从已保存的回答继续 |

首次送入模型的逻辑请求只消费一次。提供商可能多次收到同一份重试请求，后续步骤也会保留对话历史。通过 `GET /sessions/{id}/inbox` 查看每个 ID 的 `consumed` 位置，空值表示待处理。会话快照的 `inbox` 只列待处理项，步骤中的 `inboxId` 指向该步首次消费的消息。

**从旧版升级时**，部分已送达的 `follow_up` 可能缺少 `inboxId`，收件箱里的 `consumed` 仍为空。V2.1.0 保留这些待处理记录。相同正文可能对应多条独立指令，无法据此自动补记消费位置。恢复旧的 `interrupted` 会话时，这些追问可能再次投递。涉及发消息、写文件等操作时，请先核对历史回答和工具回执。

## 停止和取消

`POST /sessions/{id}/abort` 接受 `{"turn":1}`。网页携带当前轮次。目标已变更时返回 409。旧客户端可省略请求体或发送空对象，此时针对请求到达时的活动轮次。

服务在会话锁内先同步 `abort`，再发送取消信号。已开始的工具有机会退出并上报结果，等待中的审批会撤回。停止会阻止尚未派发的调用，已放弃批次的空缺回执在恢复时按跳过处理。已启动的非幂等操作仍须核实 `needsReview`，停止不会回滚已经发生的外部操作。

- 若停止先于 `prepared`，未提交的领取会释放，新指令仍在收件箱。
- 若停止在 `prepared` 之后，保持原冻结输入与消费位置。停止先于 `model_dispatch` 时不增加派发次数。
- 若停止在派发后，保留已有用量。即使服务在 `end` 前崩溃，重启仍显示 `aborted`，显式恢复才会重新放行。
- 暂停会保留尚未执行的工作。需要跳过本批剩余工具并立即调整任务时，请用 `/interrupt`。

## 流式回答的恢复边界

每次可见正文发生变化时，服务端先把变化的后缀写入当前会话的 SQLite Journal，再广播 SSE。重复快照不会重复写入。按文本块保留原始 Unicode、空格和换行。片段记录不包含思考块、签名、图片或半截工具参数。模型正常结束后使用完整的 `Answer`，不额外展示同一份草稿。失败、中止或进程退出时，旧片段留在原尝试下，重试使用该步冻结输入。旧片段只用于展示。

会话快照和步骤快照中的 `outputs` 按 `turn`、`step` 和 `attempt` 隔离。每项的 `blocks` 是按顺序排列的正文块，流式草稿的 `seq` 为最近一次正文变化的日志序号。运行中显示 `streaming`，其余尝试独立标记为 `interrupted`、`failed` 或 `aborted`。选择重新生成后，先前达到上限的正文单独标记为 `truncated`。若完整回答已写入日志、会话树尚未保存就退出，会话快照可返回 `recorded` 供检查。恢复时复用已保存的完整回答。

服务端可以恢复已持久化的最新正文。断线时可能有部分文本已经落盘但尚未到达浏览器。日志不记录浏览器的实际阅读位置，也不重放每个 token 的显示时序。流式草稿和 `Prepared`、`Answer`、`Intent`、`Result`、`End` 等记录都保存在同一数据库。SQLite 使用 WAL 模式和 `synchronous=NORMAL`，进程退出后可以读取已提交的记录。突然断电时，最近提交的事务可能丢失。

消息投递参考 [OMP 的领取与释放机制](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/agent/src/types.ts#L45-L74)和 [DSH 的收件箱投影](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/agent-loop/src/inbox.ts#L91-L121)。尝试分离参考 [DSH 对中断输出的处理](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/agent-loop/src/agent.ts#L480-L515)。

## 失败后何时会自动重试

有状态 HTTP 会话的主模型由运行管理器控制重试。内置模型适配器对每次派发只执行一次生成请求。每个逻辑 Step 最多自动重试两次。恢复或重启后，已经使用的自动重试次数继续生效。用户仍可检查失败原因并显式恢复。

| 场景 | 处理 |
|---|---|
| 尚无输出时的临时故障，例如 429、503、网络异常或空回答 | 在预算内有限退避。优先采用服务端提供的 `Retry-After` 或 `retry-after-ms`。超过 60 秒时交给用户决定。没有提示时使用带随机抖动的指数退避 |
| 已产生正文后断流 | 按原尝试保存正文，等待手动恢复。再次生成使用原输入，旧片段不会传回模型 |
| 参数、权限、鉴权或已识别的账户额度错误 | 直接报告失败 |
| 上下文溢出 | 留给既有的压缩恢复逻辑处理 |
| 退避中暂停、终止、达到截止时间 | 唤醒等待，保留已发生的派发次数。未启动的请求不扣预算 |

失败回答先写入 Journal。等待前发出 `retry_wait`，其中 `retry.attempt` 表示刚失败的尝试，`retry.delayMs` 表示等待时间。等待结束并通过准入检查后，服务记录 `auto_retry`，递增尝试编号并发出 `attempt_start`。每次新尝试重新经过 Pre-Step 和派发检查，只有 `model_dispatch` 会计入模型调用次数。重试复用该 Step 的输入、工具回执和收件箱消费位置。退避期间收到的追加指令留给下一份新输入。

步骤快照的 `failedAttempts` 为每份失败回答标出 `attempt` 编号，`autoRetries` 列出已进入的自动重试及对应失败尝试、HTTP 状态和延迟。进程退出后仍需通过最新游标手动恢复。服务不会在重启时自行重新发出请求。

## 每次审批都有独立标识

`tool_call_id` 关联逻辑工具调用，`effectKey` 供外部系统做幂等处理。每次询问产生新的 `approval_id`。客户端应从本次 `approval_required` 事件或会话快照的 `pending_approvals` 读取两个 ID。即使调用名称和参数完全相同，也不能沿用旧的审批 ID。

```http
POST /sessions/{id}/confirm
Content-Type: application/json

{"tool_call_id":"call-1","approval_id":"<本次审批 ID>","decision":"approve"}
```

拒绝或修改参数后批准也需要这两个字段。旧客户端只传工具调用 ID 会收到 400。过期、错配或已处理的审批返回 409，当前待审批项保持不变。遇到 409 应刷新审批列表并再次征求用户决定，禁止自动把旧决定换到新 ID 上。审批完成、暂停撤回和取消都会发出带对应 ID 的 `approval_resolved`，审计日志也保留关联标识。

## 客户端怎样重连

以下接口供 `pi-server` 有状态会话使用。令 `$session` 指向已创建的会话。示例中的端口和 ID 请按实际会话替换。

```powershell
$session = "http://127.0.0.1:3000/sessions/<id>"
$turns = Invoke-RestMethod "$session/turns"
$t = @($turns)[-1]
$t | ConvertTo-Json -Depth 8
if ($t.step -gt 0) {
    $detail = Invoke-RestMethod "$session/turns/$($t.turn)/steps/$($t.step)"
    $detail.calls | ConvertTo-Json -Depth 12
}
```

- **只断了 SSE 连接**。后台可能仍在工作。先查 `GET /sessions/{id}` 的 `run` 和 `pending_approvals`。状态为 `running` 时继续查询，必要时使用当前待审批项的两个 ID 提交 `/confirm`。状态为 `completed` 时直接读会话消息。服务不重发已经流过的每个 token。
- **防重复提交**。给首次 `/prompt` 带上唯一的 `Idempotency-Key` 请求头，最多 128 个可见 ASCII 字符。重传同一请求时保持这个值。重复提交返回 409，可在 `/turns` 按 `idempotencyKey` 找到原任务。主动发起新任务要用新值。
- **执行中断**。服务重开未结束的任务时显示 `interrupted`。普通恢复适用于 `interrupted`、`failed` 和 `aborted`。遇到 `incomplete` 请按上节选择续写或重新生成。只可恢复最后一个 Turn 的最新位置。失败、中断或截断时，普通提示、分支和压缩会受到保护，避免覆盖恢复位置。
- **历史检查**。`GET /sessions/{id}/turns/{turn}/steps/{step}` 返回该步的模型输入、模型配置、完整回答、失败尝试和调用记录。读取历史不触发模型或工具。编号从 1 开始，首个模型请求准备完成前中断时游标的 `step` 为 0。

### 请求恢复

从最新游标复制 `turn`、`step`、`attempt`。同一位置只能提交一次，重试失败后需要重新获取游标。没有待核对调用时可直接提交空的 `resolutions`。

```powershell
$body = @{
    turn = $t.turn
    step = $t.step
    attempt = $t.attempt
    resolutions = @()
}
```

若 `needsReview` 有内容，请逐项查看 `calls` 的实际参数、嵌套调用记录和外部系统状态。对每个未知调用提供一次决定。比如已经在账本核实 B 有单号 R-42，且 `toolCallId` 为 B 时，可以这样补录。

```powershell
$body.resolutions = @(
    @{ toolCallId = "B"; outcome = "completed"; result = "已入账，单号 R-42" }
)
```

| outcome | 适用情况 | 接下来会发生什么 |
|---|---|---|
| `completed` | 已确认操作成功 | 需要填写真实结果。使用补录的成功回执，不执行原调用 |
| `failed` | 已核实失败，希望把错误交给模型处理 | 需要填写错误和已产生的影响。原调用不重放，模型可以提出新的调用 |
| `not_executed` | 已核实外部操作没有发生 | 使用已记录的参数重新进入执行流程。需要审批时重新询问 |

没有足够证据时让任务保持暂停。提交后返回 SSE。以下命令适用于 PowerShell 7，可在另一终端处理审批。

```powershell
$body | ConvertTo-Json -Depth 10 -Compress |
    curl.exe -N -H "Content-Type: application/json" --data-binary "@-" "$session/resume"
```

缺少必要的决定、游标过期、任务已完成、当前工作目录或工具声明不匹配时，服务拒绝继续。遇到 409 请重新检查状态和运行环境。给已完成的调用强行提供决定、重复提供决定或缺少必要的回执文本会得到 400。

## 持久化协议

- 默认数据库为 `.xgbot/xgbot.db`。其中 `sessions` 和 `session_entries` 保存会话树，`journal_records` 按会话记录执行顺序和收件箱投递，`session_ui_state` 单独保存交互卡片的控件值。备份时可先停服再复制整个 `.xgbot/` 目录。使用 `--db` 或 `--sessions-dir` 指向其他位置时，请一并备份相应的数据。
- 开始请求前记录会话分支位置、准备后的消息和工具声明。日志复用上一请求的相同前缀。完整模型消息先落盘，工具才允许执行。失败输出单独保留，恢复时从原位置开分支，不把失败回答加入新请求。重试首步不会再次注入工作目录、技能或触发压缩。
- 每个顶层工具在审批后、实际执行前同步写入意图，工具完成后单独记录结果。进程可能在两次写入之间退出。只有显式声明 `ToolReplayPolicy::Safe` 的调用可以在无回执时自动重试。内置的 read、grep、find、ls、current_time 采用这一策略。安全重试仍可能读到新内容。
- 默认工具在执行中返回 `Err` 时可能已经产生副作用，服务要求核对。预先拒绝的审批、参数校验失败、明确的 Shell 守卫拦截和工具主动返回的结构化错误属于已知结果，可以交给模型处理。外部写入若无法确认是否提交，工具应返回 `Err`，避免把不确定状态包装成普通业务错误。
- 工具调用快照中的 `effectKey` 由会话 ID、Turn、Step、调用 ID 组成，同一调用重试时保持不变。业务上同一笔账即使被模型用新的调用 ID 再次提出，也应由下游通过业务单号或唯一约束去重。
- `/prompt` 及 `/resume` 新增 `run_start` 或 `run_resume`、`step_start`、`step_end`、`run_end`。原来 Pi 风格的 `turn_start` 和 `turn_end` 仍表示单次模型循环。检查 `run_end.status` 判断整个任务是否成功。
- 会话级参数包括系统提示词、推理等级、模型窗口、输出上限、Web 工具开关和审批名单。重开时合并当前服务器要求的额外审批，子 Agent 和 tool_hub 内部工具也适用。凭据和模型请求头由当前环境提供。日志可能包含用户原文、文件内容、模型输出和工具参数，需按工作数据保护。

## 复现的范围

启用[长期记忆](memory-engineering.md)时，请一起备份 `memory.json`。同一轮次的重试会沿用原来的记忆写入计划。更正或遗忘影响未来检索，已经冻结的模型输入仍保持原样。

新步骤会在压缩、消息转换和扩展资料选择之后保存最终消息。用 `GET /sessions/{id}/context` 查看最后一步的压缩节点、资料取舍和校验值。单步接口中的 `messages` 是送入模型适配器的消息。旧日志中的 `request` 只能按旧规则重建，详见[上下文预算与压缩恢复](context-engineering.md)。

可以重建已记录的模型输入、回答、已确认入队的指令和工具结果。模型在流式回答中途断线时只能从该次请求的起点再生成，无法承诺剩余内容逐字相同。已经落地的外部写入不会被会话分支回滚。该机制不保存整个文件系统、外部服务、进程或模型内部状态。临时文件也可能被操作系统清理。

子 Agent 和 tool_hub 作为各自外层调用的一个恢复单元。日志记录内部派发和完成情况，主任务恢复时不递归重建子进程或子会话。子任务结果不明时先核对整个委派的副作用。无状态 `/complete`、直接调用低层循环以及历史任意分叉不提供这套服务端断点保证。

## 离线验证

```powershell
rustup run stable cargo test --offline --locked -p pi-server --test server_test recovery::
rustup run stable cargo test --offline --locked -p pi-server --test server_test delivery::
```

测试使用模拟模型与临时目录。独立进程在指定执行位置退出，检查重开后的未知写入、安全读取、排队消息、流式文本以及重试输入。
