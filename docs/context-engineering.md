# XGbot 的上下文预算与压缩恢复

## 先看一次中断

假设第一步调用工具写入文件，拿到了 14,400 字符的回执。第二步开始时上下文过长，服务裁剪了回执的中间部分。模型请求刚发出就断线了。

- 第一步的 `calls` 保留了工具回执，仍可核对写入结果。
- 第二步的 `messages` 保存送进模型适配器的消息。这里看到的是带裁剪标记的回执。
- 重启后重试第二步，服务直接使用已保存的消息。不会再次写文件，也不会读取当前文件来猜测上次的工具结果。

如果触发的是历史摘要，系统同样保存渲染后的摘要和当时保留的原文。即使重启后记忆文件、时间或摘要模板有变化，也不会重做这一步的上下文。新生成的回答仍然可能变化。

## 数据流

```text
会话树 .jsonl
  → 工具结果裁剪、历史摘要、近期消息保留
  → 内部消息转换为模型消息
  → 扩展提交可选资料，按预算取舍
  → 一次写入 .runs 并同步到磁盘
  → 模型适配器
```

[Agent 主循环](../crates/pi-agent/src/agent_loop.rs)只把最终消息交给记录器，并在恢复分支复用已经准备好的输入。预算、记忆和资料选择在 [pi-server](../crates/pi-server/src/context.rs) 里处理。现有 [pi-session](../crates/pi-session/src/compaction.rs) 继续负责按压力裁剪、生成摘要、保留近期消息和保证工具调用与回执配对。

### 为什么需要两份视图

`.jsonl` 保存可分支的会话树。`.runs` 中的 `prepared` 记录同时保存继续执行所需的内部消息和发给模型适配器的 `TranscriptContext`。内部消息按公共前缀和新增后缀压缩存储。模型消息中相同的部分只记录范围引用，转换后的摘要和临时资料单独保存。两种视图在同一条日志记录里提交，磁盘写入失败时不发送模型请求。

恢复步骤时会先重建输入，核对消息序列和推理等级的 SHA-256 校验值，再检查工具声明及未决副作用。校验失败返回 HTTP 409，不消耗重试次数。校验值用来发现数据不一致。它不能证明日志来源可信。历史 `request` 记录仍可读取和重试，接口返回 `context: null` 表明当时没有保存最终输入，只能按旧方式重建。旧服务不能解析新 `prepared` 记录。

保证覆盖主会话每个已记录步骤送入模型适配器的消息，包括系统提示、工具声明、摘要、工具结果和临时资料。服务商转换后的 HTTP 字节、服务商内部提示、模型隐状态和未完成的流式回答不在保存范围。摘要模型调用和子代理调用没有各自独立的恢复游标。已保存的模型回答和工具回执仍遵循[原有恢复协议](turn-step-recovery.md)。

## 预算和扩展

`SessionHooks::prompt_context` 适合需要跟随本轮输入进入会话树的内容。新增的 `SessionHooks::context` 每个新步骤调用一次，只接收已转换的消息、轮次、步骤、预算和压缩节点 ID。它可以返回一条可选资料。结果只进入该次请求，在后续步骤重新选择。重试已冻结的步骤时不会调用这个钩子。

```rust
use pi_server::{ContextNote, Extension, SessionHooks, StepContext};

struct ProjectNotes;

impl SessionHooks for ProjectNotes {
    fn context(&self, step: &StepContext<'_>) -> Option<ContextNote> {
        step.compaction_id?;
        Some(ContextNote {
            priority: 20,
            text: "保留原始订单号，汇总时按门店分组。".into(),
        })
    }
}

let notes = Extension::new("project-notes", "1").on_session(|_| ProjectNotes);
```

- 先用模型窗口、输出上限和 `CompactionSettings` 计算原有压缩阈值。保留的旧回答携带的用量可能来自压缩前，系统会忽略这些旧计数，直到出现新的有效用量。
- 可选资料上限取三者最小值，即压缩阈值减去基础用量再留一个 token、阈值的 10%、2,048 tokens。下限为零。用量来自历史 usage 或字符估算，不能保证与服务商分词器完全一致。
- 优先级高的资料先选，同级按注册顺序。超出剩余预算的整条跳过，继续检查下一条。选中的资料合并为一条 `<system-reminder>`，放在最后一条用户消息之后。它们不会拆开工具调用和回执。
- 压缩后，如果保留消息丢失了工作目录或技能清单，内置扩展会按优先级 100 尝试补充。普通工作区记忆的优先级为 0。必需的权限控制应放在 `guard`，可选上下文可能因预算不足或回调失败而缺席。

## 启用工作区记忆

本节介绍手工维护的只读文件。要从用户输入中自动提取、跨会话检索、纠错或遗忘，请参阅[长期记忆](memory-engineering.md)中的 `--memory` 选项。两个扩展可以同时启用。

在工作区准备一个短小的 UTF-8 文件，例如 `NOTES.md`，保存经人工确认、适合交给模型的长期约定。宿主启动时显式加载一次，文件路径相对于 `--cwd`，最大 64 KiB。文件作为一条资料参与预算分配，过长时可能整条跳过。修改后需要重启服务才能让新请求使用新版。默认不扫描目录，不自动写回记忆。

```powershell
cargo run --locked -p pi-server --bin pi-server -- --cwd . --memory-file NOTES.md --sessions-dir .pi/notes-sessions
```

该选项会注册 `workspace-memory` 扩展。已有会话会核对创建时的扩展清单，使用不同扩展组合时建议分开存放会话。Rust 宿主也可以直接注册 `workspace_memory(text)`。资料可能进入外部模型请求和本地执行日志，请勿放入密钥或不应共享的数据。

## 检查步骤

```powershell
$base = 'http://127.0.0.1:3000'
$session = Invoke-RestMethod "$base/sessions" -Method Post -ContentType 'application/json' -Body '{}'
$url = "$base/sessions/$($session.id)"
Invoke-RestMethod "$url/context" | ConvertTo-Json -Depth 10
```

运行任务后可以使用以下查询。按实际轮次和步骤替换数字。

```powershell
$step = Invoke-RestMethod "$url/turns/1/steps/1"
$step.context | ConvertTo-Json -Depth 10
$step.messages | ConvertTo-Json -Depth 50
```

`GET /sessions/{id}/context` 中 `budget` 是当前会话估算，`lastStep.context` 是上次请求落盘时的记录。`compactionStats` 是本次打开会话后的统计，重启时会清零。单步的 `context` 可查压缩节点 `compactionId`、带裁剪标记的结果数量 `prunedToolResults`、资料来源及取舍 `notes`、总估算 `estimatedTokens` 和校验值 `sha256`。具体内容以该步骤的 `messages` 为准。

## 设计参考与验证

[Pi 的请求期上下文处理](https://github.com/earendil-works/pi/blob/51c98db77b1f2376248cbe1a8bdb90be592b6ac3/packages/coding-agent/src/core/extensions/runner.ts#L1312-L1344)启发了会话历史和请求视图的分离。[DeepSeek Harness 的步骤提醒](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/context/latest-reminder/src/index.ts#L56-L96)和[工具结果裁剪](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/compaction/compaction-tool-result-pruner/src/index.ts#L81-L156)提供了分阶段处理的参考。最终输入保存和恢复校验由 XGbot 的执行日志负责。

运行 `cargo test --locked -p pi-server --test server_test context::` 可以离线验证。测试直接比较模拟模型接口在第一次请求和重启重试时收到的完整消息。
