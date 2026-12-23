# XGbot 对话与执行轨迹

## 本地启动

在仓库根目录运行以下 PowerShell 命令。例子把会话保存在本机用户目录，启用只读工具。

```powershell
rustup run stable cargo run --locked -p pi-server --bin pi-server -- --host 127.0.0.1 --port 3000 --tools read_only --sessions-dir "$env:LOCALAPPDATA\XGbot\sessions"
```

打开 [新会话](http://127.0.0.1:3000/) 或 [工具调用演示](http://127.0.0.1:3000/#demo)。演示会依次展示并行读取、检索和编辑预览，然后等待审批。选择「允许本次」可继续看终端输出，选择「拒绝」会跳过修改和测试。示例事件在浏览器内生成，不写入会话，也不请求模型或执行工具。在演示页输入并发送消息会创建真实会话。

真实对话使用服务端已有的模型配置。默认 DeepSeek 配置从服务端环境读取 `DEEPSEEK_API_KEY`。服务没有登录保护，默认仅接受同源浏览器请求（跨源请求返回 403，需跨源调用时请显式传入 `--cors-origin` 或 `PI_CORS_ORIGINS`）。只读模式仍可读取本地文件。使用 `--tools all` 前请确认工作目录和审批范围。

## 操作

- 用 Enter 发送，Shift+Enter 换行。加号将小于等于 100 KB 的文本文件内容插入输入框，发送前可以检查或删除。
- 任务运行中输入补充指令，按 Enter 或点「下一步调整」在下一次新请求时送达。点「完成后再处理」会等当前任务收尾。输入框上方列出已接收的待处理指令。要停止本轮请点停止按钮。已接受但尚未冻结进请求的消息保留在收件箱中。
- 新会话可选择思考强度和工具审批方式。默认对内置写入、编辑、命令行和 `tool_hub` 请求确认。选择「逐次确认」会把 `/tools` 列出的工具加入审批名单。服务端配置的审批始终保留。自定义工具或嵌套调用应在服务端单独配置 `--confirm-tool`。
- 有公开思考内容时可以展开查看。服务没有返回可展示内容时显示等待状态和耗时。页面跳过系统消息和已遮蔽的思考内容，不展示签名。
- 工具调用从准备进入执行时自动展开，结束时收起。点击任意工具行都能回看参数与结果。并行调用按各自的 ID 更新。等待审批的调用会保持展开。
- 「轨迹」从 `GET /sessions/{id}/turns` 获取轮次、步骤、尝试次数和结果记录状态。一个步骤可以调用多个工具。结果已记录表示服务收到了回执，成功或失败可在「对话」中查看。
- 用输入框下的「运行预算」限制下一轮的步骤数、模型请求次数、工具启动次数、每个子任务的模型请求次数、单个工具超时和整轮时限。页脚与轨迹分别显示主模型、工具和子模型用量。达到上限后点「追加预算并继续」，填新的总上限。详见[单轮预算与安全暂停](run-budget.md)。
- 输入补充指令后，点「跳过剩余工具」会撤回正在等待的顶层审批，让已启动的工具收尾，并在本批剩余工具下标记「已跳过」。随后会优先处理新指令。
- 连续重复且结果不变时，轨迹会显示工具名和次数。触发[无进展暂停](loop-guard.md)后，可以输入新方向并按 Enter，也可以直接点「从断点继续」。
- 运行中已经有待保存的记忆时，可通过「下一步调整」或「跳过剩余工具」发送「取消本次保存」，或发送同键更正与忘记指令。详见[记忆管理](memory-engineering.md)。
- 点「暂停」后，等待已启动的请求和工具完成。尚在等审批的顶层调用会在恢复时重新申请。看到「已安全暂停」后可以关闭页面，重新打开时点「从断点继续」。
- 停止按钮调用 `/abort`。切换会话不会取消正在执行的任务。刷新或断线后通过会话快照同步，正在运行的任务每 1.5 秒读取一次快照。页面恢复当前可见的正文，未完成的旧回答按轮次、步骤和尝试次数独立展示。重试后仍可从「轨迹」展开旧片段。
- 模型没有输出就遇到临时故障时，页面会显示等待重试。已经输出正文后连接中断，旧内容会单独保留。点「重新生成这一步」使用原输入重新请求，已完成的工具回执继续复用。
- 暂停会撤回尚未派发的顶层工具审批。恢复时需针对新的审批请求再做决定，其他页面中的旧授权无法代替这次审批。
- 失败或中断时，可点「从断点继续」提交当前的 `turn`、`step` 和 `attempt`。若 `needsReview` 含有结果不确定的工具，可点「核实副作用并继续」逐项确认外部执行状态并恢复（或按[恢复指南](turn-step-recovery.md)通过接口提交）。
- 侧栏提供「长期记忆」管理入口（启用 `--memory` 后可检索、修改、遗忘）及单个会话的删除按钮。
- 新会话默认开启「交互组件」（`enableUi: true`，可在输入框工具栏切换），支持模型在回答中嵌入声明式 `xg-ui` 交互组件，边流式生成边操作并持久化组件状态。详见[交互式回答](intelligent-ui.md)。
- 回答达到输出上限时，本次回复里的工具显示「已跳过」。点「继续生成」保留已有文字并进入下一步，或点「重新生成这一步」用原来的输入重试。只有整轮成功完成后才会提交本轮记忆。

## 工具调用与长会话

同一个模型步骤里相邻的同名 `read`、`grep` 或 `find` 调用会在对话中合成一行。点击组标题再点文件行，就能查看单次请求。审批逐项进行，组内的失败和待核实状态会保留。文字、其他工具及后续步骤都会开始新的分组。编辑和命令始终单列。「轨迹」仍逐条记录调用。

| 工具 | 对话中的展示 |
| --- | --- |
| `edit` | 审批前按 `edits` 或旧式 `oldText`、`newText` 显示拟替换片段。成功后使用工具的 `details.diff` 显示实际增删和行号。 |
| `grep`、`find` | 显示路径与结果。搜索命中行和上下文行分开显示，数量只统计返回的命中行，受限结果有提示。 |
| `bash`、`zsh`、`powershell`、`shell` | 展示命令和最近 12 行输出，最多 4,096 个字符。实时回执带退出码时一并显示。历史快照缺少退出码时沿用成功或失败状态。 |
| 其他工具 | 显示调用参数、文本和可用的结构化结果。专用展示也保留「原始参数与输出」，内容以服务端实际返回为限。 |

在[工具渲染器注册表](../crates/pi-server/web/tools.mjs)中调用 `registerToolRenderer(name, renderer)` 即可增加内置展示。可选的 `describe(row)` 生成摘要数据，`body(row, description)` 返回 DOM 节点。仅信任随应用打包的代码，工具返回的内容按文本处理。审批、状态和折叠由公共组件负责。

[时间线](../crates/pi-server/web/timeline.mjs)首次挂载最近 100 个展示项，接近滚动区域的上下边缘时加载相邻一页，同时保留当前阅读位置。对话最多挂载两页，组内成员按需展开。会话目录支持搜索、翻页和跳转。分段仅作用于浏览器渲染，重新打开会话时仍通过原接口读取完整的当前分支快照。

## 实现与验证

[界面文件](../crates/pi-server/web)由 [Axum 路由](../crates/pi-server/src/web.rs)在编译时嵌入。修改页面后需重新编译并重启服务。前端只用浏览器原生模块。消息支持标题、列表、粗体、行内代码、代码块和 HTTP(S) 链接，原始 HTML 按文本显示。

交互参考 DeepSeek Harness 的[对话布局](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/docs/user/guide/deepseek-chat-import-continue.zh.png)、[思考行](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/client/ui-chat/src/client/chat/ReasoningRow.tsx)、[工具树](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/client/ui-tool/src/client/tool/ToolCallTree.tsx)和[工具调用三阶段](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/.agents/notes/archived/architecture/2026-09-22-tool-call-three-phases.zh.md)。XGbot 通过现有 HTTP/SSE 接口实现这些交互。运行时不依赖上游前端。

工具展示参考 oh-my-pi 的[分组读取](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/coding-agent/src/ui/transcript/read-group.tsx)、[渲染器注册表](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/collab-web/src/tool-render/registry.ts)和[会话分段渲染](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/collab-web/src/components/transcript/Transcript.tsx)。

```powershell
node --test crates/pi-server/web/events.test.mjs
rustup run stable cargo test --locked -p pi-server embedded_chat_assets
```
