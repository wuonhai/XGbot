# XGbot 交互式回答（OpenBlocks Intelligent UI）

XGbot 在对话渲染层原生集成 **OpenBlocks UI**（`v0.2.3`）：模型在正常 Markdown 回复中穿插 ` ```openblocks ` 交互块，前端通过预热隔离的 **QuickJS WASM Web Worker** 执行受限 JSX 并经由宿主白名单校验，在无脚本 `<iframe sandbox="allow-same-origin">` 中流式增量渲染。所有交互在浏览器本地完成，用户调参后可通过宿主信任区的「带入当前参数到草稿」按钮填入输入框，确认后再提交给 Agent。

## 协议格式

模型输出标准 Markdown，穿插一个或多个 ` ```openblocks ` 围栏块（首行 `// @openblocks`）：

````markdown
先调节每批数量，下方图表会实时联动：

```openblocks
// @openblocks
const [batchSize, setBatchSize] = useValue("batchSize", 8)
const batches = Math.ceil(48 / batchSize)
return <Stack panel>
  <Grid min={118}>
    <Metric large label="总发布批次数" value={batches} unit="批" />
    <Metric label="每批实例数" value={batchSize} unit="个" />
  </Grid>
  <Slider label="每批灰度实例数" min={4} max={16} step={1} value={batchSize} onChange={setBatchSize} />
</Stack>
```
````

- **流式早期交互**：Worker 内置 Lezer 增量前缀闭合器，围栏尚未闭合即可渲染已完成的控件并响应交互；后续块到达时通过 `useValue(key, initial)` 立即共享同一份状态，焦点与用户输入保持不变。
- **故障隔离**：语法或运行时错误仅影响单个交互块并保留先前可用状态，周围 Markdown 正文（含 GFM 表格与 CSV 导出）及后续交互块不受影响。普通 ` ```jsx ` 代码示例永远作为静态代码展示，绝不执行。

## 安全边界与分离式 CSP

1. **三层隔离**：
   - 客体 JSX 仅在独立 QuickJS WASM Worker 内执行（32 MiB 内存上限、512 KiB 栈上限、500 ms 单次中断超时），不暴露 `window`、`document`、`fetch`、`localStorage` 或宿主回调；
   - Worker 响应头独立下发 `Content-Security-Policy: default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'none'`，主页面 `/` 不开放 `wasm-unsafe-eval`；
   - 序列化视图经宿主 `validateTree` 元素/属性/样式白名单检查后，仅挂载在无脚本权限的 `<iframe sandbox="allow-same-origin">` 中，彻底杜绝宿主 CSS 污染与脚本逃逸。
2. **托管草稿交接**：`onState` 快照仅接收有限数字与布尔值（拒绝 `__proto__`/`constructor`/`prototype`），由宿主信任区按钮填入输入框，绝不自动发送给模型或触发工具审批。

## 性能架构

- **空闲预热 Worker 池**（`web/ui/openblocks_pool.mjs`）：应用初始化空闲时预热 1 个干净的备用 Worker（提前完成 QuickJS WASM 编译与 Lezer/Sucrase/QuickJS JIT 预热），首个交互块直接复用预热实例；关闭时严格 `terminate()` 绝不跨消息复用。
- **流式 Render RPC 去重**：后续正文流式追加时若交互块签名未变，直接在传输层短路，零冗余 Worker 通信。
- **单次 Eval 派发**：`worker.js` 在滑块/开关交互热路径合并 `ob.dispatch` 与 `ob.collect` 为单次 QuickJS `evalCode`。
- **ETag / `304` 与静态缓存**：`internal/server/web.go` 为内嵌静态资源提供 SHA-256 `ETag` 与条件请求 `304 Not Modified`，并为 `/ui/vendor/openblocks/*` 启用 `Cache-Control: public, max-age=31536000, immutable`。

## 状态持久化与开关

- **保存范围**　服务端在 SQLite 的 `session_ui_state` 表中按会话保存用户调整过的数值和开关。每条回答按 `<turn>:<step>:<attempt>:openblocks` 区分作用域。同一回答的卡片可以联动。继续生成保留原步骤的参数，新增步骤有独立参数。重新生成使用新的尝试编号。删除会话会清理对应的交互状态。
- **冲突与重试**　`PUT /sessions/{id}/ui-state` 只比较被编辑字段的旧值，重复提交相同结果可以成功。其他页面已改动同一字段时，服务返回 409，刷新后可查看最新值。同一标签页在刷新时会尝试重新发送未确认的修改。参数不会自动写入聊天记录或模型上下文。
- **功能开关**　在「设置 → 通用与安全 → 交互式回答（OpenBlocks UI）」设置新会话的偏好。通过 API 创建会话时可以指定 `enableUi`。

## 测试与性能基准

```bash
go test ./...
node --test web/events.test.mjs web/ui/state.test.mjs web/ui/openblocks_adapter.test.mjs web/ui/openblocks_pool.test.mjs
go build -o /tmp/xgbot ./cmd/xgbot
python3 tests/browser/intelligent_ui_e2e_perf.py --bin /tmp/xgbot
```
