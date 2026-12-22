# 单轮预算、Pre-Step 和安全暂停

一个 Turn 包含首次提交及之后的所有恢复。预算跟随这个 Turn，跨进程保留。在聊天页点输入框下方的「运行预算」设置下一轮的限制。未填写的项目默认不限，次数可以填 0，工具超时必须为正数。任务运行中可以点「暂停」，等状态从「收尾中」变为「已暂停」再继续。

如果希望已启动的工具收尾后直接按新指令继续，使用[批次干预](loop-guard.md)。跳过的调用不会新增工具用量。LoopGuard 在下一次新模型请求前也可触发 `loop_guard` 暂停，恢复仍要遵守原有预算。

## 长工具与子代理

例如，下面的请求给主任务 12 次模型派发、每个子任务 4 次模型派发，每次工具执行的协作式超时为 90 秒。

```json
{"message":"整理文档并核对表格","budget":{"maxModelCalls":12,"maxChildModelCalls":4,"toolTimeoutMs":90000}}
```

- `AgentTool::timeout_ms()` 可以声明工具自己的执行时限，默认不限。宿主取工具声明和本轮配置中较短的时限。子代理、`tool_hub` 及其内部操作还受到父任务剩余截止时间限制，内部等待审批也会随外层取消。
- 到时后宿主向该工具发取消信号，继续等待同一个执行过程退出，不会取消并行兄弟调用。结果含 `details.code=TOOL_TIMEOUT` 和 `timeoutMs`。若写入明确成功，仍保留实际回执。非幂等工具抛错且无法判断是否已提交时，需先核实 `needsReview`。忽略取消信号的工具可能超时后仍在运行，宿主不会假定它已退出。工具实现应当传递取消信号、清理子进程并等待退出。
- 每次子模型派发前写入 `child_dispatch`，关联外层 `effectKey`。请求上限为 0 时拒绝派发，为 1 时首个请求就只用于交接。最后一个名额会附带收尾提示，不再批准新的子工具，超额请求返回 `CHILD_BUDGET`。主代理仍可在自身预算内继续。子模型遇到尚无输出时的瞬时故障（如 429/503/空回答）会在 `maxChildModelCalls` 和 `deadlineMs` 预算内自动重试最多 2 次，每次重试单独计入 `child_dispatch`，不重试鉴权/额度错误或已输出部分正文的失败。
- 查看 `run.childUsage.modelCalls` 和步骤调用的 `childModelCalls`、`childLimited`。主代理的 `usage` 含义不变。嵌套工具键带有子请求序号，同一调用 ID 在后续请求中重用时不会混淆。
- 已有父工具回执会直接重放。若在交接前进程退出，仍按外层调用核实副作用，子模型用量从日志重建。子代理使用内存会话，当前不能从子代理内部任意一步断点续跑。旧日志无法反推未记录的子模型用量。

