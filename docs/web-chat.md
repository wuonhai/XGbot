# XGbot 对话与执行轨迹

## 本地启动

在仓库根目录运行以下 PowerShell 命令。例子把会话保存在本机用户目录，启用只读工具。

```powershell
go run ./cmd/xgbot --host 127.0.0.1 --port 3000 --tools read_only --sessions-dir "$env:LOCALAPPDATA\XGbot\sessions"
```

打开[主聊天](http://127.0.0.1:3000/)。要离线验证工具调用、审批和交互卡片，请运行[浏览器端到端测试](../README.md#verification--testing)。测试使用本地模型模拟服务和临时工作目录，在浏览器里操作实际的审批卡片。

真实对话使用服务端已有的模型配置。默认 DeepSeek 配置从服务端环境读取 `DEEPSEEK_API_KEY`。服务没有登录保护，默认仅接受同源浏览器请求（跨源请求返回 403，需跨源调用时请显式传入 `--cors-origin` 或 `PI_CORS_ORIGINS`）。只读模式仍可读取本地文件。使用 `--tools all` 前请确认工作目录和审批范围。

## 操作

- 用 Enter 发送，Shift+Enter 换行。加号可以选择最多 6 个 UTF-8 文本文件，每个不超过 200 KiB。文件名和正文会作为消息的一部分发给模型，发送前可以移除。
- 点击推荐卡片可以填入草稿，已有内容会保留。选择「撤销」可以恢复原稿。通过历史记录打开其他会话，再点击「主聊天」可以回到本页的原稿。
- 运行中输入补充指令并按 Enter，页面会通过 `/steer` 发送。清空输入框后，发送按钮变成「停止生成」。更多控制方式见[运行中追加指令](turn-step-recovery.md#运行中追加指令)。
- 助手提问时可直接点选。允许自由回答时，在下方输入框回复即可。点「另发消息」可以给任务追加指令，点「回答问题」切回来。两份草稿分开保存。提交失败可以重选。确认成功后，对话和 Markdown 导出都会保留问答，不会重复发送一条用户消息。
- 在「更多 → 设置」选择浅色、深色或跟随系统。进入「操作权限」调整确认方式和个人规则。仅当服务端提供命令工具时才显示本机命令授权。服务端仍可通过 `--confirm-tool` 要求特定操作先审批。
- 在服务端的 `.xgbot/config.toml` 设置 `model_provider` 和 `thinking`，可参考[示例](../config.example.toml)。模型和密钥不在聊天页面配置。
- 顶部头像提示等待、处理、回答和确认状态。系统启用「减少动态效果」时保留文字反馈。执行中可查看最近的步骤，收到确认请求时集中在底部卡片处理。点击「操作记录」可以展开完整过程。页面不会展示系统消息、已遮蔽的思考或签名。
- 手机上的短对话靠近输入框，轻触消息可以复制。桌面端将指针移到消息上或用键盘聚焦复制按钮。长回答可以通过输入框上方的箭头在最新消息和回答开头之间跳转。用 Ctrl+K 或 ⌘K 在历史侧栏搜索聊天。
- 点击回答中的文档卡片可以预览并下载 Markdown。通过「更多 → 导出聊天」可下载当前对话。
- `GET /sessions/{id}/turns` 返回轮次、步骤、尝试次数和工具回执。API 支持[运行预算](run-budget.md)、[暂停和干预](loop-guard.md)。停止按钮调用 `/abort`，切换会话不会取消正在执行的工作。
- 模型没有输出就遇到临时故障时，页面会显示等待重试。已经输出正文后连接中断，旧内容会单独保留。点「重新生成这一步」使用原输入重新请求，已完成的工具回执继续复用。
- 暂停会撤回尚未派发的顶层工具审批。恢复时需针对新的审批请求再做决定，其他页面中的旧授权无法代替这次审批。
- 失败或中断时，可点「从断点继续」提交当前的 `turn`、`step` 和 `attempt`。若 `needsReview` 含有结果不确定的工具，可点「核实并继续」逐项确认外部执行状态并恢复（或按[恢复指南](turn-step-recovery.md)通过接口提交）。
- 启用记忆时，「更多 → 记忆」提供查看、搜索、添加、整理和遗忘入口。历史侧栏可以删除主聊天以外的整段会话，包含执行记录，确认删除后不可撤销。单条消息没有独立删除接口。
- 删除会话、记忆、规则或计划时，等待服务端确认后再收起原来的条目。失败时条目仍在，可重新尝试。减少动态效果模式会跳过消散和移动，保留操作结果提示。删除计划只取消未来的安排，已经执行的任务仍然可查。
- 网页新建的聊天默认支持[交互式回答](intelligent-ui.md)。滑块等参数按会话和回答尝试保存。「设置 → 操作权限 → 自定义图表」仅控制隔离环境中的自定义 HTML 图表。
- 回答达到输出上限时，本次回复里的工具显示「已跳过」。点「继续生成」保留已有文字并进入下一步，或点「重新生成这一步」用原来的输入重试。只有整轮成功完成后才会提交本轮记忆。

## 界面取舍

输入区、对话布局和按需出现的操作参考 [ChatGPT](https://chatgpt.com/overview/) 与 Muse 的移动端交互演示。头像兼作助手入口和工作状态提示。主题、任务、助手资料和已配置的外部应用集中放在助手面板。内置能力沿用服务端策略，只有需要用户决定的操作权限在设置里展示。界面没有转发、表情回应或仅保存在本地的消息删除。

## 工具调用与长会话

同一个模型步骤里相邻的同名 `read`、`grep` 或 `find` 调用会在对话中合成一行。点击组标题再点文件行，就能查看单次请求。审批逐项进行，组内的失败和待核实状态会保留。文字、其他工具及后续步骤都会开始新的分组。编辑和命令始终单列。「轨迹」仍逐条记录调用。

| 工具 | 对话中的展示 |
| --- | --- |
| `edit` | 审批前按 `edits` 或旧式 `oldText`、`newText` 显示拟替换片段。成功后使用工具的 `details.diff` 显示实际增删和行号。 |
| `grep`、`find` | 显示路径与结果。搜索命中行和上下文行分开显示，数量只统计返回的命中行，受限结果有提示。 |
| `bash`、`zsh`、`powershell`、`shell` | 展示命令和最近 12 行输出，最多 4,096 个字符。实时回执带退出码时一并显示。历史快照缺少退出码时沿用成功或失败状态。 |
| 其他工具 | 显示调用参数、文本和可用的结构化结果。专用展示也保留「原始参数与输出」，内容以服务端实际返回为限。 |

在[工具渲染器注册表](../web/tools.mjs)中调用 `registerToolRenderer(name, renderer)` 即可增加内置展示。可选的 `describe(row)` 生成摘要数据，`body(row, description)` 返回 DOM 节点。仅信任随应用打包的代码，工具返回的内容按文本处理。审批、状态和折叠由公共组件负责。

[时间线](../web/timeline.mjs)首次挂载最近 100 个展示项，接近滚动区域的上下边缘时加载相邻一页，同时保留当前阅读位置。对话最多挂载两页，组内成员按需展开。会话目录支持搜索、翻页和跳转。分段仅作用于浏览器渲染，重新打开会话时仍通过原接口读取完整的当前分支快照。

## 实现与验证

[界面文件](../web)由 [Go 嵌入资源](../web/embed.go)打包，通过[静态资源路由](../internal/server/web.go)提供。开发时可使用 `--web-dir ./web` 从磁盘加载。前端只用浏览器原生模块。消息支持标题、列表、粗体、行内代码、代码块和 HTTP(S) 链接，原始 HTML 按文本显示。

交互参考 DeepSeek Harness 的[对话布局](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/docs/user/guide/deepseek-chat-import-continue.zh.png)、[思考行](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/client/ui-chat/src/client/chat/ReasoningRow.tsx)、[工具树](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/packages/client/ui-tool/src/client/tool/ToolCallTree.tsx)和[工具调用三阶段](https://github.com/deepseek-ai/deepseek-harness/blob/9e7a0955611d0ce6ad198b8b750cbb90ee1d120b/.agents/notes/archived/architecture/2026-09-22-tool-call-three-phases.zh.md)。XGbot 通过现有 HTTP/SSE 接口实现这些交互。运行时不依赖上游前端。

工具展示参考 oh-my-pi 的[分组读取](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/coding-agent/src/ui/transcript/read-group.tsx)、[渲染器注册表](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/collab-web/src/tool-render/registry.ts)和[会话分段渲染](https://github.com/can1357/oh-my-pi/blob/4428cb0c569f19507cea63d0390d4e2ba7706771/packages/collab-web/src/components/transcript/Transcript.tsx)。

```powershell
node --test web/*.test.mjs web/ui/*.test.mjs
go test ./internal/server -run "TestWeb|TestOpenBlocks|TestUIState"
```
