# 无进展检测和批次干预

`pi-server` 沿用每轮的 `.runs`、持久收件箱、工具回执和步骤前检查。无需额外数据库或后台任务。

## 运行中如何调整

| 网页操作 | HTTP 接口 | 当前工具批次 | 后续动作 |
|---|---|---|---|
| 下一步调整，或直接按 Enter | `/steer` | 按原计划执行 | 下一次新请求带上指令 |
| 跳过剩余工具 | `/interrupt` | 已经启动的工作收尾，撤回待审批的顶层调用，为其余调用写入跳过回执 | 优先投递干预指令，继续同一轮 |
| 完成后再处理 | `/follow-up` | 按原计划执行 | 工具循环和调整指令处理完再投递 |
| 暂停 | `/pause` | 已启动的工作收尾，保留未启动的调用 | 手动恢复，待审批的调用重新申请 |
| 停止 | `/abort` | 请求取消，核实未确认的写入 | 禁止新派发，保留未消费指令 |

例如，在另一个 PowerShell 里给运行中的会话发送干预指令。将 `$session` 替换成实际会话地址。

```powershell
$session = 'http://127.0.0.1:3000/sessions/SESSION_ID'
$run = (Invoke-RestMethod $session).run
$key = [guid]::NewGuid().ToString()
$body = @{turn = $run.turn; message = '先不要写入，列出已经完成的检查。'} | ConvertTo-Json
Invoke-RestMethod "$session/interrupt" -Method Post -Headers @{'Idempotency-Key' = $key} -ContentType 'application/json; charset=utf-8' -Body $body
Invoke-RestMethod "$session/inbox"
Invoke-RestMethod "$session/turns"
```

`/interrupt` 需要非空 `message` 和当前正在运行的 `turn`。目标已经结束或轮次不匹配时返回 409。若丢失响应，用原请求体和同一个键重发。返回的 `id` 表示指令已持久化，`consumed` 指明首次包含该指令的请求位置。多条干预按接收顺序逐条投递，并优先于尚未领取的普通调整。已有模型请求会保留自己的冻结输入。

### 干预的安全边界

1. 工具的 `Intent` 和干预的 `Enqueued` 在同一把会话锁下提交。先拿到执行许可的调用可以完成，已启动的并行组等待所有在途结果。干预信号只唤醒等待审批的顶层调用。已经开始的复合工具及其内部操作仍按原有权限和审批规则收尾。外部操作耗时较长时，干预也需要等待。
2. 干预先落盘的调用无法获得新的执行许可。每个未执行的调用都写入普通 `Result`，其中 `isError=true`、`details.skipped="interrupt"`、`details.inboxId` 指向干预。模型按原声明顺序看到完整的调用与结果配对。跳过不消耗新的工具次数，已计入预算的派发保留原有用量。
3. 如果进程在干预落盘和回执落盘之间退出，重启会重建待投递的干预，继续阻止旧批次派发。已有回执直接复用，缺少的跳过回执在恢复时补齐。非幂等调用如果留下了意图却缺少可信结果，仍须先处理 `needsReview`。详见[断点恢复](turn-step-recovery.md)。
4. 只有下一份包含指令的 `Prepared` 才消费收件箱条目。预算不足、暂停、截断或模型请求失败时，仍按原协议处理。冻结输入的重试不会再次消费指令。跳过只对原批次的调用有效，后续模型仍可能提出新调用，权限控制继续生效。

## LoopGuard 的判定

检测对象是同一轮中已结算的顶层工具调用。按模型声明顺序比较工具名、实际参数、错误标志及模型可见的结果内容。参数对象忽略键顺序，保留路径、分页偏移等值。审批修改参数后使用实际授权的参数。调用 ID、耗时和时间戳等回执元数据不参与比较。

| `loopGuard.kind` | 触发条件 |
|---|---|
| `repeat` | 同样的调用连续返回同样的结果 |
| `error` | 同样的调用连续返回同样的错误，包括拒绝 |
| `poll` | `wait_agent` 或 `job_output` 使用相同参数轮询，输出不变 |
| `alternating` | 两种不同调用按 A、B、A、B 的顺序出现，各自结果未变，至少出现两轮 |
| `batch` | 至少三项的整个批次连续重复，按声明顺序比较每一项的输入和输出，按批数计 |

对于超过内联上限的工具结果，先对扩展过滤后的完整内容计算 `spillSha256`，再用头尾预览和临时文件指针替换正文。随机文件名不会干扰判定，预览中间被省略的内容变化仍会重置计数。原有运行日志缺少版本标记时沿用旧的两项检测窗口，新轮次的 `begin.guard_version` 为 1。

从连续 3 次起提醒模型，5 次起建议更换策略，8 次起在下一个新步骤开始前暂停。交替模式按工具调用总次数计。完整批次使用同样的 3、5、8 阈值，单次调用与整批判定同时触发时只报告最强的一项。检查发生在批次结算后，一个大批次可以超过阈值。读取新内容或换到新的参数会中断相同调用的连续计数。任务进度登记工具不计入，`ask_user_question`、新一轮和实际消费的用户指令重置窗口。

提醒通过上下文预算选取，随请求一起冻结。空间不足时可以省略提醒，暂停仍然生效。原始工具回执保持原样。`step_end`、`/turns` 和步骤快照中的 `loopGuard` 包含模式、次数、周期和最后的工具名。暂停时 `status=paused`、`endReason=loop_guard`，`pause.detail` 给出同一份诊断。

在网页输入新方向并按 Enter，或直接点「从断点继续」。API 客户端可以先向暂停轮次发 `/steer`，再按最新游标 `/resume`。直接继续会放行当前暂停点一次，下一批仍在重复时会再次暂停。

重启时按日志顺序重建最近两个调用、上一批的摘要和各自的计数。只在一批回执齐全且副作用已核实时推进一次。重放、重试、预算暂停、上下文压缩都不会清空累计次数。确认继续的决定复用 `Retry` 记录。此检测只能识别上述可观察的重复模式，无法判断语义等价的不同调用、结果正文包含动态时间戳的轮询或跨多个不同批次的长周期。建议同时设置[运行预算](run-budget.md)。

## 参考与验证

参考 [OMP 的工具循环检测](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/ai/src/utils/tool-call-loop-guard.ts#L160-L250)、[OMP 的批次干预](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/agent/src/agent-loop.ts#L3792-L3807)、[DSH 的重复提醒](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/guard/repeat-tool-reminder/src/index.ts#L199-L243)和 [DSH 的收件箱](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/agent-loop/src/inbox.ts#L91-L121)。

```powershell
cargo test --locked -p pi-server --test server_test guard::
node --test crates/pi-server/web/events.test.mjs
```