参考 [OMP 子任务预算收尾](https://github.com/can1357/oh-my-pi/blob/2622bfe8507b137f21672f6b445c450c5dffec07/packages/coding-agent/src/task/executor.ts#L2328-L2343) 和 [DSH 协作式工具超时](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/guard/timeout-policy/src/index.ts#L55-L80)。

## 什么时候记一次

| 提交给 `/prompt` 的字段 | 查看 `run.usage` | 写入 `.runs` 的计量边界 |
|---|---|---|
| `budget.maxSteps` | `steps` | 每次新输入冻结为 `prepared`，建立一个逻辑步骤 |
| `budget.maxModelCalls` | `modelCalls` | 每次即将调用主模型适配器时写入 `model_dispatch`，包括失败后重试和重新生成 |
| `budget.maxToolCalls` | `toolCalls` | 顶层工具通过校验、守卫和必要的审批后，在实际执行前写入 `intent` |
| `budget.maxChildModelCalls` | `childUsage.modelCalls` | 限制每个顶层子代理调用的模型请求数，展示本轮所有子代理的合计 |
| `budget.toolTimeoutMs` | 工具结果的 `details` | 工具通过审批、准备开始执行后生效，单位为毫秒 |
| `budget.deadlineMs` | 直接查看 `run.budget.deadlineMs` | Unix 毫秒绝对时间，包含等待审批、暂停与离线时间。网页按发送时填写的分钟数换算 |

以主代理的恢复单元计量。工具组内每次启动单独占一个名额。子代理、`tool_hub` 内部操作随外层调用结算，子代理模型请求另行计量。内置适配器的主模型重试逐次计入 `modelCalls`。摘要生成和 token 费用不单独计入。详见[生成尝试和重试](turn-step-recovery.md#失败后何时会自动重试)。因此这套预算适合限制任务规模，不能用作供应商费用账单。旧日志未记录的模型派发次数无法反推。

例如模型一次提出三个并行读取，但只剩两个工具名额。调度器先启动两个，收齐回执后暂停。把总上限从 2 提高到 3，恢复只执行第三个读取。此时若步骤已用完，任务会在准备下一个输入前再次暂停。用户仍可查看已保存的三个回执。

恰好用完次数时，当前操作可以完成。只有后续操作需要超额启动时才因该项预算暂停。冻结输入后、派发前暂停，已建立的 Step 仍然保留，恢复时直接使用冻结输入。新请求前的预算检查失败时，尚未冻结的收件箱消息仍为待处理。

## 暂停与收尾

1. `POST /sessions/{id}/pause` 携带当前 `turn`。服务端使用与派发相同的日志锁写入暂停原因。响应中 `status=running` 且 `pauseRequested=true` 表示已接受请求，仍有操作在收尾。重复暂停同一轮不会重复记账。
2. 已经写入派发记录的模型和工具继续执行。并行组等待所有已启动成员结算，每个工具单独保存回执。尚未派发的顶层审批会撤回，恢复时重新申请。已启动的外层工具仍可能等待内部审批。暂停没有强制超时，工具卡住时可显式调用 `/abort` 请求取消，取消无法撤销已发生的副作用。
3. 正常收尾后 `run_end.status=paused`。手动暂停的 `endReason` 为 `user_pause`，预算为 `budget_exhausted`，无进展检测触发 `loop_guard`，扩展可以在步骤前或请求失败时暂停，分别为 `pre_step` 和 `request_error`。查看 `pause.reason` 区分 `user`、`max_steps`、`max_model_calls`、`max_tool_calls`、`deadline`、`loop_guard`、`pre_step` 和 `request_error`。扩展说明位于 `pause.detail`。暂停期间不会提交本轮记忆。
4. 如果发生模型失败、回答截断或工具结果不确定，仍按[原有恢复协议](turn-step-recovery.md)处理。务必检查 `needsReview`。进程在意图已写入而回执尚未保存时退出，服务保留该次预算占用。补录核实的结果无需新名额。确认未执行并再次派发，或安全读取缺少回执后实际重试，都会产生新的派发次数。
5. 每次恢复都从最新游标出发。服务将新上限与恢复决定写入同一条记录，旧游标返回 HTTP 409。重放已保存的回答和回执、重新连接 SSE、查看轨迹都不会增加用量。日志中的派发代表服务已授权执行，即使在写完记录与进入外部服务之间崩溃，也保守地保留这次占用。

## HTTP 示例

向已创建的会话提交请求，响应是 SSE 流。

```http
POST /sessions/{id}/prompt
Content-Type: application/json

{"message":"读取三个报告并总结","budget":{"maxSteps":4,"maxModelCalls":5,"maxToolCalls":2}}
```

运行中可从另一个连接请求暂停。省略此请求时，服务仍会自动执行预算检查。

```http
POST /sessions/{id}/pause
Content-Type: application/json

{"turn":1}
```

从 `GET /sessions/{id}` 返回的 `run` 复制最新的 `turn`、`step`、`attempt`。手动暂停一般只需这三个字段。若因工具次数暂停，示例将原上限提高到 3。网页也可点「追加预算并继续」。

```http
POST /sessions/{id}/resume
Content-Type: application/json

{"turn":1,"step":1,"attempt":1,"extendBudget":{"maxToolCalls":3}}
```

`extendBudget` 填新的总上限，只允许提高已有的有限值。未指定的项维持原值。截止时间耗尽时应提交一个未来的 `deadlineMs`。上限无效、未解除当前预算限制或游标过期会返回 409，原游标和用量保持不变。SSE 的 `budget_update` 通知用于刷新用量，`pause_requested` 表示已收到手动暂停请求。断线时以会话快照为准。

## 扩展与设计参考

`SessionHooks::pre_step(&PreStep) -> Option<String>` 在内置预算检查通过后按注册顺序执行。第一个返回原因的扩展暂停任务。回调异常也会暂停。上下文提供轮次、即将进入的步骤、尝试次数、是否重发冻结输入以及当前预算和用量。检查可能在恢复时再次运行，应保持只读，避免写入外部系统。

```rust
use pi_server::{PreStep, SessionHooks};

struct StopForReview;

impl SessionHooks for StopForReview {
    fn pre_step(&self, step: &PreStep) -> Option<String> {
        (step.retry && step.usage.model_calls >= 3)
            .then(|| "重试前请检查模型服务状态".to_owned())
    }
}
```

示例策略条件一直成立时会持续暂停。实际策略可以读取宿主维护的审核状态，在审核后放行。扩展不能放宽服务端预算。保存的回答和回执无需再做模型准入检查。

设计参考 [OMP 的协作式暂停](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/agent/src/pause.ts#L1-L18)、[OMP 的截止检查](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/agent/src/agent-loop.ts#L1403-L1417)和 [DSH 的步骤前检查](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/agent-loop/src/agent.ts#L285-L305)。XGbot 将暂停范围限定为单个会话的当前 Turn。核心循环只通过现有 `StepRecorder` 检查能否继续，策略和计量留在服务端。
