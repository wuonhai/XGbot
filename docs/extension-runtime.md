# XGbot 的 Extension Runtime

一个扩展是一组由宿主注册的能力。工具、技能目录和静态审批规则在启动时注册。每次打开会话时，宿主为它创建独立的 `SessionHooks` 实例。扩展只需实现用到的方法。

实现集中在 [pi-server 的 extensions.rs](../crates/pi-server/src/extensions.rs)。`pi-agent` 仍然负责模型与工具循环，`pi-session` 继续管理会话树和上下文。普通的 `AppState::new(config)` 保持可用。

## 运行一个扩展

[review 示例](../crates/pi-server/examples/review.rs) 使用与主程序相同的启动参数。它会提醒模型解释改动，在写文件、编辑或运行命令前请求审批，并在终端输出每轮结束的状态。

在仓库根目录启动示例，给它单独的会话目录。

```powershell
cargo run --locked -p pi-server --example review -- --host 127.0.0.1 --port 3010 --sessions-dir .pi/review-sessions
```

在另一个终端验证注册和创建会话。下面的请求都不会调用模型。

```powershell
$base = 'http://127.0.0.1:3010'
Invoke-RestMethod "$base/extensions"
Invoke-RestMethod "$base/sessions" -Method Post -ContentType 'application/json' -Body '{}'
```

`GET /extensions` 按注册顺序返回自定义扩展的名称、版本、直接提供的工具和可发现工具。默认服务返回 `[]`。`GET /tools` 的 `requires_confirmation` 只反映静态规则，按参数计算的审批要求在调用时才确定。

## 写一个只负责审批的扩展

假设已经有一个实现了 `AgentTool` 的发送工具，它对外声明的名字是 `send`。宿主可以把注册和策略放到一起。

```rust
use pi_server::{AppState, Decision, Extension, Invocation, SessionHooks};

struct ReviewMessages;

impl SessionHooks for ReviewMessages {
    fn guard(&self, call: &Invocation<'_>) -> Decision {
        match call.name {
            "send" if call.nested => Decision::Deny("仅允许主代理发送消息".into()),
            "send" => Decision::Confirm,
            _ => Decision::Allow,
        }
    }
}

// 在宿主的启动函数中，send_tool 是 Arc<dyn AgentTool>。
let review = Extension::new("review-messages", "1")
    .tool(send_tool)
    .on_session(|_| ReviewMessages);
let state = AppState::with_extensions(config, [review])?;
```

如果只需要无条件审批，注册 `.require_approval("send")` 即可。`.discoverable("messages", tool)` 把工具挂到 `tool_hub` 下，`.skill_dir(path)` 交给现有的技能加载器处理。扩展名、工具名冲突或审批目标拼写错误会使注册失败。工具对象在各会话间共享，避免把某个用户的状态存进工具实例。

## 回调的时机

