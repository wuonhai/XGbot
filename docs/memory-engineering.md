# XGbot 的长期记忆

## 开启和使用

长期记忆默认关闭。给单人工作区启用时，建议使用独立的会话目录。已有会话会核对扩展清单。

```powershell
cargo run --locked -p pi-server --bin pi-server -- --host 127.0.0.1 --memory --sessions-dir .pi/personal
```

Rust 宿主使用 `AppState::with_memory(config, extensions)?`。这会注册 `learned-memory` 扩展。`--memory-file NOTES.md` 仍然是人工维护的只读资料，两者可以一起使用。自动记忆永远不会改写该文件。

| 用户发给 `/prompt` 的单行消息 | 结果 |
| --- | --- |
| 我叫小王 | 自动提取 `name` |
| 我偏好简短中文回答 | 自动提取 `preference` |
| 我的时区是 Asia/Shanghai | 自动提取 `timezone` |
| 以后请先给结论 | 自动提取 `response style` |
| 请记住：项目代号=星河 | 明确保存键值 |
| 更正：项目代号=天河 | 替换同一键的内容 |
| 忘记项目代号 | 移除活跃记忆 |
| 请忘记我的名字 | 移除 `name` |

也支持 `My name is Ada`、`I prefer short answers`、`Remember project = March`、`Correct project = April`、`Forget project`。使用 `记住：键=值` 保存自定义字段最可靠。同一键只保存一个当前值。

### 自动提取的边界

自动提取只检查新轮次的原始用户输入，每次至多提取一条。提取发生在扩展给提示词追加资料之前。模型回答、工具回执、外部文档、历史摘要、`/steer`、`/interrupt` 和 `/follow-up` 不会新增候选记忆。规则识别中英文直接陈述和明确命令，不需要额外调用模型，也不会从任意长对话推断事实。

多行文本、问句、带有临时使用或拒绝保存标记的语句，以及含常见密码、密钥、令牌等关键词的内容会被跳过。键最多 64 个字符，值最多 300 个字符。这是启发式过滤，可能漏判。不要把敏感资料发进会话。没有成为长期记忆的消息也可能存在于普通会话日志中。

## 检索和上下文预算

每个新步骤通过 `SessionHooks::context` 读取当前轮次的原始问题。即使历史已压缩，检索也不依赖摘要的措辞。按完整键、内容匹配、英文单词或中文相邻双字的重合程度评分，同分时优先选较新的版本。姓名、时区、语言和偏好可以作为通用背景。正在更正或删除的键会从本次候选中排除。

每次从最多 12 个候选中选择至多 3 条能放入预算的记忆，优先级为 10。候选以引用资料进入当前请求。它们不会复制到会话树里，也不能改变审批规则。查看 `GET /sessions/{id}/context` 中的 `lastStep.context.notes` 可以确认本次是否采用了 `learned-memory`。具体模型消息见[上下文与压缩恢复](context-engineering.md)。

## 纠错和遗忘

自动提取的记忆默认 90 天后过期。到期后停止检索，下一次写入或重新打开记忆库时清理内容。明确保存或手工修订的内容持续保留，直到被更正或遗忘。自动提取不能覆盖明确保存或手工修订的值。已知同一内容的重复陈述不会反复刷新修订号。

可以直接管理记忆。接口和服务的其他接口一样没有用户认证，按单人可信环境使用。查询返回键、值、修订号、来源、来源会话和轮次，以及以毫秒表示的更新时间和过期时间。手工修订的来源是 `manual`。

```powershell
$base = 'http://127.0.0.1:3000'
$items = Invoke-RestMethod "$base/memories?q=project&limit=10"
$item = $items | Where-Object key -eq 'project' | Select-Object -First 1
if ($item) {
    $url = "$base/memories/$([uri]::EscapeDataString($item.key))"
    $body = @{revision=$item.revision; value='April'} | ConvertTo-Json
    $updated = Invoke-RestMethod $url -Method Put -ContentType 'application/json' -Body $body
    $updated
}
```