| 回调 | 作用与边界 |
| --- | --- |
| `on_session` | 创建或重开会话时构造处理器，可以读取会话 ID、工作目录和 `reopening`。 |
| `configure` | 初始化时追加系统指令、调整压缩设置。删除已有指令会导致初始化失败。重开时直接读取保存值。 |
| `prompt_context` | 新的 `POST /sessions/{id}/prompt` 通过忙碌和幂等检查后执行。追加的 `<system-reminder>` 和用户输入一起记录。`/steer`、`/follow-up`、`/resume` 和无状态 `/complete` 不触发它。 |
| `request_error` | 主模型请求失败落盘后，读取 `RequestError` 中的轮次、步骤、尝试、HTTP 状态、是否有部分输出、临时故障分类、已用自动重试次数和服务端建议等待时间。返回 `Some(说明)` 暂停，`None` 交给[内置重试策略](turn-step-recovery.md#失败后何时会自动重试)。回调异常会暂停。扩展无法强制重试。 |
| `pre_step` | 主模型请求前读取 [PreStep](run-budget.md) 中的轮次、步骤、预算和用量。返回 `None` 放行，返回 `Some(说明)` 暂停。恢复时重发冻结输入会重新检查，回放已保存的回答会跳过。 |
| `context` | 压缩和消息转换完成后，为本次请求提供可选资料。按优先级和可用预算决定是否加入。详见[上下文预算与压缩恢复](context-engineering.md)。 |
| `guard` | 工具参数校验后按注册顺序检查。任何 `Confirm` 都要求审批，`Deny` 立即停止。人工修改参数后会重新校验并再跑守卫。子代理和 `tool_hub` 的实际目标也要检查，`nested` 为真。 |
| `tool_result` | 工具返回 `Ok(AgentToolResult)` 后逐个处理，后一个能看到前一个的输出。只允许替换内容块，替换后清除过期的结构化内容，保留错误标记、用量和停止信号。提前拒绝或工具抛出的 `Err` 不走这个回调。 |
| `on_event` | 同步观察会话发出的 `ServerEvent`，包括 `run_start`、`step_start`、`step_end`、`run_resume`、`run_end`、`budget_update`、`pause_requested`、`retry_wait`、`attempt_start`、主代理事件和审批事件。 |

`tool_hub` 和它调用的目标是两次分派。做结果格式化时可以按 `call.name` 或 `call.nested` 选择其中一次。回调按注册顺序处理单次调用，并行工具之间仍然可能交错。扩展只适用于通过 `pi-server` 管理的会话，直接使用底层 `Agent` 时不会自动加载。

## 断点恢复与副作用

[长期记忆扩展](memory-engineering.md)使用 `context` 钩子检索资料。它的写入由宿主在确认轮次成功后提交，和去重回执共用一次原子替换。仅订阅 `run_end` 的回调没有这个保证。

例如第一步已完成发信，第二步请求模型时断线。恢复第二步会复用已保存的模型输入，其中包含第一步经过处理的工具结果。不会再次发送邮件，也不会对旧结果再次应用过滤器。第二步尚未收到的模型回答仍可能变化。

- `.runs` 记录扩展名、版本、顺序、工具名清单、最终系统提示、审批要求和压缩设置。重开时清单不符返回 HTTP 409。恢复需要使用原来的扩展组合。修改守卫逻辑、技能或其他影响行为的配置时，由宿主更新版本号，系统不会对代码或外部文件做内容比对。
- 未加载自定义扩展时沿用 v1 日志。加载扩展的会话写入 v2，只有支持该版本的服务才能继续。旧版 v1 日志可以在无扩展的服务中重开。
- 已保存的工具回执直接复用。未决的写操作仍按[轮次、步骤与故障恢复](turn-step-recovery.md)中的 `needsReview` 规则核实，实际重新执行时重新检查权限。
- 回调对象的内存状态在重开时重建。不要依靠计数器决定某个副作用是否已经发生。发信、写文件等业务操作应实现为工具，使用 `execute_effect` 提供的稳定标识与外部系统核对。观察事件和回调本身没有恰好一次的保证。

## 信任边界

扩展是宿主编译进去的受信任 Rust 代码。没有远程安装接口、动态库加载器或进程隔离。回调应短小同步，避免阻塞网络请求。审批拒绝会留下 `extension_denied` 审计记录。可捕获的 panic 在初始化和上下文阶段会终止当前请求，在守卫中会阻止执行。结果处理器出错时沿用上一次有效结果，事件观察器出错时继续分发。结果过滤器不适合承担强制脱敏，工具的流式更新、详情和审计信息可能独立可见。

## 参考实现

[Pi 的 ExtensionRunner](https://github.com/earendil-works/pi/blob/51c98db77b1f2376248cbe1a8bdb90be592b6ac3/packages/coding-agent/src/core/extensions/runner.ts#L1203-L1296) 展示了按序调用工具处理器，以及内容变化时如何处理旧的结构化数据。[DeepSeek Harness 的工具管线](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/core/tools/src/pipeline.ts#L298-L369) 将执行前检查、审批和守卫放在同一条路径上。XGbot 复用已有的 `ApprovalGatedTool` 和会话事件通道，只向扩展开放这里列出的回调。