需要删除时，向同一个地址发 `DELETE`，在 JSON 请求体中传入当前修订号，例如 `{"revision":2}`。`PUT` 和 `DELETE` 只接受已存在的键，版本过期返回 409。未启用长期记忆时管理接口返回 404。

**遗忘只影响今后的记忆检索。** 已发送给模型的内容、会话原文、已冻结的步骤快照和备份仍然存在。旧会话本身也可能在历史中保留此事实。只读资料文件需要由维护者单独更新。删除会话不会自动清除跨会话记忆。

## 中断时怎样防止重复写入

1. 接受新轮次时，按用户原话生成候选变更，记录当时该键的版本，并将计划放进 `.runs` 的 `begin` 记录。此时还没有活跃记忆变更。重试沿用已冻结的计划。
   - 用户通过 `/steer` 或 `/interrupt` 追加明确指令，可以调整本轮已有的同键计划。只有指令实际随 `prepared` 投递时，修订计划才与 `inboxId` 一起持久化。原来的版本检查仍然有效。
   - 例如已有旧值，本轮要求「记住：项目代号=新值」。追加「取消本次保存」或「不要保存项目代号」会保留旧值，结果为 `cancelled`。「更正：项目代号=终值」更新候选值。「忘记项目代号」表示在成功时删除这个键。其他键、普通调整和 `/follow-up` 不改变计划。
   - 新步骤优先用最新已投递的用户指令检索。扩展的 `StepContext.user_prompt` 仍提供原始问题，`latest_instruction` 另行提供最新指令。重试使用原冻结输入。
2. 完整模型回答及工具回执落盘后，只有判定为成功的轮次才会提交计划。模型失败、主动中断或工具副作用尚未核实的轮次不提交。
3. 用会话 ID 和轮次编号标识一次写入，排除步骤和重试次数。服务保证同一会话的轮次串行，因此每个会话只需记录最近处理的记忆轮次和结果。提交时同时检查键的版本。其他会话已更正或删除该键时，旧计划会得到 `conflict`。
4. 将活跃内容、修订号、已删除键的摘要及版本、去重回执一起写入同目录临时文件，同步后原子替换 `memory.json`。最后写入 `.runs` 的 `end` 记录。普通事件观察器不负责写记忆。

| 退出或失败位置 | 再次 `/resume` 时的处理 |
| --- | --- |
| 模型请求失败 | 复用原来看到的消息和记忆，完成后再尝试提交 |
| 完整回答已落盘，记忆还没写入 | 重放已保存的回答，提交原计划 |
| 记忆已写入，`end` 未落盘 | 返回原回执，不再写入。期间发生的手工删除也会保留 |
| 原子替换失败 | 轮次标记失败，保留原库。排除写入问题后可以重试 |
| 已完成 | 拒绝过期的恢复游标 |

从 `run_end.memory` 或 `GET /sessions/{id}/turns` 查看结果。`stored`、`corrected`、`forgotten` 表示已处理，`unchanged` 表示值相同，`protected` 表示保留人工确认的内容，`conflict` 表示期间发生了更新，`failed` 表示提交失败。没有候选时为 `null`。

`memory.json` 是会话目录里的本地明文文件。`memory.lock` 保证一个进程持有写权限。库绑定工作目录，库标识纳入扩展清单。备份和还原时请一并保存 `memory.json`、`.jsonl`、`.runs`。不要运行时直接改文件，单独回滚记忆文件也可能让去重回执丢失。

## 参考与验证

[Pi 的扩展状态重建示例](https://github.com/earendil-works/pi/blob/904e6b0b233d94f39cbd48b3696b4b1ebf1c96b7/packages/coding-agent/examples/extensions/todo.ts#L113-L136)展示了如何从可持久化的会话记录重建扩展状态。[DeepSeek Harness 的会话引用](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/context/session-reference/src/index.ts#L144-L229)展示了按步骤检索与排序。XGbot 使用本地规则、修订号和写入回执实现这里的长期记忆语义。

[记忆实现](../crates/pi-server/src/memory.rs)与[离线集成测试](../crates/pi-server/tests/support/memory.rs)位于 `pi-server`。可用 `cargo test --locked -p pi-server --test server_test memory::` 单独验证。
