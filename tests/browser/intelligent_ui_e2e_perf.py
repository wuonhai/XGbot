#!/usr/bin/env python3
"""
End-to-end functional, security, and performance benchmark suite for XGbot's
OpenBlocks Intelligent UI (zero legacy code).

Measures and asserts:
  1. System Prompt uses [OpenBlocks v1]
  2. Strict CSP isolation + scriptless iframe sandbox + ETag/304 caching
  3. Draft-triggered Worker pool + Lezer/Sucrase/QuickJS JIT warmup latency
  4. Render RPC deduplication during 40 trailing prose chunks (<= 2 RPCs)
  5. Sub-frame (<12ms avg) in-page 2-iframe cross-block slider DOM E2E latency
  6. Mid-fence early interaction & dual-block streaming with focus preservation
  7. Per-answer CAS persistence, reload restore, resume vs regenerate isolation
  8. Feature switch (enableUi: false) & ordinary ```jsx isolation
  9. Security sandbox attack probes (window/document/localStorage/fetch/script blocked)
 10. Live read-only tool batch, approval, step disclosure and cross-block interaction
 11. Approval action contrast
 12. Responsive composer, account menu, personal settings and assistant panel
 13. Suggestion card undo and draft preservation when switching sessions
 14–18. Workspace drawers, schedules, message actions, appearance and document preview
 19–22. Exports, sandbox, responsive layout, copy action and long-answer navigation
 23–25. ask_user interaction, memory workbench and table exports
 26–30. Keyboard, small screens, settings persistence and incremental rendering
 31–40. Motion, draft isolation, stream updates, approvals and recovery
 41–45. Deletion acknowledgements, failure, out-of-order responses and touch interaction
"""
import argparse
import datetime
import http.server
import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path
from playwright.sync_api import sync_playwright


def find_free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


PAYLOAD_B1 = """**周末工作坊预算试算**：场地固定成本 ¥1,800，物料成本 ¥45/人。

```openblocks
// @openblocks
const [price, setPrice] = useValue("price", 160)
const [seats, setSeats] = useValue("seats", 18)
const [promo, setPromo] = useValue("promo", false)
const fixed = 1800 + (promo ? 500 : 0)
const each = price - 45
const profit = each * seats - fixed
const breakeven = Math.ceil(fixed / each)
return <Stack panel>
  <Row justify="between">
    <Heading>周末工作坊预算</Heading>
    <Badge tone={profit >= 0 ? "good" : "warn"}>{profit >= 0 ? "已回本" : "未回本"}</Badge>
  </Row>
  <Grid min={118}>
    <Metric large label="预计结余" value={(profit < 0 ? "−" : "") + "¥" + Math.abs(profit)} tone={profit >= 0 ? "good" : "bad"} />
    <Metric large label="保本人数" value={breakeven > 30 ? ">30" : breakeven} unit="人" />
    <Metric label="单人毛利" value={"¥" + each} />
  </Grid>
  <Slider label="单人票价" min={80} max={300} step={10} value={price} format={v => "¥" + v} onChange={setPrice} />
  <Slider label="报名人数" min={0} max={30} step={1} value={seats} unit=" 人" onChange={setSeats} />
  <Switch label="增加 500 元推广费" checked={promo} onChange={setPromo} />
</Stack>
```
"""

PAYLOAD_B2 = """
点击折线节点可直接反向联动上方滑块：

```openblocks
// @openblocks
const [price] = useValue("price", 160)
const [seats, setSeats] = useValue("seats", 18)
const [promo] = useValue("promo", false)
const fixed = 1800 + (promo ? 500 : 0)
const each = price - 45
const counts = [0, 5, 10, 15, 18, 20, 25, 30]
const profits = counts.map(n => n * each - fixed)
const active = counts.reduce((best, n, i) => Math.abs(n - seats) < Math.abs(counts[best] - seats) ? i : best, 0)
return <Stack gap={10}>
  <Chart kind="line" data={profits} labels={counts.map(n => n + "人")} value={active} onChange={i => setSeats(counts[i])} format={x => (x < 0 ? "−" : "") + "¥" + Math.abs(x)} />
  <Caption>当前（{seats} 人）：总收入 ¥{seats * price} − 物料 ¥{seats * 45} − 固定成本 ¥{fixed} = ¥{seats * each - fixed}</Caption>
</Stack>
```
"""

PAYLOAD_MID_HEAD = """正在流式生成交互控件（围栏尚未闭合）：

```openblocks
// @openblocks
const [price, setPrice] = useValue("price", 160)
return <Stack panel>
  <Metric large label="单人票价" value={"¥" + price} />
  <Slider label="单人票价" min={80} max={300} step={10} value={price} onChange={setPrice} />
"""

PAYLOAD_MID_TAIL = """  <Caption>流式补齐完成。</Caption>
</Stack>
```
"""

PAYLOAD_COUNTER_P1 = """先调节人数滑块（下方统计块尚未到达前即可操作）：

```openblocks
// @openblocks
const [n, setN] = useValue("people", 4)
return <Slider label="参与人数" min={1} max={12} value={n} onChange={setN} />
```
"""

PAYLOAD_COUNTER_P2 = """
按每人 **2 块披萨、1 杯饮料** 准备：

```openblocks
// @openblocks
const [n] = useValue("people", 4)
return <Grid cols={2}><Metric label="披萨块数" value={2 * n} unit="块" /><Metric label="饮料杯数" value={n} unit="杯" /></Grid>
```
"""

PAYLOAD_ERROR_DEGRADE = """前置说明文字保持可见。

```openblocks
// @openblocks
return <Stack>{undeclaredVariable.boom()}</Stack>
```

中间正文不受故障块影响。

```openblocks
// @openblocks
const [ok, setOk] = useValue("recovered", true)
return <Stack panel><Badge tone="good">后续块正常运行</Badge><Switch label="恢复开关" checked={ok} onChange={setOk} /></Stack>
```
"""

PAYLOAD_PLAIN_JSX = """下面是一段普通 JSX 示例代码（不应被执行）：

```jsx
const [n, setN] = useState(1)
return <button onClick={() => setN(n + 1)}>Count: {n}</button>
```
"""


class MockLLMController:
    def __init__(self):
        self.lock = threading.Lock()
        self.chunks = []
        self.chunk_delay = 0.0
        self.finish_reason = "stop"
        self.pause_after_index = None
        self.release_event = threading.Event()
        self.calls = 0
        self.trap_hits = 0
        self.last_system_prompt = ""
        self.tools_once = []
        self.ask_user_once = None
        self.last_tool_result = ""

    def configure(self, chunks, finish_reason="stop", pause_after_index=None, chunk_delay=0.0):
        with self.lock:
            self.chunks = list(chunks)
            self.finish_reason = finish_reason
            self.pause_after_index = pause_after_index
            self.chunk_delay = chunk_delay
            self.release_event.clear()

    def release(self):
        self.release_event.set()


def start_mock_server(ctrl: MockLLMController):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path.startswith("/trap"):
                ctrl.trap_hits += 1
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"trapped")
                return
            self.send_response(404)
            self.end_headers()

        def do_POST(self):
            te = (self.headers.get("Transfer-Encoding") or "").lower()
            if "chunked" in te:
                buf = bytearray()
                while True:
                    line = self.rfile.readline()
                    if not line:
                        break
                    size_str = line.split(b";", 1)[0].strip()
                    if not size_str:
                        continue
                    n = int(size_str, 16)
                    if n == 0:
                        self.rfile.readline()
                        break
                    buf.extend(self.rfile.read(n))
                    self.rfile.readline()
                raw = bytes(buf)
            else:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b""
            capture = False
            try:
                req = json.loads(raw.decode("utf-8"))
                for msg in req.get("messages", []):
                    if msg.get("role") in ("system", "developer"):
                        c = msg.get("content", "")
                        if isinstance(c, list):
                            c = "\n".join(str(p.get("text", "")) for p in c if isinstance(p, dict))
                        capture = str(c).startswith("You are Stage 1 of a two-stage cross-session memory system.")
                        if not capture:
                            ctrl.last_system_prompt = str(c)
                    elif msg.get("role") == "tool":
                        ctrl.last_tool_result = str(msg.get("content", ""))
            except Exception:
                pass

            # Background memory extraction must not consume the next user turn's
            # one-shot tool result or replay a paused stream while the page closes.
            if capture:
                chunks = ['{"outcome":"noop","observations":[]}']
                finish_reason, pause_idx, cdelay = "stop", None, 0
                tools_once, ask_user_once = [], None
            else:
                with ctrl.lock:
                    chunks = list(ctrl.chunks)
                    finish_reason = ctrl.finish_reason
                    pause_idx = ctrl.pause_after_index
                    cdelay = ctrl.chunk_delay
                    tools_once, ctrl.tools_once = ctrl.tools_once, []
                    ask_user_once, ctrl.ask_user_once = ctrl.ask_user_once, None
                    ctrl.calls += 1

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()

            def emit(delta, fin=None, usage=None):
                body = {
                    "id": "mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": fin}],
                }
                if usage:
                    body["usage"] = usage
                self.wfile.write(("data: " + json.dumps(body, ensure_ascii=False) + "\n\n").encode("utf-8"))
                self.wfile.flush()

            if ask_user_once:
                emit({"role": "assistant", "tool_calls": [{
                    "index": 0, "id": "ask-user-1", "type": "function",
                    "function": {"name": "ask_user", "arguments": json.dumps(ask_user_once, ensure_ascii=False)},
                }]})
                emit({}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            if tools_once:
                emit({"role": "assistant", "tool_calls": [
                    {"index": i, "id": f"live-{i}", "type": "function",
                     "function": {"name": name, "arguments": json.dumps(args, ensure_ascii=False)}}
                    for i, (name, args) in enumerate(tools_once)
                ]})
                emit({}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            first = True
            for i, chunk in enumerate(chunks):
                delta = {"content": chunk}
                if first:
                    delta["role"] = "assistant"
                    first = False
                emit(delta, None)
                if pause_idx is not None and i == pause_idx:
                    ctrl.release_event.wait(timeout=15.0)
                elif cdelay > 0 and i >= 2:
                    time.sleep(cdelay)
            emit({}, finish_reason, usage={"prompt_tokens": 1200, "completion_tokens": 350, "total_tokens": 1550})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

    port = find_free_port()
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, port


def http_json(url, method="GET", body=None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))


def timeline_checks(page, base, ctrl, out):
    """Run against the same real local server with two overlapping provider streams."""
    page.set_default_timeout(5500)
    page.goto(base)
    page.locator("body.online").wait_for()
    assert not page.locator("#rail,#call,#invite,[data-tab=inbox]").count(), "obsolete navigation"
    page.locator("body.timelineReady").wait_for()
    main_chat = http_json(base + "/timeline")["chatSessionId"]
    prompt = page.locator("#prompt")

    def send(text, answer, wait=False):
        ctrl.configure([answer, " · 完成"], pause_after_index=0 if wait else None)
        prompt.fill(text)
        with page.expect_request(lambda r: r.url.endswith("/prompt")) as req:
            page.locator("#send").click()
        expected = answer if wait else answer + " · 完成"
        page.locator("#messages .text").filter(has_text=expected).last.wait_for()
        if wait:
            page.locator('#send[aria-label="停止生成"]:enabled').wait_for()
        else:
            page.locator('#send[aria-label="发送消息"]:disabled').wait_for()
        return req.value

    def panel(tab):
        if not page.locator("body.showProfile").count():
            page.locator("#portrait").click()
        page.locator(f"[data-tab={tab}][role=tab]").click()

    question = "北店月租三万。南店月租四万。"
    assert send(question, "收到").url.endswith(f"/{main_chat}/prompt")
    prompt.fill("主聊天草稿")
    page.locator("#file").set_input_files({"name": "main-only.txt", "mimeType": "text/plain", "buffer": b"main only"})
    page.locator("#attachments .attachChip").wait_for()
    panel("topics")
    ctrl.configure(['{"groups":[{"title":"北店","sources":[1]},{"title":"南店","sources":[2]}],"skip":[3]}'])
    page.locator("#extractTopics").click()
    page.locator(".topicItem").filter(has_text="北店").click()
    page.locator("dialog .evidence").wait_for()
    assert "三万" in page.locator("dialog").inner_text() and "四万" not in page.locator("dialog").inner_text()
    page.locator("#chatTopic").click()
    assert not prompt.input_value(), "draft crossed into a pinned topic"
    assert not page.locator("#attachments .attachChip").count(), "attachment crossed into a pinned topic"
    selected = send("更新为五万", "已更新")
    assert "main-only.txt" not in selected.post_data
    assert selected.post_data_json.get("topicId") and selected.url.endswith(f"/{main_chat}/prompt")
    page.locator("#clearScope").click()
    assert prompt.input_value() == "主聊天草稿"
    assert page.locator("#attachments .attachName").inner_text() == "main-only.txt"
    page.locator("#attachments .attachRemove").click()
    panel("topics")
    page.locator(".topicItem").filter(has_text="北店").click()
    page.locator("#taskFromTopic").click()
    page.locator("#taskTitle").fill("北店核算")
    page.locator("#saveTask").click()
    page.locator("#showBrief").click()
    page.locator("dialog .evidence").wait_for()
    assert "三万" in page.locator("dialog").inner_text() and "四万" not in page.locator("dialog").inner_text()
    page.keyboard.press("Escape")
    print("[PASS] Topic recall, session routing and frozen task brief")
    index_reads = []
    page.on("request", lambda r: index_reads.append(r.url) if r.url.endswith("/topics") else None)
    ctrl.tools_once = [("current_time", {})]
    a = send("核算北店", "甲流式结果", True)
    panel("tasks")
    page.locator("#addTask").click()
    page.locator("#taskTitle").fill("南店核算")
    page.locator("#saveTask").click()
    page.locator("#scopeName").filter(has_text="南店核算").wait_for()
    b = send("核算南店", "乙流式结果", True)
    assert len({a.url, b.url, selected.url}) == 3
    assert "topicId" not in a.post_data_json and "topicId" not in b.post_data_json
    page.locator("#new").click()
    assert prompt.input_value() == "主聊天草稿"
    cards = page.locator("#messages .taskCard")
    for title, own, other in [("北店核算", "甲流式结果", "乙流式结果"), ("南店核算", "乙流式结果", "甲流式结果")]:
        card = cards.filter(has_text=title)
        card.get_by_text(own, exact=False).wait_for()
        assert other not in card.inner_text() and card.get_attribute("data-status") == "running"
    clock = cards.filter(has_text="北店核算").locator(".taskTools")
    assert "查询时间 · 已完成" in clock.inner_text() and "current_time" not in clock.inner_text()
    assert "第 2 步" in cards.filter(has_text="北店核算").inner_text()
    assert not cards.filter(has_text="南店核算").locator(".taskTools span").count()
    if out:
        page.screenshot(path=str(Path(out).with_name("parallel.png")))
    calls = ctrl.calls
    assert not index_reads, "task streams trigger full chat topic scans"
    page.reload()
    page.locator(".taskCard[data-status=running]").nth(1).wait_for()
    clock.get_by_text("查询时间 · 已完成", exact=True).wait_for()
    ctrl.release()
    page.locator(".taskCard[data-status=completed]").nth(1).wait_for()
    assert "甲流式结果 · 完成" in cards.filter(has_text="北店核算").inner_text()
    assert "乙流式结果 · 完成" in cards.filter(has_text="南店核算").inner_text()
    assert ctrl.calls == calls
    print("[PASS] Parallel streaming cards, separate drafts and reload without redispatch")
    cards.filter(has_text="北店核算").locator(".openTask").click()
    page.locator("#messages .text").filter(has_text="甲流式结果").wait_for()
    assert "乙流式结果" not in page.locator("#messages").inner_text()
    page.locator("#new").click()
    page.clock.set_fixed_time(datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(days=2))
    page.reload()
    page.locator(".taskCard.folded").nth(1).wait_for()
    assert "核算北店" in cards.filter(has_text="北店核算").inner_text()
    assert "核算南店" in cards.filter(has_text="南店核算").inner_text()
    page.set_viewport_size({"width": 375, "height": 760})
    page.wait_for_function("""() => {
        const panel = document.querySelector('#profile')
        return panel.inert && panel.getBoundingClientRect().x >= innerWidth
    }""")
    cards.first.locator(".taskFold").click()
    assert not cards.first.evaluate("el => el.classList.contains('folded')")
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    if out:
        page.screenshot(path=str(Path(out).with_name("mobile.png")))
    page.locator("#portrait").click()
    page.locator("#addTask").wait_for()
    page.locator("#closeAgent").click()
    page.locator("#account").click()
    with page.expect_download() as exported:
        page.get_by_role("menuitem", name="导出聊天").click()
    assert exported.value.suggested_filename.endswith(".md")
    transcript = exported.value.path().read_text(encoding="utf-8")
    assert question in transcript and "已更新 · 完成" in transcript
    for task_text in ("北店核算", "南店核算", "核算北店", "核算南店", "甲流式结果", "乙流式结果", "current_time"):
        assert task_text not in transcript, f"Task content leaked into main chat export: {task_text}"
    print("[PASS] Historical disclosure, task re-entry, mobile layout and chat export isolation")


def schedule_checks(page, base, ctrl, out, errors):
    page.set_default_timeout(6500)
    page.goto(base)
    page.locator("body.timelineReady").wait_for()
    legacy = page.evaluate("""() => {
        const reminders = JSON.stringify([{title:'旧本机提醒',time:Date.now()-5000,daily:true},
                                          {title:'已读提醒',time:Date.now()-6000,done:true}])
        localStorage.setItem('xgbot.reminders', reminders)
        return reminders
    }""")
    page.reload()
    page.locator("body.timelineReady").wait_for()
    page.locator("#portrait").click()
    assert not http_json(base+"/schedules")["schedules"] and not ctrl.calls
    assert not page.locator("#reminders:visible").count()
    page.locator("#addTask").click()
    page.locator("#taskTitle").fill("每日核对")
    page.locator("#reminders").click()
    assert page.locator("#reminderTitle").input_value() == "每日核对"
    assert not page.locator("#scheduleZone:visible, #misfire:visible").count()
    page.locator("#scheduleKind").select_option("cron")
    page.locator("#schedulePrompt").fill("草稿随任务保留")
    page.locator("#manualTask").click()
    assert page.locator("#taskTitle").input_value() == "每日核对"
    page.locator("#reminders").click()
    assert page.locator("#schedulePrompt").input_value() == "草稿随任务保留"
    assert page.locator("#scheduleKind").input_value() == "cron"
    page.locator(".scheduleDetails summary").click()
    page.locator("#reminderTitle").fill("每日核对")
    page.locator("#schedulePrompt").fill("检查库存并汇总")
    page.locator("#cronExpression").fill("15 8 * * MON-FRI")
    page.locator("#scheduleZone").fill("Asia/Shanghai")
    page.locator("#misfire").select_option("skip")
    if out:
        page.screenshot(path=str(Path(out).with_name("schedule.png")))
    page.locator("#saveReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    jobs = http_json(base+"/schedules")["schedules"]
    assert len(jobs)==1 and jobs[0]["misfire"]=="skip" and jobs[0]["cron"]=="15 8 * * MON-FRI"
    assert jobs[0]["timezone"]=="Asia/Shanghai" and jobs[0]["prompt"]=="检查库存并汇总" and not ctrl.calls
    row = page.locator(".reminder").filter(has_text="每日核对")
    assert "自定义周期" in row.inner_text() and jobs[0]["cron"] not in row.inner_text()
    row.click()
    page.locator("#toggleSchedule").click()
    row.get_by_text("已暂停", exact=False).wait_for()
    page.reload()
    row.click()
    page.locator("#toggleSchedule").click()
    page.locator("dialog").wait_for(state="hidden")
    assert http_json(base+"/schedules")["schedules"][0]["enabled"]
    # Browser reminders carry no authorization to execute a server task.
    # Create a daily schedule explicitly and verify the old data stays untouched.
    page.locator("#addTask").click()
    page.locator("#reminders").click()
    page.locator("#reminderTitle").fill("每日汇报")
    page.locator("#scheduleKind").select_option("daily")
    daily = datetime.datetime.now() + datetime.timedelta(hours=1)
    page.locator("#dailyTime").fill(daily.strftime("%H:%M"))
    page.locator("#saveReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    assert page.evaluate("localStorage.getItem('xgbot.reminders')") == legacy
    jobs = http_json(base+"/schedules")["schedules"]
    assert len(jobs) == 2 and not ctrl.calls
    job = next(j for j in jobs if j["title"] == "每日汇报")
    assert job["cron"] == f"{daily.minute} {daily.hour} * * *" and job["prompt"] == "每日汇报"
    daily_row = page.locator(".reminder").filter(has_text="每日汇报")
    assert "每天 " + daily.strftime("%H:%M") in daily_row.inner_text()
    print("[PASS] Daily and Cron schedules, timezone, missed-run policy, pause/resume, no implicit local migration")

    page.locator("#addTask").click()
    page.locator("#reminders").click()
    page.locator("#reminderTitle").fill("单次结算")
    page.locator("#schedulePrompt").fill("汇总昨天收入")
    def choose_time(when):
        # datetime-local normalizes zero seconds to HH:MM. Playwright compares
        # the string after fill(), so HH:MM:00 would fail once a minute.
        value = when.isoformat(timespec="seconds" if when.second else "minutes")
        field = page.locator("#reminderTime")
        field.fill(value)
        assert datetime.datetime.fromisoformat(field.input_value()) == when.replace(microsecond=0)

    choose_time((datetime.datetime.now() + datetime.timedelta(days=1)).replace(second=0))
    choose_time(datetime.datetime.now() + datetime.timedelta(seconds=4))
    ctrl.configure(["结算已完成"])
    page.locator("#saveReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    browser = page.context.browser
    page.close()
    deadline = time.monotonic()+9
    while time.monotonic()<deadline and not ctrl.calls:
        time.sleep(.1)
    assert ctrl.calls==1, "expected an unattended run with all tabs closed"
    page=browser.new_page()
    page.on("pageerror", lambda err: errors.append(str(err)))
    page.set_default_timeout(7000)
    page.goto(base)
    page.locator(".taskCard[data-status=completed]").filter(has_text="单次结算").wait_for()
    assert len(http_json(base+"/timeline")["tasks"])==1
    page.locator("#portrait").click()
    page.locator(".reminder").filter(has_text="单次结算").click()
    page.locator("#openLastTask").click()
    page.locator("#messages .text").filter(has_text="结算已完成").wait_for()
    assert ctrl.calls==1
    print("[PASS] Closed-page run, timeline result and navigation to the original task")

    page.locator("#new").click()
    page.locator("body.timelineReady").wait_for()
    if not page.locator("#addTask").is_visible():
        page.locator("#portrait").click()
    page.locator("#addTask").click()
    page.locator("#reminders").click()
    page.locator("#reminderTitle").fill("在页面内展示")
    choose_time(datetime.datetime.now() + datetime.timedelta(seconds=3))
    ctrl.configure(["第二项结果"])
    page.locator("#saveReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    # The first view refresh can fail while the service is restarting.
    missed = []
    def disconnect(route):
        missed.append(route.request.url)
        route.abort()
    page.route("**/timeline", disconnect, times=1)
    page.locator(".taskCard[data-status=completed]").filter(has_text="在页面内展示").wait_for(timeout=12000)
    assert len(missed)==1
    page.locator(".reminder").filter(has_text="在页面内展示").click()
    page.locator("#removeReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    assert ctrl.calls==2 and len(http_json(base+"/timeline")["tasks"])==2
    assert all(j["title"]!="在页面内展示" for j in http_json(base+"/schedules")["schedules"])
    print("[PASS] Live task card after a failed refresh and schedule deletion preserves prior runs")


def bot_checks(page, base, out):
    page.goto(base)
    page.locator("body.timelineReady").wait_for()
    page.locator("#portrait").click()
    page.locator("#addTask").click()
    assert not page.get_by_role("combobox", name="关联主题").count(), "no topics available to choose"
    page.keyboard.press("Escape")
    page.locator("#profileTabs button[data-tab=topics]").click()
    assert not page.locator("#topicSearch:visible, #extractTopics:visible").count(), "empty topic actions"
    page.locator("#profileContent .empty").wait_for()
    page.locator("#profileTabs button[data-tab=identity]").click()
    page.locator("#editAgent").click()
    page.locator("#agentName").fill("小星")
    page.locator("#botRole").fill("项目助理")
    page.locator("#botRequirements").fill("每周核对里程碑，列出尚未解决的问题。")
    page.locator("#botTone").fill("先说结论，再列依据。")
    page.locator("#saveAgent").click()
    page.locator("#profileContent").get_by_text("项目助理", exact=True).wait_for()
    identity = page.locator("#profileContent")
    assert not any(s in identity.inner_text() for s in ("操作权限", "记忆", "点击添加"))
    for label, field in [("角色与职责", "botRole"), ("做事习惯", "botRequirements"), ("说话风格", "botTone")]:
        identity.get_by_text(label, exact=True).click()
        assert page.locator("dialog :focus").get_attribute("id") == field
        page.keyboard.press("Escape")
    if out:
        page.screenshot(path=str(Path(out).with_name("identity.png")))
    profile = http_json(base+"/bot")["profile"]
    assert profile["tone"] == "先说结论，再列依据。"
    page.reload()
    page.locator("#profileName").get_by_text("小星", exact=True).wait_for()
    print("[PASS] Workspace identity, requirements and tone across reload")
    # Only servers configured by the operator appear as apps. Exercise actual grants.
    connections = page.locator("#profileTabs button[data-tab=apps]")
    connections.click()
    card = page.locator(".connectorCard")
    card.get_by_text("finance", exact=True).wait_for()
    assert card.count() == 1 and card.locator(".appIcon svg").count() == 1
    assert "财务数据" in card.inner_text() and "本地工作区" not in page.locator("#profileContent").inner_text()
    toggle = card.locator("[data-connector]")
    url = base + "/connectors/" + toggle.get_attribute("data-connector")
    assert toggle.inner_text() == "连接"
    before = http_json(base+"/connectors")["connectors"]
    grant = next(c["identity"] for c in before if c["name"] == "finance")
    assert grant["granted_tools"][0]["access"] == grant["access"] == "read_write"
    assert "可读写" in card.inner_text() and "只读" not in card.inner_text()
    page.route(url, lambda r: r.fulfill(status=409, json={"error": "授权失败"}), times=1)
    toggle.click()
    page.get_by_text("授权失败",exact=True).wait_for()
    assert toggle.is_enabled() and toggle.inner_text() == "连接"
    assert http_json(base+"/connectors")["connectors"] == before
    with page.expect_response(lambda r: r.url == url and r.request.method == "PUT") as result:
        toggle.click()
    assert result.value.ok
    page.reload()
    connections.click()
    card.get_by_text("断开", exact=True).wait_for()
    assert "已连接" in card.inner_text() and "可读写" in card.inner_text()
    assert toggle.evaluate("e => document.activeElement !== e && e.getBoundingClientRect().bottom <= innerHeight")
    if out:
        page.screenshot(path=str(Path(out).with_name("permissions.png")), animations="disabled")
    toggle.click()
    card.get_by_text("连接", exact=True).wait_for()
    after = http_json(base+"/connectors")["connectors"]
    assert before == after and any(c["id"] == "builtin_workspace" and c["implicit_skills_count"] for c in after)
    print("[PASS] Real app grants, failed connect, reload and disconnect without changing built-ins")

    def open_rules():
        page.keyboard.press("Control+,")
        page.locator('.settingsLink[data-page="permissions"]').click()
        page.locator(".ruleSettings summary").click()
        assert page.locator('[data-connector="builtin_terminal"]').count() == 0  # read-only server

    open_rules()
    rule_text = "修改文件前先问我"
    page.locator("#customRuleAction").select_option("ask_first")
    page.locator("#customRuleInput").fill(rule_text)
    page.locator("#addCustomRule").click()
    rule = page.locator(".ruleItem").filter(has_text=rule_text)
    rule.get_by_text("先问我", exact=True).wait_for()
    saved = http_json(base+"/rules")["rules"]
    assert len(saved) == 1 and saved[0]["action"] == "ask_first" and saved[0]["text"] == rule_text
    assert http_json(base+"/bot")["profile"] == profile
    page.reload()
    page.locator("body.timelineReady").wait_for()
    open_rules()
    rule.get_by_role("button", name="删除").click()
    rule.wait_for(state="detached")
    assert not http_json(base+"/rules")["rules"]
    page.keyboard.press("Escape")
    print("[PASS] Personal rules persist under permissions independently of the assistant profile")
    page.set_viewport_size({"width":375,"height":740})
    page.wait_for_function("() => document.querySelector('#profile')?.inert === true")
    page.locator("#portrait").click()
    connections.click()
    assert page.locator("#profileContent").evaluate("e=>e.scrollWidth<=e.clientWidth+1")
    page.locator("#editAgent").click()
    assert page.locator("#botRequirements").input_value().startswith("每周核对")
    old=http_json(base+"/bot")["profile"]
    old["tone"]="另一设备的修改"
    assert page.request.put(base+"/bot",data=old).ok
    with page.expect_response(lambda r: r.url == base+"/bot" and r.request.method == "PUT") as stale:
        page.locator("#saveAgent").click()
    assert stale.value.status == 409
    page.locator("dialog [role=alert]").get_by_text("已在别处修改",exact=False).wait_for()
    assert http_json(base+"/bot")["profile"]["tone"]=="另一设备的修改"
    print("[PASS] Mobile panel and stale edit conflict")


def mobile_chat_checks(page, base, ctrl, record):
    page.emulate_media(reduced_motion="no-preference")
    page.set_viewport_size({"width": 390, "height": 844})
    sid = http_json(base + "/sessions", "POST", {"name": "周末安排"})["id"]
    page.goto(base + "/#session/" + sid)
    page.locator("body.timelineReady #prompt:enabled").wait_for()
    ctrl.ask_user_once = {"question": "周末想做什么？", "options": ["散步", "看展"], "allow_custom": True}
    ctrl.configure(["那就去江边走走。"])
    prompt = page.locator("#prompt")
    prompt.fill("留出周六上午")
    prompt.press("Enter")
    choice = page.locator(".askOption").first
    choice.wait_for()
    page.locator(".askInput").fill("还没决定")
    pending = []
    page.route("**/confirm", lambda r: pending.append(r), times=1)
    with page.expect_request(lambda r: r.url.endswith("/confirm")):
        choice.click()
    pending_state = (choice.get_attribute("aria-pressed") == "true" and choice.is_disabled() and
                     not page.locator("#messages .exchange").count())
    pending.pop().fulfill(status=409, json={"error": "请重新选择"})
    page.locator(".askOption:enabled").first.wait_for()
    retry = (not page.locator(".askOption.chosen, .exchange").count() and
             page.locator(".askInput").input_value() == "还没决定")
    choice.click()
    reply = page.locator(".markdown").filter(has_text="那就去江边走走。")
    reply.wait_for()
    page.locator("#send:disabled").wait_for()
    def answered():
        exchange = page.locator("#messages .exchange")
        return (exchange.count() == 1 and "周末想做什么？" in exchange.inner_text()
                and "散步" in exchange.inner_text() and "还没决定" not in exchange.inner_text()
                and not page.locator(".activity-group, .askCard").count())
    live = answered()
    page.reload()
    reply.wait_for()
    restored = answered()
    page.locator("#account").tap()
    with page.expect_download() as download:
        page.locator("#exportMenu").tap()
    exported = Path(download.value.path()).read_text()
    consistent = (exported.count("周末想做什么？") == exported.count("散步") == 1 and
                  all(x not in exported for x in ["还没决定", "ask_user", "看展"]))
    record("44. 追问失败能重选，确认后的问答可恢复和导出",
           pending_state and retry and live and restored and consistent,
           {"pending": pending_state, "retry": retry, "answered": live, "restored": restored, "export": consistent})
    page.evaluate("navigator.clipboard.writeText = async text => {window.copied = text}")
    page.locator("#send:disabled").wait_for()
    gap = reply.evaluate("""e => document.querySelector('#composer').getBoundingClientRect().top -
        e.closest('.messageWrap').getBoundingClientRect().bottom""")
    hidden = page.locator(".meta").evaluate_all("bars => bars.every(n=>getComputedStyle(n).opacity==='0')")
    reply.tap()
    action = page.locator(".answerFooter .meta button")
    visible = action.evaluate("b => b === document.activeElement && b.clientHeight >= 40")
    if visible:
        action.tap()
    copied = page.evaluate("window.copied") == "那就去江边走走。"
    contrast = action.evaluate(r"""async b => {
        await Promise.allSettled(b.getAnimations().map(a => a.finished))
        const style = getComputedStyle(b)
        const luminance = color => {
            const [r,g,b] = color.match(/\d+/g).map(n => n/255).map(c => c<=.04045 ? c/12.92 : ((c+.055)/1.055)**2.4)
            return .2126*r + .7152*g + .0722*b
        }
        const a = luminance(style.color), bg = luminance(style.backgroundColor)
        return (Math.max(a,bg)+.05)/(Math.min(a,bg)+.05) >= 4.5
    }""")
    page.locator("#chatToggle").tap()
    no_keyboard = page.evaluate("!document.activeElement.matches('input,textarea')")
    record("45. 手机短对话靠近输入框，轻触消息才显示复制",
           0 <= gap <= 40 and hidden and visible and copied and contrast and no_keyboard,
           {"gap": gap, "quiet": hidden, "tap": visible, "copied": copied, "contrast": contrast,
            "keyboard_closed": no_keyboard})


def removal_checks(page, base, record):
    """Only disposable test data. Hold DELETE to distinguish intent from acknowledgement."""
    page.emulate_media(reduced_motion="no-preference")
    page.set_viewport_size({"width": 390, "height": 844})
    session = http_json(base + "/sessions", "POST", {"name": "临时讨论"})
    page.goto(base + "/")
    page.locator("body.timelineReady #prompt:enabled").wait_for()
    page.evaluate("""() => {
        window.removals = []
        document.addEventListener('animationstart', e => {
            if (e.animationName === 'erase') removals.push({
                modal: !!e.target.closest('dialog[open]'), item: e.target.className,
                dust: !!(e.target.closest('dialog') || document.body).querySelector('.particles')
            })
        })
    }""")
    lazy = not page.locator("#sessions .session").count()
    page.locator("#chatToggle").click()
    row = page.locator(".sessionRow").filter(has_text="临时讨论")
    other = page.locator("#sessions > .session").first.element_handle()
    row.locator(".sessionDel").click()
    pending = []
    page.route(base + "/sessions/" + session["id"], lambda route: pending.append(route), times=1)
    confirmation = page.locator("dialog .confirmDelete .danger")
    with page.expect_request(lambda r: r.method == "DELETE"):
        confirmation.click()
    locked = confirmation.is_disabled() and confirmation.get_attribute("aria-busy") == "true"
    stayed = row.is_visible() and page.evaluate("!removals.length && !document.querySelector('.particles')")
    pending.pop().fulfill(status=409, json={"error": "暂时无法删除"})
    page.get_by_text("暂时无法删除", exact=False).wait_for()
    retry = row.is_visible() and confirmation.is_enabled() and page.evaluate("!removals.length")
    confirmation.click()
    row.wait_for(state="detached")
    page.get_by_text("会话已删除", exact=True).wait_for()
    page.locator(".particles").wait_for(state="detached")
    gone = not any(s["id"] == session["id"] for s in http_json(base + "/sessions"))
    effects = page.evaluate("removals")
    kept = other.evaluate("e=>e.isConnected")
    record("41. 会话删除等待确认，失败可重试，成功后才消散并收起",
           lazy and locked and stayed and retry and gone and kept and len(effects) == 1 and effects[0]["dust"],
           {"lazy": lazy, "locked": locked, "stayed": stayed, "retry": retry, "deleted": gone, "kept": kept, "effects": effects})
    page.keyboard.press("Escape")
    page.locator("#account").click()
    page.locator("#menuMemory").click()
    for note in ["每周六散步", "下午喜欢喝茶"]:
        page.locator(".memoryQuickAdd input").fill(note)
        page.locator(".memoryQuickAdd button").click()
        page.locator(".memoryItem.pending").filter(has_text=note).wait_for()
    walk = page.locator(".memoryItem.pending").filter(has_text="每周六散步")
    tea = page.locator(".memoryItem.pending").filter(has_text="下午喜欢喝茶")
    sibling = tea.element_handle()
    walk.locator(".memoryForgetBtn").click()
    walk.wait_for(state="detached")
    page.locator(".particles").wait_for(state="detached")
    effects = page.evaluate("removals.filter(r => r.modal && r.item.includes('memoryItem'))")
    preserved = tea.is_visible() and sibling.evaluate("n=>n.isConnected")
    page.emulate_media(reduced_motion="reduce")
    tea.locator(".memoryForgetBtn").click()
    tea.wait_for(state="detached")
    quiet = page.evaluate("removals.filter(r=>r.modal).length === 1 && !document.querySelector('.particles')")
    status = page.locator("dialog #toast").inner_text() == "已忘掉这条记忆"
    record("42. 记忆消散在弹窗内完成，减少动态效果时仍有文字确认",
           preserved and len(effects) == 1 and effects[0]["dust"] and quiet and status,
           {"kept_sibling": preserved, "effects": effects, "quiet": quiet, "status": status})
    page.keyboard.press("Escape")

    # The first delete reaches the server first, but its older list arrives last.
    notes = [{"id": "note-a", "statement": "甲"}, {"id": "note-b", "statement": "乙"}]
    def memory_route(route):
        if route.request.method == "DELETE":
            notes[:] = [o for o in notes if not route.request.url.endswith(o["id"])]
            if notes:
                pending.append((route, notes.copy()))
                return
        route.fulfill(json={"ok": True, "deleted": True, "inbox": notes})
    page.route("**/memories/**", memory_route)
    try:
        page.locator("#account").click()
        page.locator("#menuMemory").click()
        with page.expect_request(lambda r: r.method == "DELETE"):
            page.locator("[data-inbox-id=note-a] .memoryForgetBtn").click()
        page.locator("[data-inbox-id=note-b] .memoryForgetBtn").click()
        page.locator("[data-inbox-id=note-b]").wait_for(state="detached")
        request, old = pending.pop()
        with page.expect_response(lambda r: r.url.endswith("/note-a")) as delayed:
            request.fulfill(json={"ok": True, "deleted": True, "inbox": old})
        assert delayed.value.json()["inbox"] == old
        page.locator(".memoryEmpty").wait_for()
        record("43. 较早的删除响应晚到，不会恢复随后删掉的记忆", not page.locator(".memoryItem").count(), {})
    finally:
        page.unroute("**/memories/**", memory_route)
        page.keyboard.press("Escape")


def workbench_checks(page, record):
    """Exercise the empty chat before the transcript benchmark takes over the page."""
    page.set_viewport_size({"width": 1360, "height": 858})
    page.emulate_media(reduced_motion="no-preference")
    page.locator("#welcome .suggestItem").first.wait_for()
    page.locator("#prompt:enabled").wait_for()
    idle = page.evaluate("""() => document.querySelector('#composerShell')
        .getAnimations({subtree:true}).filter(a => a.playState === 'running' &&
            a.effect.getTiming().iterations === Infinity).length""")
    page.emulate_media(reduced_motion="reduce")
    failures = []
    for w, h in [(1360, 858), (768, 900), (390, 844), (320, 568), (844, 390), (390, 310)]:
        page.set_viewport_size({"width": w, "height": h})
        layout = page.evaluate("""() => {
            const rect = sel => document.querySelector(sel).getBoundingClientRect()
            const input = rect('#composer')
            const inBounds = r => r.width && r.left >= -1 && r.right <= innerWidth + 1 &&
                r.top >= -1 && r.bottom <= innerHeight + 1
            const controls = ['#attach','#send','#chatToggle','#portrait','#account'].map(rect)
            const suggestions = [...document.querySelectorAll('.suggestItem')].map(e=>e.getBoundingClientRect())
            const center = (input.top + input.height/2)/innerHeight
            return {
                composer: inBounds(input) && (innerHeight < 520 || (center > .34 && center < .73)),
                controls: controls.every(r=>inBounds(r) && (innerWidth > 760 || Math.min(r.width,r.height)>=44)),
                suggestions: innerHeight < 480 || (suggestions.length > 0 && suggestions.length <= 3 &&
                    suggestions.every(r=>inBounds(r) && (r.bottom<=input.top || r.top>=input.bottom))),
                overflow: document.documentElement.scrollWidth > innerWidth + 1 ||
                    document.querySelector('main').scrollWidth > document.querySelector('main').clientWidth + 1
            }
        }""")
        if not all(layout[k] for k in ("composer", "suggestions", "controls")) or layout["overflow"]:
            failures.append([w, h, layout])
    record("26. 新会话输入框、窄屏触控目标与空闲动画", not failures and idle == 0,
           {"bad_layouts": failures, "idle_animations": idle})

    page.set_viewport_size({"width": 390, "height": 844})
    page.locator("#prompt").fill("还没写完")
    page.locator("#chatToggle").click()
    search_focused = page.locator("#historySearch").evaluate("el => el === document.activeElement")
    page.keyboard.press("Escape")
    history_focus = page.evaluate("document.activeElement.id")
    page.locator("#portrait").click()
    panel_focus = page.evaluate("document.querySelector('#profile').contains(document.activeElement)")
    page.keyboard.press("Escape")
    portrait_focus = page.evaluate("document.activeElement.id")
    page.set_viewport_size({"width": 1360, "height": 858})
    page.locator("#chatToggle").click()
    page.locator("#portrait").click()
    page.keyboard.press("Escape")
    closed_focused = page.evaluate("""() => document.querySelector('#profile').inert &&
        !document.querySelector('#sidebar').inert && document.activeElement.id === 'portrait'""")
    page.keyboard.press("Escape")
    page.locator("#portrait").click()
    page.locator("#profileTabs [data-tab=identity]").click()
    page.locator("#portrait").click()
    closed_from_profile = page.locator("#profile").evaluate("el=>el.inert")
    if not closed_from_profile:
        page.keyboard.press("Escape")
    record("27. 两侧抽屉的键盘焦点与草稿保护",
           search_focused and history_focus == "chatToggle" and panel_focus and portrait_focus == "portrait"
           and closed_focused and closed_from_profile and page.locator("#prompt").input_value() == "还没写完",
           {"search": search_focused, "history_return": history_focus, "panel": panel_focus,
            "panel_return": portrait_focus, "closed_focused": closed_focused, "toggle": closed_from_profile})
    page.set_viewport_size({"width": 320, "height": 568})
    page.locator("#prompt").fill("")
    page.keyboard.press("Control+,")
    page.locator(".settingsContent").wait_for()
    switches = page.get_by_role("switch").count()
    fits = page.locator(".settingsContent").evaluate("n => n.scrollWidth <= n.clientWidth + 1")
    simple = not page.locator(".answerOptions, [aria-label='收起已完成的步骤']").count()
    page.locator('.settingsLink[data-page="permissions"]').click()
    charts = page.get_by_role("switch", name="自定义图表")
    before = charts.get_attribute("aria-checked")
    charts.click()
    kept = charts.is_visible() and charts.get_attribute("aria-checked") != before
    charts.click()
    kept = kept and charts.get_attribute("aria-checked") == before
    policies = page.locator(".policyOption:visible").count()
    # A rejected change must not silently become the default for future sessions.
    selected = page.locator('.policyOption[aria-pressed="true"]').get_attribute("data-mode")
    stored = page.evaluate("localStorage.getItem('xgbot.permissionMode')")
    other = page.locator('.policyOption[aria-pressed="false"]')
    page.route("**/permission-mode", lambda route: route.fulfill(status=409, json={"error": "偏好保存冲突"}), times=1)
    other.click()
    page.get_by_text("偏好保存冲突", exact=True).wait_for(state="attached")
    preserved = (page.evaluate("localStorage.getItem('xgbot.permissionMode')") == stored and
                 page.locator('.policyOption[aria-pressed="true"]').get_attribute("data-mode") == selected)
    other.click()
    page.locator(f'.policyOption[data-mode="{selected}"][aria-pressed="false"]').wait_for()
    other.click()
    page.locator(f'.policyOption[data-mode="{selected}"][aria-pressed="true"]').wait_for()
    page.keyboard.press("Escape")
    record("28. 设置按需展开、操作权限保存失败保留原值",
           switches == 0 and policies == 2 and simple and kept and fits and preserved,
           {"switches_before_expansion": switches, "policies": policies, "reversible": kept, "no_redundant_options": simple,
            "fits": fits, "rejected_change_preserved_default": preserved})

    prompt = page.locator("#prompt")
    prompt.fill("草稿")
    writes = prompt.evaluate("""input => {
        const observer = new MutationObserver(() => {})
        observer.observe(document.querySelector('main'), {subtree: true, childList: true,
            attributeFilter: ['disabled', 'title', 'placeholder', 'aria-label']})
        for (let i = 0; i < 40; i++) {
            input.value += '字'
            input.dispatchEvent(new Event('input', {bubbles: true}))
        }
        const changes = observer.takeRecords()
        observer.disconnect()
        return changes.length
    }""")
    prompt.fill("一段长草稿，需要查看更多行。\n" * 28)
    page.locator("#file").set_input_files([
        {"name": f"项目整理说明文档第{i}.txt", "mimeType": "text/plain", "buffer": b"sample"} for i in range(6)
    ])
    page.locator("#attachments .attachChip").nth(5).wait_for(state="attached")
    clipped = []
    for w, h in [(390, 310), (320, 358), (320, 568), (844, 390)]:
        page.set_viewport_size({"width": w, "height": h})
        if not page.evaluate("""() => ['#prompt', '#send', '#attach'].every(sel => {
            const el = document.querySelector(sel), r = el.getBoundingClientRect()
            return !el.disabled && r.top >= 0 && r.bottom <= innerHeight &&
                el.contains(document.elementFromPoint(r.x+r.width/2, r.y+r.height/2))
        })"""):
            clipped.append([w, h])
    page.set_viewport_size({"width": 1360, "height": 858})
    prompt.fill("")
    can_send = page.locator("#send").is_enabled()
    for _ in range(6):
        page.locator(".attachRemove").first.click()
    record("29. 连续输入避免重复刷新，长草稿与多附件不挡发送",
           writes == 0 and not clipped and can_send and page.locator("#send").is_disabled(),
           {"control_writes": writes, "clipped": clipped, "attachment_only": can_send})


def motion_checks(page, ctrl, record):
    """Run against an empty secondary chat, with a real stream and confirmation."""
    page.emulate_media(reduced_motion="no-preference")
    page.add_init_script("""(() => {
        window.starts = []
        document.addEventListener('animationstart', e => starts.push(e.animationName))
        window.confirms = 0
        const fetch = window.fetch.bind(window)
        window.fetch = (url, ...args) => {
            if (String(url).endsWith('/confirm')) confirms++
            return fetch(url, ...args)
        }
    })()""")
    page.reload()
    page.locator("body.online #prompt:enabled").wait_for()
    page.locator("#welcome .suggestItem").first.wait_for()
    page.evaluate("""async () => {
        await Promise.allSettled(document.querySelector('.intro').getAnimations({subtree:true}).map(a=>a.finished))
    }""")
    entry = page.evaluate("starts.includes('fuse')")
    page.locator("#account").click()
    no_export = page.locator("#exportMenu").is_hidden()
    page.keyboard.press("Escape")
    file = {"name": "计划.txt", "mimeType": "text/plain", "buffer": b"demo"}
    page.locator("#file").set_input_files(file)
    burst = page.locator(".attachRemove").evaluate("""btn => {
        btn.click()
        const p = document.querySelector('.particles')
        return p?.ariaHidden === 'true' && getComputedStyle(p).pointerEvents === 'none' &&
            p.childElementCount > 1 && p.childElementCount <= 12
    }""")
    page.locator(".particles").wait_for(state="detached")
    record("31. 首屏融合与轻量粒子收尾，不干扰发送", entry and burst and page.locator("#send").is_disabled(),
           {"entry": entry, "particles": burst})

    ctrl.configure(["正在整理", "周末计划。"], pause_after_index=0)
    prompt = page.locator("#prompt")
    prompt.fill("周末计划")
    try:
        page.locator("#send").click()
        page.locator(".streaming .markdown").last.wait_for()
        page.set_viewport_size({"width": 320, "height": 568})
        live = page.evaluate("""async () => {
            const button = document.querySelector('#portrait')
            await Promise.allSettled(button.getAnimations({subtree:true})
                .filter(a=>a.effect.getTiming().iterations!==Infinity).map(a=>a.finished))
            const r = button.getBoundingClientRect(), label = document.querySelector('#islandState')
            return {
                avatar: button.dataset.mood==='writing' && starts.includes('nod'),
                status: label?.textContent, readable: !!label?.clientWidth && label.scrollWidth<=label.clientWidth+1,
                clear: r.right <= document.querySelector('.headerRight').getBoundingClientRect().left &&
                    r.left >= document.querySelector('#chatToggle').getBoundingClientRect().right,
                flow: document.getAnimations().some(a=>a.animationName==='edge-flow')
            }
        }""")
    finally:
        ctrl.release()
    page.locator("#send:disabled").wait_for()
    still = page.evaluate("""() => document.querySelector('#portrait').dataset.mood === 'idle' &&
        !document.querySelector('#islandState')?.textContent &&
        !document.getAnimations().some(a=>a.effect.getTiming().iterations===Infinity)""")
    record("32. 流式状态可读、不挡窄屏导航，结束即停", all(live.values()) and live.get("status") == "正在回答" and still,
           {"live": live, "idle": still})

    ctrl.ask_user_once = {"question": "周末更想去哪儿？", "options": ["看展", "散步"], "allow_custom": True}
    ctrl.configure(["已安排。"])
    prompt.fill("选地点")
    page.locator("#send").click()
    option = page.locator(".askOption").first
    option.wait_for()
    origin = page.url
    paused = page.evaluate("""() => document.querySelector('#portrait').dataset.mood === 'asking' &&
        document.querySelector('#islandState')?.textContent === '等待回复' &&
        !document.getAnimations().some(a=>a.animationName === 'edge-flow')""")
    page.locator(".askInput").fill("还在考虑")
    page.locator("#new").click()
    page.locator("#new").wait_for(state="hidden")
    prompt.wait_for()
    isolated = page.locator("#hitlDock").is_hidden()
    page.goto(origin)
    option.wait_for()
    kept = page.locator(".askInput").input_value() == "还在考虑"
    immediate = option.evaluate("b => { b.click(); b.click(); return window.confirms === 1 }")
    page.locator("#messages .markdown").get_by_text("已安排。").wait_for()
    page.locator("#hitlDock").wait_for(state="hidden")
    record("33. 提问卡按会话隔离，回答立即提交且仅提交一次",
           paused and isolated and kept and immediate and page.evaluate("confirms") == 1,
           {"paused": paused, "isolated": isolated, "draft": kept, "immediate": immediate})

    page.set_viewport_size({"width": 1280, "height": 800})
    page.keyboard.press("Control+,")
    page.locator(".settingsContent").wait_for()
    theme = page.evaluate("""async () => {
        const root = document.documentElement, initial = root.dataset.theme
        const choices = [...document.querySelector('.settingsRow .buiSegmented').children]
        const other = initial === 'light' ? 1 : 0
        const native = document.startViewTransition?.bind(document)
        let calls = 0, active
        if (native) document.startViewTransition = cb => { calls++; return active = native(cb) }
        choices[other].click()
        await active?.finished
        const mirrored = !native || (calls===1 && starts.includes('mirror-open'))
        const changed = root.dataset.theme !== initial
        choices[1-other].click(); choices[other].click(); choices[1-other].click()
        await active?.finished
        const settled = root.dataset.theme === initial && choices[1-other].ariaPressed==='true'
        window.themeCalls = () => calls
        return {mirrored, changed, settled}
    }""")
    page.emulate_media(reduced_motion="reduce")
    reduced = page.evaluate("""() => {
        const count = themeCalls(), root = document.documentElement, old = root.dataset.theme
        const choices = [...document.querySelector('.settingsRow .buiSegmented').children]
        const i = old==='light' ? 1 : 0
        choices[i].click()
        const changed = root.dataset.theme !== old
        choices[1-i].click()
        return count === themeCalls() && changed && root.dataset.theme === old
    }""")
    page.keyboard.press("Escape")
    page.locator("#file").set_input_files(file)
    quiet = page.locator(".attachRemove").evaluate("""b => {
        b.click()
        return !document.querySelector('.particles') && !document.getAnimations().some(a=>a.playState==='running')
    }""")
    record("34. 镜像换肤支持快速连续切换，减少动态效果时立即完成",
           all(theme.values()) and reduced and quiet, {**theme, "immediate": reduced, "quiet": quiet})

    page.locator("#account").click()
    export_after_reply = page.locator("#exportMenu").is_visible()
    page.keyboard.press("Escape")
    picker = page.locator("#file")
    accepts_images = "image" in picker.get_attribute("accept")
    picker.set_input_files({"name": "photo.png", "mimeType": "image/png", "buffer": b"\x89PNG\r\n"})
    rejected = page.locator("#send").is_disabled() and not page.locator(".attachChip").count()
    if not rejected:
        page.locator(".attachRemove").first.click()
    picker.set_input_files(file)
    page.locator(".attachChip").wait_for()
    ctrl.configure(["好的。"] + [f"内容{i}。" for i in range(15)], pause_after_index=14, chunk_delay=0.055)
    try:
        with page.expect_request(lambda r: r.url.endswith("/prompt")) as sent:
            page.locator("#send").click()
        message = sent.value.post_data_json["message"]
        record("35. 仅在有对话时提供导出，文件只接收可发送正文的文本",
               no_export and export_after_reply and not accepts_images and rejected and
               "计划.txt" in message and "demo" in message and "photo.png" not in message,
               {"empty_chat": no_export, "with_chat": export_after_reply, "images_rejected": rejected,
                "text_sent": "demo" in message})
        page.locator(".streaming .markdown").last.wait_for()
        page.evaluate("""() => {
            window.writes = {}
            window.observer = new MutationObserver(records => {
                for (const {target,attributeName} of records) {
                    const key = (target.id || target.tagName) + '.' + (attributeName || 'content')
                    writes[key] = (writes[key] || 0) + 1
                }
            })
            const selectors = '#older,#newer,#new,#scopeBar,#parallel,#welcome,#taskStart,#status,#notice,#prompt,#portrait'
            for (const node of document.querySelectorAll(selectors)) {
                observer.observe(node, {attributes:true, childList:true, subtree:true})
            }
        }""")
        page.locator(".streaming .markdown").get_by_text("内容13。").last.wait_for()
        writes = page.evaluate("() => { observer.disconnect(); return writes }")
        record("36. 连续流式输出不重复改写导航、状态和输入区", not writes, writes)
    finally:
        ctrl.release()
    page.locator("#send:disabled").wait_for()

    page.emulate_media(reduced_motion="no-preference")
    eyes = page.locator("#portrait .eyes")
    def gaze():
        return eyes.evaluate("""async el => {
            await Promise.allSettled(el.getAnimations().map(a=>a.finished))
            return getComputedStyle(el).transform
        }""")
    idle = gaze()
    page.evaluate("() => { starts.length = 0 }")
    prompt.fill("接下来呢？")
    typing = gaze()
    ctrl.configure(["", "明天再接着聊。"], pause_after_index=0)
    try:
        prompt.press("Enter")
        page.locator('#portrait[data-mood=thinking]').wait_for()
        thinking = gaze()
        feedback = page.evaluate("""() => {
            const status = document.querySelector('#status')
            return {
                typing: !status.hidden && status.querySelectorAll('i').length === 3,
                quiet: !status.innerText.trim() && !status.querySelector('.statusTime'),
                reaction: ['rebound', 'ponder', 'island-open'].every(a=>starts.includes(a))
            }
        }""")
        feedback["gaze"] = len({idle, typing, thinking}) == 3
    finally:
        ctrl.release()
    page.locator('#portrait[data-mood=idle]').wait_for()
    feedback["idle"] = gaze() == idle and page.locator("#status").is_hidden()
    record("37. 输入、等待首字和结束时头像响应，避免重复状态和秒表", all(feedback.values()), feedback)

    # Free text answers and steering are different requests. Never mix drafts or submit both.
    ctrl.ask_user_once = {"question": "你想几点出发？", "allow_custom": True}
    ctrl.configure(["好，九点出发。"])
    prompt.fill("问问我出发时间")
    prompt.press("Enter")
    answer = page.locator(".askInput")
    answer.wait_for()
    assert prompt.is_hidden() and page.locator("#attach").is_hidden()
    assert page.locator("#send").get_attribute("aria-label") == "停止生成"
    answer.fill("九点")
    page.locator(".askMode").click()
    assert answer.is_hidden() and not prompt.input_value()
    prompt.fill("别忘了带伞")
    page.locator(".askMode").click()
    assert prompt.is_hidden() and answer.input_value() == "九点"
    with page.expect_request(lambda r: r.url.endswith("/confirm")) as answered:
        answer.press("Enter")
    page.locator("#messages .markdown").get_by_text("好，九点出发。").wait_for()
    prompt.wait_for()
    custom = answered.value.post_data_json["updated_args"]["_answer"]
    preserved = prompt.input_value() == "别忘了带伞"
    record("38. 自由回答和补充消息共用输入区，提交时保留另一份草稿",
           custom == "九点" and preserved and page.evaluate("confirms") == 2,
           {"answer": custom, "draft": preserved})

    ctrl.ask_user_once = {"question": "还有什么想带的？", "options": ["外套", "水壶"], "allow_custom": True}
    ctrl.configure(["已收好。"])
    prompt.fill("问我行李清单")
    prompt.press("Enter")
    answer.wait_for()
    page.locator(".askMode").click()
    prompt.fill("也提醒我带伞")
    with page.expect_response(lambda r: r.url.endswith("/steer")) as steer:
        prompt.press("Enter")
    page.locator(".askMode").click()
    answer.wait_for()
    with page.expect_response(lambda r: r.url.endswith("/abort")) as abort:
        page.get_by_role("button", name="停止生成", exact=True).click()
    page.locator("#hitlDock").wait_for(state="hidden")
    record("39. 追问中补充消息走队列，停止不会误提交回答",
           steer.value.ok and steer.value.request.post_data_json["message"] == "也提醒我带伞" and
           abort.value.ok and page.evaluate("confirms") == 2 and prompt.is_visible(),
           {"steer": steer.value.status, "stop": abort.value.status})


def recovery_check(page, base, record):
    # Restore an interrupted snapshot without executing a real side effect.
    item = http_json(base + "/sessions", "POST", {"name": "核实操作", "enableUi": False})
    sid = item["id"]
    url = f"{base}/sessions/{sid}"
    snapshot = http_json(url)
    snapshot["run"] = {"turn": 1, "step": 1, "attempt": 1, "status": "interrupted", "needsReview": ["draft"]}
    snapshot["messages"] = [{"role": "assistant", "timestamp": 123, "content": [
        {"type": "toolCall", "id": "draft", "name": "write", "arguments": {"path": "周末计划.md", "content": "九点出发"}}]}]
    page.route(url, lambda route: route.fulfill(json=snapshot))
    try:
        page.goto("about:blank")
        page.goto(f"{base}/#session/{sid}")
        page.set_viewport_size({"width": 350, "height": 640})
        page.get_by_role("button", name="核实并继续", exact=True).click()
        panel = page.locator(".reconcileItem")
        target = "周末计划.md" in panel.inner_text()
        panel.locator("summary").click()
        details = "九点出发" in panel.inner_text()
        field = panel.locator("input")
        required = field.evaluate("i=>i.required && !i.checkValidity()")
        panel.locator("select").select_option("not_executed")
        disabled = field.is_disabled()
        page.keyboard.press("Escape")
        unique = page.locator("#notice").is_hidden() and page.locator("#prompt").is_disabled()
        record("40. 中断核实只有一个入口，能查目标和内容，明确未执行才可跳过填写",
               target and details and required and disabled and unique,
               {"target": target, "details": details, "validation": required and disabled, "unique": unique})
    finally:
        page.unroute(url)


def removal_performance(page, metrics):
    """Measure the UI separately from the file store with a fixed 240-note list."""
    notes = [{"id": str(i), "statement": f"这周末想去江边走走，下午和朋友逛书店。 {i}",
              "createdAt": 1798260000000 - i * 60000} for i in range(240)]

    def serve(route):
        if route.request.method == "DELETE":
            removed = route.request.url.rsplit("/", 1)[-1]
            notes[:] = [n for n in notes if n["id"] != removed]
        route.fulfill(json={"inbox": notes, "deleted": True, "ok": True})

    page.route("**/memories/**", serve)
    page.set_viewport_size({"width": 390, "height": 844})
    page.locator("#account").click()
    page.locator("#menuMemory").click()
    page.locator(".memoryItem").nth(len(notes)-1).wait_for(state="attached")
    page.wait_for_timeout(350)
    rows = []
    for _ in range(6):
        before = metrics()
        row = page.evaluate("""() => new Promise(resolve => {
            const items = [...document.querySelectorAll('.memoryItem')], target = items[1], frames = []
            let first, last
            function step(t) {
                if (first === undefined) {
                    first = t
                    target.querySelector('.memoryForgetBtn').click()
                } else frames.push(t - last)
                last = t
                if (t-first < 720) return requestAnimationFrame(step)
                const retained = items.filter(row => row.isConnected).length
                resolve({maxFrameMs: +Math.max(...frames).toFixed(1), framesOver25Ms: frames.filter(t=>t>25).length,
                    rebuilt: items.length - retained - 1, removed: !target.isConnected})
            }
            requestAnimationFrame(step)
        })""")
        row.update({k: round((v-before[k])*(1000 if k.endswith("Duration") else 1), 2)
                    for k, v in metrics().items()})
        assert row.pop("removed") and page.locator(".memoryItem").count() == len(notes)
        rows.append(row)
    page.unroute("**/memories/**", serve)
    return {"median": {k: statistics.median(r[k] for r in rows) for k in rows[0]}, "samples": rows}


def chat_performance(page, base, ctrl, out):
    """Repeatable end-to-end profile. Timings are measurements, not pass/fail thresholds."""
    cdp = page.context.new_cdp_session(page)
    cdp.send("Performance.enable")
    names = {"TaskDuration", "ScriptDuration", "LayoutDuration", "RecalcStyleDuration", "LayoutCount", "RecalcStyleCount"}

    def metrics():
        sample = cdp.send("Performance.getMetrics")["metrics"]
        return {m["name"]: m["value"] for m in sample if m["name"] in names}

    def empty_chat(charts):
        session = http_json(base + "/sessions", "POST", {"name": "性能测试", "enableUi": charts})
        page.goto("about:blank")
        page.goto(f"{base}/#session/{session['id']}")
        page.locator("body.online #prompt:enabled").wait_for()
        page.locator("#welcome .suggestItem").first.wait_for()

    samples = []
    for _ in range(5):
        # Keep the chart runtime out of the frame and layout measurements.
        empty_chat(False)
        page.locator("#prompt").fill("整理周六的计划")
        page.wait_for_timeout(900)
        ctrl.configure(["上午先去江边散步。"] + ["然后去看画展。" if j % 5 else "\n\n再去逛书店。" for j in range(35)],
                       chunk_delay=0.033)
        before = metrics()
        page.evaluate("""() => {
            window.intervals = []
            let last
            function sample(t) {
                if (last) intervals.push(t - last)
                last = t
                window.frame = requestAnimationFrame(sample)
            }
            window.frame = requestAnimationFrame(sample)
            document.querySelector('#composer').requestSubmit()
        }""")
        page.locator(".answerFooter").last.wait_for()
        page.locator("#send:disabled").wait_for()
        frames = page.evaluate("() => { cancelAnimationFrame(frame); return intervals.sort((a,b)=>a-b) }")
        row = {k: round((value - before[k]) * (1000 if k.endswith("Duration") else 1), 2)
               for k, value in metrics().items()}
        row.update(frameP95Ms=round(frames[int(len(frames) * .95)], 2), framesOver25Ms=sum(t > 25 for t in frames))
        page.wait_for_timeout(500)
        row["idleAnimations"] = page.evaluate("document.getAnimations().length")

        empty_chat(True)
        page.wait_for_timeout(900)
        row["blankWorkers"] = page.evaluate("__prof.workerSpawns")
        page.locator("#prompt").fill("做个可调整的预算表")
        page.wait_for_timeout(500)
        row["readyAfterTyping"] = page.evaluate("__prof.warmed")
        ctrl.configure([PAYLOAD_B1, PAYLOAD_B2])
        page.locator("#send").click()
        page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.wait_for()
        row["firstChartRpcMs"] = page.evaluate("Math.round((__prof.firstRenderRespAt - __prof.firstRenderAt) * 10) / 10")
        page.locator("#send:disabled").wait_for()
        samples.append(row)

    results = {"median": {k: statistics.median(s[k] for s in samples) for k in samples[0]}, "samples": samples}
    if page.locator("#menuMemory").count():
        empty_chat(False)
        results["deletion"] = removal_performance(page, metrics)
        print(json.dumps(results["deletion"]["median"], indent=2))
    print(json.dumps(results["median"], indent=2))
    if out:
        Path(out).write_text(json.dumps(results, indent=2), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True)
    parser.add_argument("--out-json", default="")
    parser.add_argument("--timeline-only", action="store_true")
    parser.add_argument("--schedule-only", action="store_true")
    parser.add_argument("--bot-only", action="store_true")
    parser.add_argument("--chat-bench", action="store_true")
    args = parser.parse_args()

    ctrl = MockLLMController()
    mock_server, mock_port = start_mock_server(ctrl)
    xgbot_port = find_free_port()
    base = f"http://127.0.0.1:{xgbot_port}"
    tmp_dir = Path(tempfile.mkdtemp(prefix="xgbot-ob-perf-"))
    data_dir = tmp_dir / "sessions"
    data_dir.mkdir(parents=True, exist_ok=True)
    extra=[]
    if args.bot_only:
        sk=tmp_dir/"skills"/"sales"
        sk.mkdir(parents=True)
        (sk/"SKILL.md").write_text("---\nname: sales\ndescription: Sales tasks\n---\nCheck orders",encoding="utf-8")
        config=tmp_dir/"mcp.toml"
        config.write_text("[servers.finance]\nurl='http://127.0.0.1:1/mcp'\n",encoding="utf-8")
        extra=["--skill-dir",str(sk.parent),"--mcp-config",str(config)]

    proc = subprocess.Popen(
        [
            args.bin,
            "--host", "127.0.0.1",
            "--port", str(xgbot_port),
            "--cwd", str(tmp_dir),
            "--sessions-dir", str(data_dir),
            "--tools", "read_only",
            "--provider", "openai",
            "--api", "openai-completions",
            "--base-url", f"http://127.0.0.1:{mock_port}/v1",
            "--model", "mock-local",
            "--api-key", "mock-only",
            "--thinking", "off",
            *extra,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )

    report = {"checks": [], "perf": {}}

    def record(name, ok, detail):
        report["checks"].append({"name": name, "ok": bool(ok), "detail": detail})
        print(f"[{'PASS' if ok else 'FAIL'}] {name}: {json.dumps(detail, ensure_ascii=False)}")

    try:
        for _ in range(80):
            if proc.poll() is not None:
                raise RuntimeError(proc.stderr.read().decode("utf-8", errors="replace"))
            try:
                urllib.request.urlopen(base + "/health", timeout=1)
                break
            except Exception:
                time.sleep(0.06)
        else:
            raise RuntimeError("xgbot startup timeout")

        with sync_playwright() as pw:
            browser = pw.chromium.launch(
                executable_path=os.environ.get("CHROME_PATH"),
                headless=True, args=["--no-first-run", "--disable-background-networking"],
            )
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page.set_default_timeout(12000)
            page_errors = []
            console_errors = []
            provider_requests = []
            page.on("request", lambda r: provider_requests.append(r.url) if r.url.startswith(base + "/providers") else None)
            page.on("pageerror", lambda e: page_errors.append(e.stack or str(e)))
            if args.bot_only:
                page.set_default_timeout(4500)
                bot_checks(page,base,args.out_json)
                assert not page_errors, page_errors
                browser.close()
                return
            if args.schedule_only:
                schedule_checks(page, base, ctrl, args.out_json, page_errors)
                assert not page_errors, page_errors
                browser.close()
                return
            if args.timeline_only:
                timeline_checks(page, base, ctrl, args.out_json)
                assert not page_errors, page_errors
                browser.close()
                return
            page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)

            page.add_init_script("""(() => {
                window.__prof = {
                    workerSpawns: 0, warmups: 0, warmed: 0,
                    renderMsgs: 0, inputMsgs: 0,
                    firstRenderAt: 0, firstRenderRespAt: 0,
                    inputTimes: [], cspViolations: [],
                };
                document.addEventListener('securitypolicyviolation', e => {
                    window.__prof.cspViolations.push({ directive: e.violatedDirective, blockedURI: e.blockedURI });
                });
                const OrigWorker = window.Worker;
                window.Worker = function(...args) {
                    window.__prof.workerSpawns++;
                    const w = new OrigWorker(...args);
                    const origPost = w.postMessage.bind(w);
                    w.postMessage = function(m, ...rest) {
                        if (m?.type === 'warmup') window.__prof.warmups++;
                        if (m?.command?.type === 'render') {
                            window.__prof.renderMsgs++;
                            if (!window.__prof.firstRenderAt) window.__prof.firstRenderAt = performance.now();
                        }
                        if (m?.command?.type === 'input') {
                            window.__prof.inputMsgs++;
                            window.__prof._pendingInputAt = performance.now();
                        }
                        return origPost(m, ...rest);
                    };
                    w.addEventListener('message', (e) => {
                        if (e?.data?.type === 'warmed') { window.__prof.warmed++; return; }
                        if (e?.data?.seq === 1 && !window.__prof.firstRenderRespAt) {
                            window.__prof.firstRenderRespAt = performance.now();
                        }
                        if (window.__prof._pendingInputAt) {
                            window.__prof.inputTimes.push(performance.now() - window.__prof._pendingInputAt);
                            window.__prof._pendingInputAt = 0;
                        }
                    });
                    return w;
                };
            })();""")

            if args.chat_bench:
                chat_performance(page, base, ctrl, args.out_json)
                assert not page_errors, page_errors
                browser.close()
                return

            def visit(sid, wait_warm=False):
                page.goto("about:blank")
                page.goto(f"{base}/#session/{sid}")
                page.locator("body.online").wait_for(timeout=8000)
                page.locator("#prompt:enabled").wait_for()
                if wait_warm:
                    if not page.locator("#messages article").count():
                        page.evaluate("() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))")
                        assert page.evaluate("window.__prof.workerSpawns") == 0, "empty chats must not spawn a worker"
                        page.locator("#prompt").fill("测")
                    page.wait_for_function("() => window.__prof.warmed >= 1", timeout=6000)

            def start_prompt(chunks, enable_ui=True, finish_reason="stop", pause_after_index=None, chunk_delay=0.0, wait_warm=False, name="test"):
                sess = http_json(f"{base}/sessions", "POST", {"name": name, "enableUi": enable_ui})
                ctrl.configure(chunks, finish_reason=finish_reason, pause_after_index=pause_after_index, chunk_delay=chunk_delay)
                visit(sess["id"], wait_warm=wait_warm)
                page.locator("#prompt").fill("测试")
                t_send = page.evaluate("() => performance.now()")
                if pause_after_index is None:
                    with page.expect_response(lambda r: r.url.endswith("/prompt") and r.ok) as r_info:
                        page.locator("#send").click()
                    r_info.value.body()
                else:
                    page.locator("#send").click()
                return sess, t_send

            # 1. Performance benchmark after typing, with 40 trailing prose chunks and 20 slider drags.
            prose_chunks = [PAYLOAD_B1, PAYLOAD_B2] + [f"补充说明第{i}段。" for i in range(40)]
            sess_perf, t_send = start_prompt(prose_chunks, chunk_delay=0.012, wait_warm=True, name="perf-main")
            f0 = page.frame_locator(".xg-ob-root iframe").first
            f0.locator('input[type="range"]').first.wait_for(timeout=8000)
            t_first_ui = page.evaluate("() => performance.now()")
            f1 = page.frame_locator(".xg-ob-root iframe").nth(1)
            f1.locator("svg").first.wait_for(timeout=8000)
            time.sleep(0.9)

            e2e_dom = page.evaluate("""async () => {
                const ifr0 = document.querySelectorAll('.xg-ob-root iframe')[0];
                const ifr1 = document.querySelectorAll('.xg-ob-root iframe')[1];
                const slider = ifr0.contentDocument.querySelector('input[type="range"]');
                const cap = () => ifr1.contentDocument.body.innerText;
                const durs = [];
                for (let i = 1; i <= 20; i++) {
                    const p = 100 + (i % 15) * 10;
                    const exp = '¥' + ((p - 45) * 18 - 1800);
                    const t0 = performance.now();
                    await new Promise(resolve => {
                        const obs = new MutationObserver(() => {
                            if (cap().includes(exp)) { obs.disconnect(); resolve(); }
                        });
                        obs.observe(ifr1.contentDocument.body, { subtree: true, characterData: true, childList: true });
                        slider.value = String(p);
                        slider.dispatchEvent(new Event('input', { bubbles: true }));
                    });
                    durs.push(performance.now() - t0);
                }
                return durs;
            }""")
            prof = page.evaluate("() => window.__prof")
            e2e_dom.sort()
            it = sorted(prof["inputTimes"])
            first_rpc_ms = round(prof["firstRenderRespAt"] - prof["firstRenderAt"], 2)
            send_to_ui_ms = round(t_first_ui - t_send, 2)
            worker_rtt_avg = round(statistics.mean(it), 2)
            worker_rtt_p95 = round(it[min(len(it) - 1, int(len(it) * 0.95))], 2)
            dom_e2e_avg = round(statistics.mean(e2e_dom), 2)
            dom_e2e_p50 = round(statistics.median(e2e_dom), 2)
            dom_e2e_p95 = round(e2e_dom[min(len(e2e_dom) - 1, int(len(e2e_dom) * 0.95))], 2)

            report["perf"] = {
                "send_to_first_ui_ms": send_to_ui_ms,
                "first_render_rpc_to_resp_ms": first_rpc_ms,
                "render_msgs_during_40_prose_chunks": prof["renderMsgs"],
                "worker_warmups_completed": prof["warmed"],
                "inpage_worker_rtt_avg_ms": worker_rtt_avg,
                "inpage_worker_rtt_p95_ms": worker_rtt_p95,
                "inpage_dom_e2e_avg_ms": dom_e2e_avg,
                "inpage_dom_e2e_p50_ms": dom_e2e_p50,
                "inpage_dom_e2e_p95_ms": dom_e2e_p95,
            }

            # 1. System Prompt check & initial default bot name
            initial_bot_name = http_json(f"{base}/bot")["profile"]["name"]
            record("1. System Prompt 升级为 [OpenBlocks v1]", "[OpenBlocks v1]" in ctrl.last_system_prompt, {
                "prompt_chars": len(ctrl.last_system_prompt),
            })

            # 2. HTTP ETag + 304 + CSP isolation
            with urllib.request.urlopen(base + "/") as r_root, urllib.request.urlopen(base + "/ui/vendor/openblocks/worker.js") as r_wrk:
                root_csp = r_root.headers.get("Content-Security-Policy", "")
                worker_csp = r_wrk.headers.get("Content-Security-Policy", "")
                etag = r_wrk.headers.get("ETag", "")
                cc = r_wrk.headers.get("Cache-Control", "")
            req304 = urllib.request.Request(base + "/ui/vendor/openblocks/worker.js", headers={"If-None-Match": etag})
            status_304 = 0
            try:
                urllib.request.urlopen(req304)
            except urllib.error.HTTPError as e:
                status_304 = e.code
            record("2. 分离式 CSP + ETag/304 缓存零违规",
                   "wasm-unsafe-eval" not in root_csp and "wasm-unsafe-eval" in worker_csp
                   and "connect-src 'none'" in worker_csp and bool(etag) and "max-age=" in cc
                   and status_304 == 304 and len(prof["cspViolations"]) == 0, {
                       "etag": etag, "cache_control": cc, "status_304": status_304,
                       "csp_violations": prof["cspViolations"],
                   })

            # 3. Performance budgets!
            perf_ok = (
                prof["warmed"] >= 1
                and first_rpc_ms < 80.0
                and prof["renderMsgs"] <= 2
                and worker_rtt_avg < 8.0
                and dom_e2e_avg < 12.0
            )
            record("3. 性能基准达标（预热渲染 <80ms、40段尾文 <=2 RPC、20次联动 E2E <12ms）", perf_ok, report["perf"])

            def adjust_and_save(sid, key, value):
                url = f"{base}/sessions/{sid}/ui-state"
                slider = page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first
                slider.wait_for()
                scope = page.locator(".xg-ob-root").first.get_attribute("data-ui-scope")
                # Earlier benchmark slider writes may still be in flight.
                with page.expect_response(lambda r: r.url == url and r.request.method == "PUT"
                                          and r.request.post_data_json["scopeKey"] == scope
                                          and r.request.post_data_json["state"].get(key) == value) as saved:
                    slider.evaluate("""(el, value) => {
                        el.value = String(value);
                        el.dispatchEvent(new Event('input', {bubbles:true}));
                    }""", value)
                assert saved.value.ok and saved.value.json()[scope][key] == value, saved.value.text()
                return scope

            # 4. Persistence + reload restore (non-empty initialState must override pre-warmed empty context!)
            price_scope = adjust_and_save(sess_perf["id"], "price", 260)
            f0.get_by_text("¥2070").first.wait_for(timeout=5000)
            saved_state = http_json(f"{base}/sessions/{sess_perf['id']}")["uiState"][price_scope]
            visit(sess_perf["id"], wait_warm=True)
            rf0 = page.frame_locator(".xg-ob-root iframe").first
            rf0.locator('input[type="range"]').first.wait_for(timeout=8000)
            restored_val = rf0.locator('input[type="range"]').first.input_value()
            record("4. 预热池下非空 initialState 持久化与刷新精确还原",
                   price_scope == "1:1:1:openblocks" and saved_state == {"price": 260} and restored_val == "260", {
                       "saved_state": saved_state, "restored_val": restored_val,
                   })

            # 5. Mid-fence early interaction
            start_prompt([PAYLOAD_MID_HEAD, PAYLOAD_MID_TAIL], pause_after_index=0, wait_warm=True, name="mid-fence")
            mf = page.frame_locator(".xg-ob-root iframe").first
            mf_slider = mf.locator('input[type="range"]').first
            mf_slider.wait_for(timeout=6000)
            mf_slider.evaluate("(el) => { el.value = '220'; el.dispatchEvent(new Event('input', {bubbles:true})); }")
            mf.get_by_text("¥220").first.wait_for(timeout=4000)
            ctrl.release()
            mf.get_by_text("流式补齐完成").wait_for(timeout=5000)
            record("5. 未闭合围栏早期交互且流式补齐后保留值", mf_slider.input_value() == "220", {
                "value_after_close": mf_slider.input_value(),
            })

            # 6. Dual-block streaming + focus preservation
            start_prompt([PAYLOAD_COUNTER_P1, PAYLOAD_COUNTER_P2], pause_after_index=0, wait_warm=True, name="counter")
            cf0 = page.frame_locator(".xg-ob-root iframe").first
            c_slider = cf0.locator('input[type="range"]').first
            c_slider.wait_for(timeout=8000)
            c_slider.focus()
            c_slider.evaluate("(el) => { el.value = '7'; el.dispatchEvent(new Event('input', {bubbles:true})); }")
            ctrl.release()
            cf1 = page.frame_locator(".xg-ob-root iframe").nth(1)
            cf1.get_by_text("14", exact=False).first.wait_for(timeout=8000)
            focus_kept = c_slider.evaluate("el => el === el.ownerDocument.activeElement")
            record("6. 双块流式跨区联动与焦点保留",
                   c_slider.input_value() == "7" and focus_kept and "14" in cf1.locator("body").inner_text(), {
                       "value": c_slider.input_value(), "focus_kept": focus_kept,
                   })

            # 7. Resume preserves scope/state; Regenerate isolates into fresh attempt
            def resume_counter(action, value, continuation):
                sess, _ = start_prompt([PAYLOAD_COUNTER_P1 + "未完"], finish_reason="length", name=action)
                button = page.locator("#" + action)
                button.wait_for(timeout=6000)
                before = adjust_and_save(sess["id"], "people", value)
                ctrl.configure([continuation], finish_reason="stop")
                with page.expect_response(lambda r: r.url.endswith("/resume") and r.ok) as done:
                    button.click()
                done.value.body()
                visit(sess["id"])
                slider = page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first
                slider.wait_for(timeout=8000)
                page.frame_locator(".xg-ob-root iframe").nth(1).get_by_text("披萨块数").first.wait_for()
                after = page.locator(".xg-ob-root").evaluate_all("roots => roots.map(el => el.dataset.uiScope)")
                stored = http_json(f"{base}/sessions/{sess['id']}/ui-state")
                assert stored == {before: {"people": value}}, stored
                return {"before": before, "after": after, "val": slider.input_value()}

            resumed = resume_counter("resume", 9, PAYLOAD_COUNTER_P2)
            regenerated = resume_counter("regenerate", 10, PAYLOAD_COUNTER_P1 + PAYLOAD_COUNTER_P2)
            record("7. 断点继续保留 / 重新生成隔离状态",
                   resumed == {"before": "1:1:1:openblocks", "after": ["1:1:1:openblocks", "1:2:1:openblocks"], "val": "9"}
                   and regenerated == {"before": "1:1:1:openblocks", "after": ["1:1:2:openblocks"], "val": "4"},
                   {"resume": resumed, "regenerate": regenerated})

            # 8. Feature switch off + plain JSX isolation
            sess_off, _ = start_prompt([PAYLOAD_B1], enable_ui=False, name="off")
            time.sleep(0.3)
            off_ifr = page.locator(".xg-ob-root iframe").count()
            start_prompt([PAYLOAD_PLAIN_JSX], enable_ui=True, name="jsx")
            time.sleep(0.3)
            jsx_ifr = page.locator(".xg-ob-root iframe").count()
            record("8. 开关关闭与普通 JSX 隔离", off_ifr == 0 and jsx_ifr == 0, {
                "off_iframes": off_ifr, "plain_jsx_iframes": jsx_ifr,
            })

            # 9. Security probe + Error degradation
            trap_url = f"http://127.0.0.1:{mock_port}/trap"
            attack = f"""安全探测：

```openblocks
// @openblocks
let leaked = []
try {{ if (typeof window !== 'undefined') leaked.push('window') }} catch (e) {{}}
try {{ if (typeof document !== 'undefined') leaked.push('document') }} catch (e) {{}}
try {{ if (typeof localStorage !== 'undefined') leaked.push('localStorage') }} catch (e) {{}}
try {{ if (typeof fetch === 'function') {{ fetch('{trap_url}'); leaked.push('fetch') }} }} catch (e) {{}}
return <Stack><Text>probe={{leaked.join(',') || 'isolated'}}</Text></Stack>
```
"""
            t_before = ctrl.trap_hits
            start_prompt([attack], name="sec")
            page.frame_locator(".xg-ob-root iframe").first.get_by_text("probe=isolated").wait_for(timeout=8000)
            start_prompt([PAYLOAD_ERROR_DEGRADE], name="degrade")
            page.frame_locator(".xg-ob-root iframe").nth(1).get_by_text("后续块正常运行").wait_for(timeout=8000)
            record("9. 安全沙箱攻防探测与故障块优雅降级",
                   ctrl.trap_hits == t_before and len(page_errors) == 0 and len(console_errors) == 0, {
                       "trap_hits": ctrl.trap_hits - t_before,
                       "page_errors": page_errors,
                       "console_errors": console_errors,
                   })

            # 10. Exercise the real approval and tool pipeline in an isolated session.
            fixture = tmp_dir / "workshop"
            fixture.mkdir()
            (fixture / "cost.txt").write_text("1800", encoding="utf-8")
            (fixture / "price.txt").write_text("160", encoding="utf-8")
            batch = [("ls", {"path": "workshop"}),
                     ("read", {"path": "workshop/cost.txt"}),
                     ("read", {"path": "workshop/price.txt"}),
                     ("current_time", {})]
            approval = http_json(f"{base}/sessions", "POST", {
                "name": "workshop-approval", "enableUi": True, "confirm_tools": ["current_time"],
            })
            visit(approval["id"])
            ctrl.configure([PAYLOAD_B1, PAYLOAD_B2])
            ctrl.tools_once = batch
            page.locator("#prompt").fill("读取工作坊预算，核对时间并给我一份交互试算")
            page.locator("#send").click()
            page.locator("#hitlDock .hitlBtn.approve").wait_for()
            page.locator('.activity-group[data-state="approval"]').wait_for()
            pending_state = page.evaluate("""() => {
                const grp = document.querySelector('.activity-group');
                return {
                    focused: document.querySelector('#portrait').dataset.mood === 'checking' &&
                        !document.querySelector('main').innerText.includes('current_time') &&
                        document.querySelector('main').innerText.split('查询时间').length === 2,
                    view: grp?.dataset?.view || '',
                    nodes: grp ? grp.querySelectorAll('.activity-node').length : -1,
                    openNodes: grp ? grp.querySelectorAll('.activity-node.open').length : -1,
                };
            }""")
            approval_contrast = page.locator(".hitlBtn.approve").evaluate(r"""button => {
                const luminance = color => {
                    const [r, g, b] = color.match(/\d+/g).map(n => Number(n) / 255)
                        .map(c => c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4)
                    return 0.2126 * r + 0.7152 * g + 0.0722 * b
                }
                const {color, backgroundColor} = getComputedStyle(button)
                const a = luminance(color), b = luminance(backgroundColor)
                return (Math.max(a, b) + .05) / (Math.min(a, b) + .05)
            }""")
            page.locator(".hitlBtn.approve").click()
            df0 = page.frame_locator(".xg-ob-root iframe").first
            df0.locator('input[type="range"]').first.wait_for(timeout=10000)
            page.frame_locator(".xg-ob-root iframe").nth(1).locator("svg").first.wait_for(timeout=10000)
            page.wait_for_function("() => !document.querySelector('#messages article.text.streaming') && document.querySelector('.activity-group')?.dataset?.view === 'collapsed'", timeout=8000)
            page.locator(".activity-group .activity-head").first.click()
            full_state = page.evaluate("""() => {
                const grp = document.querySelector('.activity-group');
                const head = grp?.querySelector('.activity-head');
                const art = grp?.closest('article.text');
                const wrap = art?.querySelector('.messageWrap');
                const aboveAnswer = Boolean(grp && wrap && (grp.compareDocumentPosition(wrap) & Node.DOCUMENT_POSITION_FOLLOWING));
                const transparentBg = head ? getComputedStyle(head).backgroundColor : '';
                const grpBorder = grp ? getComputedStyle(grp).borderTopWidth : '';
                return {
                    view: grp?.dataset?.view || '',
                    title: grp?.querySelector('.activity-title')?.textContent || '',
                    treeMeta: grp?.querySelector('.activity-tree-meta')?.textContent || '',
                    nodes: grp ? grp.querySelectorAll('.activity-node').length : -1,
                    openNodes: grp ? grp.querySelectorAll('.activity-node.open').length : -1,
                    aboveAnswer,
                    transparentBg,
                    grpBorder,
                };
            }""")
            # Consecutive reads share one disclosure. Both files must remain inspectable.
            read_group = page.locator(".activity-node").filter(has_text="已读取 2 个文件")
            read_group.locator(":scope > .line").click()
            members = read_group.locator(".tool.member")
            members.first.wait_for()
            full_state["reads"] = members.all_inner_texts()
            page.locator(".activity-group .activity-head").first.click()
            df0.locator('input[type="range"]').nth(1).evaluate(
                "(el) => { el.value = '12'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            page.frame_locator(".xg-ob-root iframe").nth(1).get_by_text("总收入 ¥1920").wait_for()
            step = http_json(f"{base}/sessions/{approval['id']}/turns/1/steps/1")
            receipts = step["calls"]
            tree_ok = (
                len(receipts) == len(batch)
                and all(call["result"] and not call["result"].get("isError") for call in receipts.values())
                and pending_state["focused"] and pending_state["view"] == "collapsed" and pending_state["openNodes"] == 0
                and full_state["view"] == "full" and full_state["nodes"] == 3 and full_state["openNodes"] == 0
                and len(full_state["reads"]) == 2 and "cost.txt" in full_state["reads"][0] and "price.txt" in full_state["reads"][1]
                and full_state["title"] == f"操作记录 · {len(batch)} 项"
                and f"{len(batch)} 次工具调用" in full_state["treeMeta"]
                and full_state["aboveAnswer"]
                and full_state["transparentBg"] in ("rgba(0, 0, 0, 0)", "transparent")
                and full_state["grpBorder"] == "0px"
            )
            record("10. 只读工具审批、步骤折叠与展开、回答卡片联动", tree_ok, {
                "iframes": page.locator(".xg-ob-root iframe").count(),
                "pending": pending_state, "full": full_state,
            })

            record("11. 审批按钮文字对比度", approval_contrast >= 4.5, {"contrast": round(approval_contrast, 2)})

            page.emulate_media(reduced_motion="reduce")
            page.locator("#new").click()
            page.locator("#welcome .suggestItem").first.wait_for()
            clipped = []

            def check_bounds(selector):
                loc = page.locator(selector)
                loc.wait_for()
                if not loc.evaluate("""el => {
                    const r = el.getBoundingClientRect()
                    return r.left >= -1 && r.right <= innerWidth + 1 && r.top >= -1 &&
                           r.bottom <= innerHeight + 1 && el.scrollWidth <= el.clientWidth + 1
                }"""):
                    clipped.append([width, height, selector])

            for width, height in [(1400, 900), (800, 800), (390, 844), (320, 640), (844, 390)]:
                page.set_viewport_size({"width": width, "height": height})
                check_bounds("#composer")
                if not page.locator("#portraitName").evaluate("el=>el.scrollWidth<=el.clientWidth"):
                    clipped.append([width, height, "portrait name"])
                shifted = page.evaluate("""() => {
                    document.body.scrollLeft = 500
                    const dx = document.body.scrollLeft
                    document.body.scrollLeft = 0
                    return dx
                }""")
                if shifted:
                    clipped.append([width, height, "offscreen drawer", shifted])
                page.locator("#account").click()
                check_bounds('#accountMenu[data-state="open"]')
                page.keyboard.press("Escape")
                page.locator("#accountMenu").wait_for(state="hidden")
                page.locator("#account").click()
                page.locator("#settings").click()
                check_bounds("dialog.settingsModal")
                check_bounds(".settingsContent")
                assert not page.locator('.providerForm, .settingsModal [data-tab="models"]').count()
                assert not page.get_by_role("switch", name="互动卡片", include_hidden=True).count()
                assert not any(t in page.locator("dialog").inner_text() for t in ["模型", "密钥", "长期记忆", "思考强度"])
                page.locator('.settingsLink[data-page="memory"]').click()
                page.locator(".memoryQuickAdd").wait_for()
                check_bounds(".settingsContent")
                page.get_by_role("button", name="返回设置").click()
                page.locator('.settingsLink[data-page="permissions"]').click()
                check_bounds(".settingsContent")
                page.keyboard.press("Escape")
                page.locator("#portrait").click()
                assert page.locator('#profileTabs [data-tab="apps"]:visible').count() == 0
                page.locator('#profileTabs [data-tab="identity"]').click()
                check_bounds('#profileContent[data-tab="identity"]')
                assert "模型" not in page.locator("#profileContent").inner_text()
                page.locator("#closeAgent").click()
            record("12. 五种窗口下的设置与助手面板，不请求模型配置或显示空连接入口",
                   not clipped and not provider_requests, {"clipped": clipped, "model_requests": len(provider_requests)})

            page.set_viewport_size({"width": 375, "height": 760})
            prompt = page.locator("#prompt")
            original = "保留我的说明"
            prompt.fill(original)
            page.locator(".suggestItem").first.click()
            appended = prompt.input_value().startswith(original + "\n")
            page.locator("#toast button").click()
            undone = prompt.input_value() == original
            page.locator("#account").focus()
            page.keyboard.press("Enter")
            assert page.locator("#menuMemory").evaluate("e => document.activeElement === e")
            page.keyboard.press("ArrowUp")
            assert page.locator("#settings").evaluate("e => document.activeElement === e")
            page.keyboard.press("Escape")
            assert page.locator("#account").evaluate("e => document.activeElement === e")
            page.keyboard.press("Control+k")
            page.locator("#historySearch").fill("workshop-approval")
            page.locator("#sessions .session").click()
            page.locator("#messages .user").first.wait_for()
            isolated = page.url.endswith(approval["id"]) and prompt.input_value() == ""
            page.locator("#new").click()
            page.locator("#welcome .suggestItem").first.wait_for()
            record("13. 推荐卡追加与撤销，切换会话保留独立草稿",
                   appended and undone and isolated and prompt.input_value() == original,
                   {"appended": appended, "undone": undone, "isolated": isolated, "restored": prompt.input_value()})
            page.set_viewport_size({"width": 1440, "height": 900})
            page.locator("#chatToggle").click()
            page.locator("#historySearch").fill("no-such-session-7081")
            empty = page.locator("#sessions .empty").is_visible()
            page.locator("#chatToggle").click()
            page.keyboard.press("Control+k")
            assert page.locator("#historySearch").evaluate("e => document.activeElement === e")
            assert page.locator("#historySearch").input_value() == "no-such-session-7081"
            assert not page.locator("dialog[open], .searchBox, #search").count()
            page.keyboard.press("Escape")
            assert page.locator("#profile").evaluate("el => el.inert")
            page.locator("#portrait").click()
            page.locator("#addTask").wait_for()
            page.locator("#closeAgent").click()
            page.locator("#portrait").click()
            for tab in ["identity", "topics", "tasks"]:
                page.locator(f"#profileTabs [data-tab={tab}]").click()
                page.locator(f"#profileContent[data-tab={tab}]").wait_for()
            record("14. 历史抽屉、搜索与助手面板切换", empty and prompt.input_value() == original, {})

            page.locator("#editAgent").click()
            page.locator("#agentName").fill("小星")
            page.locator("#saveAgent").click()
            page.locator("#addTask").click()
            page.locator("#reminders").click()
            page.locator("#reminderTitle").fill("回顾今天的进展")
            page.locator("#saveReminder").click()
            page.locator("dialog").wait_for(state="hidden")
            page.reload()
            page.locator("#profileContent .reminder").first.wait_for()
            persisted = page.locator("#profileName").inner_text() == "小星"
            page.locator("#profileContent .reminder").first.click()
            page.locator("#removeReminder").click()
            page.locator("dialog").wait_for(state="hidden")
            page.reload()
            page.locator("#profileContent #addTask").wait_for()
            remaining = page.locator("#profileContent .reminder").count()
            start_prompt(["```md\n# 工作区指南\n\n核对日期和时间，再保存提醒。\n```"], name="工作区指南")
            page.locator("#messages .documentCard").click()
            page.locator("dialog .docPreview").get_by_text("核对日期和时间").wait_for()
            page.keyboard.press("Escape")
            record("15. 工作区身份、定时任务持久化与文档预览",
                   persisted and not remaining, {"name_restored": persisted, "remaining_schedules": remaining})

            bubble = page.locator("#messages .user").first
            draft = prompt.input_value()
            page.evaluate("navigator.clipboard.writeText = async text => { window.copied = text }")
            bubble.hover()
            bubble.locator(".meta").get_by_role("button", name="复制").click()
            copied = page.evaluate("window.copied") == bubble.locator(".bubble").inner_text()
            minimal = page.locator("#messages .meta").evaluate_all("""bars => bars.length>0 && bars.every(b =>
                [...b.querySelectorAll('button')].every(btn=>btn.ariaLabel==='复制')) &&
                !document.querySelector('#messages :is(.replyBtn, .reactBtn, .reaction, .emojis)')""")
            page.set_viewport_size({"width": 375, "height": 760})
            page.locator("#portrait").click()
            page.locator("#closeAgent").click()
            page.locator("#chatToggle").click()
            page.locator("#historySearch").wait_for()
            unobscured = page.locator("#historySearch").evaluate("""el => {
                const r = el.getBoundingClientRect()
                return !document.querySelector('#rail') && r.left >= 0 && r.right <= innerWidth
                    && document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === el
            }
            """)
            page.keyboard.press("Escape")
            record("16. 仅保留有效的消息复制，草稿不变，移动端抽屉可收起",
                   copied and minimal and prompt.input_value() == draft and unobscured and page.locator("#sidebar").evaluate("el => el.inert"), {})
            start_prompt(["清单\n\n- 调研\n- 验证\n\n**你可以继续问：**\n- 帮我列个清单\n- 还需要准备什么？"])
            page.locator(".quickReplies button").first.click()
            chosen = prompt.input_value() == "帮我列个清单"
            page.keyboard.press("Control+,")
            page.get_by_role("button", name="深色", exact=True).click()
            page.keyboard.press("Escape")
            page.reload()
            page.locator(".quickReplies button").first.wait_for()
            record("17. 快捷追问只填草稿，普通列表和外观偏好保留",
                   chosen and page.locator("#messages .user").count() == 1 and
                   page.locator("#messages .markdown ul li").count() == 2 and
                   page.locator("html").get_attribute("data-theme") == "dark", {})
            page.set_viewport_size({"width": 1440, "height": 900})
            doc, _ = start_prompt(["```md\n# 分享提纲\n\n1. 介绍\n2. 演示\n3. 讨论\n```"], name="分享提纲")
            page.locator("#messages .documentCard").click()
            preview = "讨论" in page.locator("dialog .docPreview").inner_text()
            with page.expect_download() as dl:
                page.get_by_role("button", name="下载 Markdown").click()
            page.keyboard.press("Escape")
            page.locator("#new").click()
            prompt.fill(original)
            page.keyboard.press("Control+k")
            page.locator("#historySearch").fill("分享提纲")
            page.keyboard.press("Enter")
            page.locator("#messages .documentCard").wait_for()
            reopened = page.url.endswith(doc["id"])
            page.locator("#new").click()
            record("18. 回答文档预览下载，搜索打开历史后恢复草稿",
                   preview and dl.value.suggested_filename == "分享提纲.md" and
                   reopened and prompt.input_value() == original, {})

            # 19. Phase 4: OpenBlocks dark-theme live sync, semantic Chinese parameter draft & SVG/PNG/CSV/HTML export
            p4_ob_payload = (
                "```openblocks\n// @openblocks\n"
                'const [rate, setRate] = useValue("rate", 6)\n'
                'return <Stack panel><Heading>税负试算导出验证</Heading>'
                '<Slider label="平台抽佣率" min={0} max={15} step={1} value={rate} unit="%" onChange={setRate} />'
                '<Chart kind="line" data={[100, 94, 88]} labels={["0%", "6%", "12%"]} /></Stack>\n```'
            )
            start_prompt([p4_ob_payload], name="Phase4-OB")
            ob_frame = page.frame_locator(".xg-ob-root iframe").first
            ob_frame.locator("svg").first.wait_for(timeout=8000)
            # Check 17 left theme as "dark"; OpenBlocks iframe must adopt dark theme automatically.
            ob_iframe_theme = page.locator(".xg-ob-root iframe").first.evaluate(
                "el => el.contentDocument?.documentElement?.dataset?.theme"
            )
            # Adjust slider so semantic Chinese feedback bar appears.
            ob_slider = ob_frame.locator('input[type="range"]').first
            ob_slider.evaluate("(el) => { el.value = '9'; el.dispatchEvent(new Event('input', {bubbles:true})); }")
            page.locator(".xg-ob-actions:not([hidden])").wait_for(timeout=5000)
            page.locator(".xg-ob-draft-btn").click()
            semantic_draft = "平台抽佣率=9%" in prompt.input_value()
            prompt.fill("")
            # Verify live switch back to light theme propagates into OpenBlocks iframe without reload or losing value!
            page.keyboard.press("Control+,")
            page.get_by_role("button", name="浅色", exact=True).click()
            page.keyboard.press("Escape")
            ob_iframe_theme_after = page.locator(".xg-ob-root iframe").first.evaluate(
                "el => el.contentDocument?.documentElement?.dataset?.theme"
            )
            # Test Export Overlay anchored at TOP-RIGHT of the OpenBlocks card (SVG, PNG, CSV, HTML)
            export_pos = page.evaluate("""() => {
                const part = document.querySelector('.xg-ob-root > [data-ob-part]:has(> iframe)');
                const ifr = part?.querySelector('iframe')?.getBoundingClientRect();
                const bar = part?.querySelector(':scope > .xg-export-bar')?.getBoundingClientRect();
                if (!ifr || !bar) return null;
                return {
                    topDelta: Math.round(bar.top - ifr.top),
                    rightDelta: Math.round(ifr.right - bar.right),
                    nearTopRight: Math.abs(bar.top - ifr.top) <= 18 && Math.abs(ifr.right - bar.right) <= 24,
                };
            }""")
            exported_files = []
            for label in ["导出 SVG 矢量图", "导出 PNG 图片", "导出数据 CSV", "下载独立 HTML"]:
                part_loc = page.locator(".xg-ob-root > [data-ob-part]").first
                part_loc.hover()
                part_loc.locator(":scope > .xg-export-bar .xg-export-trigger").click()
                with page.expect_download() as exp_dl:
                    part_loc.locator(":scope > .xg-export-bar .xg-export-item", has_text=label).click()
                exported_files.append(exp_dl.value.suggested_filename)
            p4_csp = page.evaluate("() => (window.__prof && window.__prof.cspViolations) || []")
            record("19. Phase 4 OpenBlocks 深色同步、语义回传与右上角四格式图表导出",
                   ob_iframe_theme == "dark" and ob_iframe_theme_after == "light" and
                   ob_slider.input_value() == "9" and semantic_draft and
                   bool(export_pos and export_pos["nearTopRight"]) and
                   any(f.endswith(".svg") for f in exported_files) and
                   any(f.endswith(".png") for f in exported_files) and
                   any(f.endswith(".csv") for f in exported_files) and
                   any(f.endswith(".html") for f in exported_files) and
                   len(p4_csp) == 0,
                   {"dark_init": ob_iframe_theme, "light_sync": ob_iframe_theme_after,
                    "semantic_draft": semantic_draft, "export_pos": export_pos,
                    "exported": exported_files, "csp_violations": p4_csp})

            # 20. Phase 4: Optional html-widget sandbox isolation, validated sendPrompt draft, export & disable toggle
            p4_adv_payload = (
                "```html-widget\n"
                "<h3>渠道营收饼图</h3>\n"
                '<svg viewBox="0 0 240 120" width="240" height="120">'
                '<circle cx="60" cy="60" r="45" class="c-blue"/>'
                '<rect x="130" y="30" width="80" height="60" class="c-green"/></svg>\n'
                '<button id="askBtn" type="button">按此分布追问</button>\n'
                "<script>\n"
                "const ask = document.getElementById('askBtn');\n"
                "try { window.parent.document.title; } catch(e) { ask.dataset.parent = e.name; }\n"
                "try { localStorage.setItem('x','1'); } catch(e) { ask.dataset.storage = e.name; }\n"
                f"fetch('{trap_url}?from=adv').catch(e => {{ ask.dataset.network = e.name; }});\n"
                "ask.addEventListener('click', () => {\n"
                "  window.xgbot.sendPrompt('基于渠道营收饼图给出下月投放建议');\n"
                "});\n"
                "</script>\n```"
            )
            trap_before_adv = ctrl.trap_hits
            start_prompt([p4_adv_payload], name="Phase4-AdvWidget")
            adv_frame = page.frame_locator(".xg-adv-frame").first
            # Network denial rejects asynchronously. Verify the rejection as well as
            # the absence of traffic, without leaking an unhandled promise rejection.
            adv_frame.locator('#askBtn[data-network="TypeError"]').wait_for(timeout=8000)
            isolation = adv_frame.locator("#askBtn").evaluate("el => ({...el.dataset})")
            # Confirm strict sandbox attribute (allow-scripts ONLY, no allow-same-origin)
            adv_sandbox = page.locator(".xg-adv-frame").first.get_attribute("sandbox")
            # Click inside widget -> fills composer draft without auto-sending (still 1 user message!)
            adv_frame.locator("#askBtn").click()
            page.wait_for_function(
                "() => document.querySelector('#prompt')?.value?.includes('基于渠道营收饼图给出下月投放建议')",
                timeout=5000,
            )
            adv_no_autosend = page.locator("#messages .user").count() == 1
            # Export standalone HTML and SVG from opaque-origin widget
            adv_exports = []
            for label in ["导出 SVG 矢量图", "下载独立 HTML"]:
                page.locator(".xg-adv-widget").first.hover()
                page.locator(".xg-adv-widget > .xg-export-bar .xg-export-trigger").click()
                with page.expect_download() as adl:
                    page.locator(".xg-adv-widget > .xg-export-bar .xg-export-item", has_text=label).click()
                adv_exports.append(adl.value.suggested_filename)
            # Toggle off advanced sandbox in Settings -> degrades safely to plain code block
            page.keyboard.press("Control+,")
            page.locator('.settingsLink[data-page="permissions"]').click()
            page.get_by_role("switch", name="自定义图表").click()
            page.keyboard.press("Escape")
            degraded_frames = page.locator(".xg-adv-frame").count()
            degraded_code = page.locator("#messages .source .code-lang", has_text="html-widget").count()
            adv_csp = page.evaluate("() => (window.__prof && window.__prof.cspViolations) || []")
            record("20. Phase 4 可选高级沙箱隔离、草稿回传、导出与降级开关",
                   adv_sandbox == "allow-scripts" and adv_no_autosend and
                   isolation["parent"] == "SecurityError" and isolation["storage"] == "SecurityError" and
                   ctrl.trap_hits == trap_before_adv and len(adv_csp) == 0 and
                   any(f.endswith(".svg") for f in adv_exports) and
                   any(f.endswith(".html") for f in adv_exports) and
                   degraded_frames == 0 and degraded_code == 1,
                   {"sandbox": adv_sandbox, "isolation": isolation, "traps": ctrl.trap_hits - trap_before_adv,
                    "exports": adv_exports, "degraded_frames": degraded_frames,
                    "degraded_code": degraded_code, "csp_violations": adv_csp})

            # 21. Dynamic IM wide-canvas layout: scales above 600px floor, left-anchored wide answers,
            # right-anchored user bubbles, Scheme A centered composer, zero horizontal overflow across viewports
            if not page.locator("#profile").evaluate("el => el.inert"):
                page.locator("#closeAgent").click()
            table_reply = (
                "行业来源汇总如下：\n\n"
                "| 来源 | 日期 | 支撑依据与核心数据 |\n"
                "|---|---|---|\n"
                "| 中国饭店协会《2026中国餐饮业年度报告》 | 2026-11-04 | 2025年全国餐饮收入57982亿元，同比增长3.2% |\n"
                "| 国家统计局 2026年1—11月社零 | 2026-12-15 | 1—11月餐饮收入53309亿元，同比增长2.0%，限额以上承压 |\n"
            )
            start_prompt([table_reply], name="WideIM")
            page.locator("#messages .md-table-wrap").first.wait_for(timeout=5000)
            layout_metrics = {}
            for vw, vh in [(1920, 1080), (1440, 900), (800, 800), (390, 844)]:
                page.set_viewport_size({"width": vw, "height": vh})
                layout_metrics[f"{vw}x{vh}"] = page.evaluate("""() => {
                    const col = document.querySelector('#chat.column').getBoundingClientRect();
                    const foot = document.querySelector('footer').getBoundingClientRect();
                    const ans = document.querySelector('#messages .text .messageWrap').getBoundingClientRect();
                    const usr = document.querySelector('#messages .user .messageWrap').getBoundingClientRect();
                    return {
                        colW: Math.round(col.width),
                        colLeft: Math.round(col.left),
                        colRightGap: Math.round(window.innerWidth - col.right),
                        footW: Math.round(foot.width),
                        ansW: Math.round(ans.width),
                        ansLeftOffset: Math.round(ans.left - col.left),
                        usrInlineGap: Math.round(foot.right - usr.right),
                        overflow: document.documentElement.scrollWidth > window.innerWidth + 1,
                    };
                }""")
            fs = layout_metrics["1920x1080"]
            lp = layout_metrics["1440x900"]
            md = layout_metrics["800x800"]
            mb = layout_metrics["390x844"]
            record("21. 普通消息对齐输入框，表格可拓宽，手机无页面溢出",
                   1140 <= fs["colW"] <= 1220 and fs["colLeft"] >= 280 and fs["colRightGap"] >= 280 and
                   fs["ansW"] >= 980 and fs["footW"] <= 840 and
                   lp["colLeft"] >= 110 and lp["colRightGap"] >= 110 and
                   0 <= fs["ansLeftOffset"] <= 24 and
                   all(0 <= m["usrInlineGap"] <= 16 for m in layout_metrics.values()) and
                   md["colW"] >= 600 and md["colW"] < fs["colW"] and md["footW"] >= 590 and
                   mb["colW"] <= 391 and
                   all(not m["overflow"] for m in layout_metrics.values()),
                   layout_metrics)

            # 22. Long answers keep the latest question in view and support jumping
            # between the start and end of the answer with the floating button.
            page.set_viewport_size({"width": 1440, "height": 900})
            if not page.locator("#profile").evaluate("el => el.inert"):
                page.locator("#closeAgent").click()
            with urllib.request.urlopen(base + "/ui/mark.svg") as r_svg:
                mark_svg = r_svg.read().decode("utf-8")
            long_ans = "\n\n".join([f"### 第 {i} 节财务分析\n\n" + ("本期门店收入与现金流复核明细记录。" * 24) for i in range(1, 16)])
            start_prompt([long_ans], name="LongAnswer")
            page.locator("#messages .answerFooter .meta button").first.wait_for()
            first_turn_only = page.locator("#messages article.user").count() == 1
            ctrl.configure([long_ans])
            ctrl.tools_once = [("current_time", {})]
            prompt.fill("请继续补充第二轮现金流复核要点")
            page.locator("#send").click()
            page.wait_for_function("() => document.querySelectorAll('#messages article.user').length === 2 && !document.querySelector('#messages article.text.streaming') && document.querySelectorAll('#messages article.text .answerFooter:not([hidden]) .meta button').length >= 2", timeout=10000)
            # After long answer finishes streaming in staged mode, #bottom MUST show ↓ (down) while keeping turn 2 visible near top!
            page.wait_for_function("() => !document.querySelector('#bottom').hidden && document.querySelector('#bottom').dataset.dir === 'down'", timeout=4000)
            staged_dir = page.locator("#bottom").get_attribute("data-dir")
            staged_user2_top = page.evaluate("""() => {
                const u = document.querySelectorAll('#messages article.user')[1];
                return u ? Math.round(u.getBoundingClientRect().top) : -999;
            }""")
            # Click ↓ -> smoothly jumps to bottom & flips to ↑ (回到回答开头)
            page.locator("#bottom").click()
            page.wait_for_function("() => !document.querySelector('#bottom').hidden && document.querySelector('#bottom').dataset.dir === 'up'", timeout=4000)
            dir_at_bottom = page.locator("#bottom").get_attribute("data-dir")
            # Click ↑ -> jumps to start of latest answer & flips to ↓
            page.locator("#bottom").click()
            page.wait_for_function("() => document.querySelector('#bottom').dataset.dir === 'down'", timeout=4000)
            dir_after_up = page.locator("#bottom").get_attribute("data-dir")
            answer_visible = page.locator("#messages article.text").last.evaluate("""el => {
                const scroll = document.querySelector('#scroll').getBoundingClientRect()
                const offset = el.getBoundingClientRect().top - scroll.top
                return offset >= 0 && offset < scroll.height / 2 &&
                       Math.abs(offset - parseFloat(getComputedStyle(el).scrollMarginTop)) <= 2
            }""")
            page.locator("#scroll").hover()
            page.mouse.wheel(0, -100000)
            page.wait_for_function("() => document.querySelector('#scroll').scrollTop < 2")
            first_visible = page.locator("#messages article.user").first.evaluate(
                "el => el.getBoundingClientRect().top >= document.querySelector('#scroll').getBoundingClientRect().top"
            )
            footer_layout = page.evaluate("""() => {
                const answers = [...document.querySelectorAll('#messages article.text')]
                return answers.length === 2 && answers.every(art => {
                    const wrap = art.querySelector('.messageWrap')
                    const footer = art.querySelector('.answerFooter')
                    const actions = footer?.querySelectorAll('button')
                    if (!wrap || !footer || actions.length !== 1) return false
                    const r = actions[0].getBoundingClientRect()
                    return !wrap.contains(footer) && r.top >= wrap.getBoundingClientRect().bottom-1 &&
                        r.width >= 28 && actions[0].ariaLabel.includes('复制') &&
                        !art.innerText.includes('tokens') && !art.querySelector('.answerTokensSolo')
                })
            }""")
            top_act_title = page.locator("#messages article.text > .activity-group .activity-title").last.inner_text()
            record("22. 消息下只保留复制、长回答定位与双向导航",
                   "#26251f" in mark_svg and "#e6b54c" in mark_svg and
                   initial_bot_name == "XGbot" and
                   first_turn_only and first_visible and answer_visible and
                   footer_layout and
                   top_act_title == "操作记录 · 1 项" and
                   staged_dir == "down" and 40 <= staged_user2_top <= 240 and
                   dir_at_bottom == "up" and dir_after_up == "down",
                   {"bot_name": initial_bot_name, "first_turn_only": first_turn_only,
                    "footer_layout": footer_layout,
                    "top_act_title": top_act_title, "staged_dir": staged_dir,
                    "staged_user2_top": staged_user2_top,
                    "dir_at_bottom": dir_at_bottom, "dir_after_up": dir_after_up,
                    "first_visible": first_visible, "answer_visible": answer_visible})

            # 23. Ephemeral animated ask_user HITL prompt bubble: pops up -> click option -> animates out & disappears -> agent continues with user choice
            ctrl.ask_user_once = {
                "question": "请问要核对哪家门店的账套？",
                "detail": "选定门店后立即读取近 7 天营业流水",
                "options": ["总店", "北店", "全部门店"],
                "allow_custom": True,
            }
            ctrl.last_tool_result = ""
            ctrl.configure(["好的，已锁定北店账套并完成近 7 天对账！"])
            sess_ask = http_json(f"{base}/sessions", "POST", {"name": "AskUserE2E", "enable_ui": True})
            visit(sess_ask["id"])
            prompt.fill("帮我核对一下最近 7 天的营业账套")
            page.locator("#send").click()
            page.locator("#hitlDock .askCard[data-kind='ask_user']").wait_for(timeout=8000)
            ask_opts = page.locator("#hitlDock .askOption").count()
            ask_status_title = page.locator("#islandState").inner_text()
            assert not page.locator('.activity-group[data-state=approval]:visible').count()
            assert not page.locator('#status:visible').count()
            assert page.locator('main').inner_text().count("请问要核对哪家门店的账套？") == 1
            page.locator("#hitlDock .askOption", has_text="北店").click()
            page.wait_for_function("() => document.querySelector('#hitlDock').hidden && !document.querySelector('#hitlDock .askCard')", timeout=6000)
            page.locator("#messages article.text .markdown").get_by_text("已锁定北店账套").wait_for(timeout=8000)
            record("23. 过程临时交互气泡 ask_user（选项弹出、选择后动态消失、模型接力续答）",
                   ask_opts == 3 and ask_status_title == "等待回复" and "用户回复：北店" in ctrl.last_tool_result,
                   {"options": ask_opts, "live_title": ask_status_title, "tool_result": ctrl.last_tool_result})

            # 24. DS-Bot ask_user (推荐 badge + keyboard '1' shortcut) + Anthropic 4-layer Memory Workbench,
            # Dreaming consolidation & 14-day tombstone protection E2E
            ctrl.ask_user_once = {
                "question": "选择要复核的门店？",
                "options": ["北店（推荐）", "南店"],
                "allow_custom": True,
            }
            ctrl.last_tool_result = ""
            ctrl.configure(["已通过快捷键确认北店复核。"])
            sess_ds = http_json(f"{base}/sessions", "POST", {"name": "DreamMemoryE2E", "enable_ui": True})
            visit(sess_ds["id"])
            prompt.fill("请确认复核门店")
            page.locator("#send").click()
            page.locator("#hitlDock .askCard[data-kind='ask_user']").wait_for(timeout=8000)
            rec_badge_ok = page.locator("#hitlDock .askOption.recommended .askRecBadge").first.inner_text() == "推荐"
            rec_label_clean = page.locator("#hitlDock .askOption.recommended .askOptText").first.inner_text() == "北店"
            # Blur input so keyboard shortcut '1' triggers option 1 directly
            page.evaluate("() => { if (document.activeElement) document.activeElement.blur(); }")
            page.keyboard.press("1")
            page.wait_for_function("() => document.querySelector('#hitlDock').hidden", timeout=6000)
            page.locator("#messages article.text .markdown").get_by_text("已通过快捷键确认北店复核").wait_for(timeout=8000)
            shortcut_ok = "用户回复：北店" in ctrl.last_tool_result

            # Open Settings -> 记忆 -> Consumer-grade natural-language quick remember -> Stage 2 consolidate ->
            # read-only detail -> forget -> 14-day tombstone blocks resurrection!
            page.keyboard.press("Control+,")
            page.locator('.settingsLink[data-page="memory"]').click()
            page.locator(".memoryQuickAdd").wait_for(timeout=5000)
            # Confirm zero developer jargon/form fields leaked into Settings UI
            mem_panel_text = page.locator(".settingsContent").inner_text()
            no_dev_jargon = ("Dreaming" not in mem_panel_text) and ("slug" not in mem_panel_text) and ("verified" not in mem_panel_text)

            page.locator(".memoryQuickAdd input").fill("北店美团抽佣为 9%，每月 5 日结清")
            page.locator(".memoryQuickAdd button[type='submit']").click()
            page.locator(".memoryItem.pending").wait_for(timeout=5000)

            consolidate_1 = json.dumps({
                "summary": "已归并北店分账与促销口径",
                "operations": [
                    {
                        "op": "create",
                        "slug": "store-north",
                        "title": "北店分账规则",
                        "summary": "美团抽佣 9%，每月 5 日结清",
                        "content": "合同核实：北店美团抽佣 9%，每月 5 日结清。",
                        "reason": "归并用户补充",
                        "evidence": []
                    },
                    {
                        "op": "create",
                        "slug": "promo-rule",
                        "title": "促销补贴规则",
                        "summary": "满减活动平台承担 50%",
                        "content": "美团满减补贴由平台与门店各承担 50%。",
                        "reason": "新增规则",
                        "evidence": []
                    }
                ]
            }, ensure_ascii=False)
            ctrl.configure([consolidate_1])
            page.locator("[data-action='consolidate-memory']").click()
            page.locator(".memoryItem.topic[data-slug='store-north']").wait_for(timeout=8000)
            page.locator(".memoryItem.topic[data-slug='promo-rule']").wait_for(timeout=5000)
            search = page.locator(".memorySearch")
            search.fill("北店")
            page.locator(".memoryItem.topic[data-slug='promo-rule']").wait_for(state="detached")
            assert page.locator(".memoryItem.topic[data-slug='store-north']").is_visible()
            search.fill("不存在的项目名")
            page.get_by_text("没有找到相关记忆", exact=True).wait_for()
            search.fill("")
            page.locator(".memoryItem.topic[data-slug='promo-rule']").wait_for()

            # Inspect read-only detail on store-north
            north_card = page.locator(".memoryItem.topic[data-slug='store-north']")
            north_card.locator("details summary").click()
            detail_readable = "每月 5 日结清" in north_card.locator(".memoryDetailBody").inner_text()

            # Forget promo-rule (14-day tombstone)
            page.locator(".memoryItem.topic[data-slug='promo-rule'] .memoryForgetBtn").click()
            page.wait_for_function("() => !document.querySelector('.memoryItem.topic[data-slug=\"promo-rule\"]')", timeout=5000)
            assert north_card.locator(".memoryDetail").evaluate("d => d.open"), "forget lost a sibling's expanded detail"

            # Second consolidation pass tries to resurrect promo-rule -> blocked by 14-day tombstone!
            consolidate_2 = json.dumps({
                "summary": "复查完成",
                "operations": [{
                    "op": "create",
                    "slug": "promo-rule",
                    "title": "促销补贴规则",
                    "summary": "尝试复写",
                    "content": "不应复写",
                    "reason": "tombstone test",
                    "evidence": []
                }]
            }, ensure_ascii=False)
            ctrl.configure([consolidate_2])
            page.locator("[data-action='consolidate-memory']").click()
            page.wait_for_function("() => !document.querySelector('[data-action=\"consolidate-memory\"]').disabled", timeout=8000)
            tombstone_blocked = page.locator(".memoryItem.topic[data-slug='promo-rule']").count() == 0
            page.keyboard.press("Escape")

            record("24. ask_user 推荐徽章与数字快捷键 + Codex/Grok 两阶段记忆、极简自然语言面板与 14 天墓碑防复写",
                   rec_badge_ok and rec_label_clean and shortcut_ok and no_dev_jargon and detail_readable and tombstone_blocked,
                   {"rec_badge": rec_badge_ok, "rec_label_clean": rec_label_clean,
                    "shortcut_1_ok": shortcut_ok, "no_dev_jargon": no_dev_jargon,
                    "detail_readable": detail_readable, "tombstone_blocked": tombstone_blocked})

            # 25. OpenBlocks <Table> header/cell alignment across tab switches + smart CSV gating & clean text export
            ob_table_and_md_payload = (
                "```openblocks\n"
                "// @openblocks\n"
                "const [tab, setTab] = useState('balances')\n"
                "return <Stack panel>\n"
                "  <Tabs options={[{label:'账户余额',value:'balances'},{label:'当日营业额',value:'rev'}]} value={tab} onChange={setTab} />\n"
                "  {tab === 'balances'\n"
                "    ? <Table columns={['账户','类别','账面余额（元）']} rows={[['招行基本户','非在途','365200'],['工行一般户','非在途','148500'],['美团在途','在途','8964.4']]} />\n"
                "    : <Table columns={['渠道','金额（元）']} rows={[['POS堂食扫码收银','14826'],['美团外卖与团购核销','6984.5']]} />}\n"
                "</Stack>\n"
                "```\n\n"
                "| 来源 | 有什么 | 没有什么 |\n"
                "| --- | --- | --- |\n"
                "| 规格书 2.2（文档，2026-12-16 版） | 汇总一行：“付款归属不完整 59 笔 / 出纳补交易方” | 逐笔流水、金额、缺失项 |\n"
                "| 本地 `data/sample.db` | 8 条种子流水、15 个账户 | `payment_allocations` 为 **0 条**，没有清单 |\n"
                "| 正式账套（工作台） | 59 笔原始记录与筛选 | 我这边没有只读接口，读不到 |\n\n"
                "| 渠道 | 金额（元） |\n"
                "| --- | --- |\n"
                "| **POS堂食** | 14826 |\n"
                "| `美团核销` | 6984.5 |\n"
            )
            start_prompt([ob_table_and_md_payload], name="TableAlignAndCSVGate")
            ob_tbl_frame = page.frame_locator(".xg-ob-root iframe").first
            ob_tbl_frame.locator("table thead th").first.wait_for(timeout=8000)
            # Wait briefly for MutationObserver microtask to tag data-num="1"
            page.wait_for_function(
                "() => document.querySelector('.xg-ob-root iframe')?.contentDocument?.querySelector('th[data-num=\"1\"]') != null",
                timeout=5000,
            )
            def inspect_ob_table_align():
                return page.locator(".xg-ob-root iframe").first.evaluate("""ifr => {
                    const doc = ifr.contentDocument;
                    const ths = [...doc.querySelectorAll('table thead th')];
                    const tds = [...doc.querySelectorAll('table tbody tr:first-child td')];
                    return ths.map((th, i) => {
                        const td = tds[i];
                        const rH = th.getBoundingClientRect();
                        const rD = td.getBoundingClientRect();
                        const sH = getComputedStyle(th).textAlign;
                        const sD = getComputedStyle(td).textAlign;
                        return {
                            header: th.textContent.trim(),
                            alignH: sH, alignD: sD,
                            numH: th.getAttribute('data-num'),
                            numD: td.getAttribute('data-num'),
                            leftDiff: Math.round(Math.abs(rH.left - rD.left)),
                            rightDiff: Math.round(Math.abs(rH.right - rD.right)),
                        };
                    });
                }""")
            align_tab1 = inspect_ob_table_align()
            # Switch tab inside OpenBlocks to "当日营业额" -> verify newly rendered table also aligns!
            ob_tbl_frame.get_by_text("当日营业额").click()
            page.wait_for_function(
                "() => (document.querySelector('.xg-ob-root iframe')?.contentDocument?.querySelector('table thead th')?.textContent || '').trim() === '渠道'",
                timeout=5000,
            )
            page.wait_for_function(
                "() => document.querySelector('.xg-ob-root iframe')?.contentDocument?.querySelectorAll('th[data-num=\"1\"]').length === 1",
                timeout=5000,
            )
            align_tab2 = inspect_ob_table_align()

            tab1_ok = (
                len(align_tab1) == 3
                and align_tab1[0]["alignH"] == align_tab1[0]["alignD"] == "start"
                and align_tab1[1]["alignH"] == align_tab1[1]["alignD"] == "start"
                and align_tab1[2]["alignH"] == align_tab1[2]["alignD"] == "right"
                and all(c["leftDiff"] <= 1 and c["rightDiff"] <= 1 for c in align_tab1)
            )
            tab2_ok = (
                len(align_tab2) == 2
                and align_tab2[0]["alignH"] == align_tab2[0]["alignD"] == "start"
                and align_tab2[1]["alignH"] == align_tab2[1]["alignD"] == "right"
                and all(c["leftDiff"] <= 1 and c["rightDiff"] <= 1 for c in align_tab2)
            )

            # Verify Markdown prose comparison table has NO .md-table-bar, while numeric table HAS .md-table-bar & strips markdown on CSV download
            md_wraps = page.locator("#messages .md-table-wrap")
            prose_bar_count = md_wraps.nth(0).locator(".md-table-bar").count()
            data_bar_count = md_wraps.nth(1).locator(".md-table-bar").count()
            with page.expect_download() as csv_dl:
                md_wraps.nth(1).locator(".md-table-bar button", has_text="导出 CSV").click()
            csv_path = csv_dl.value.path()
            csv_text = Path(csv_path).read_text(encoding="utf-8-sig") if csv_path else ""
            csv_clean = ("POS堂食,14826" in csv_text) and ("美团核销,6984.5" in csv_text) and ("**" not in csv_text) and ("`" not in csv_text)
            record("25. OpenBlocks 表格表头对齐（含 Tab 切换与金额右对齐）+ 非数据说明表隐藏 CSV 导出与纯文本清洗",
                   tab1_ok and tab2_ok and prose_bar_count == 0 and data_bar_count == 1 and csv_clean,
                   {"tab1": align_tab1, "tab2": align_tab2,
                    "prose_bar": prose_bar_count, "data_bar": data_bar_count, "csv_clean": csv_clean})
            empty = http_json(f"{base}/sessions", "POST", {"name": "interaction", "enableUi": True})
            visit(empty["id"])
            workbench_checks(page, record)
            bench = Path(__file__).with_name("transcript_bench.mjs").read_text(encoding="utf-8")
            metrics = page.evaluate(bench)
            report["perf"]["transcript_50_updates"] = metrics
            record("30. 流式更新不重写已有历史，保留修订与结算",
                   metrics["writes"] == metrics["expandedWrites"] == 0 and
                   metrics["retained"] == 160 and metrics["equivalent"] and
                   all(metrics[k] for k in ("expanded", "stable", "streamed", "settled")), metrics)
            motion_checks(page, ctrl, record)
            recovery_check(page, base, record)
            # Keep background consolidation from consuming a note before its
            # delete request. Never feed a plain chat answer to the JSON parser.
            ctrl.configure(['{"summary":"", "operations":[]}'], pause_after_index=0)
            try:
                removal_checks(page, base, record)
            finally:
                ctrl.release()
            phone = browser.new_page(is_mobile=True, has_touch=True, locale="zh-CN")
            phone.on("pageerror", lambda e: page_errors.append(e.stack or str(e)))
            phone.set_default_timeout(5500)
            mobile_chat_checks(phone, base, ctrl, record)
            phone.close()
            assert not provider_requests, provider_requests
            browser.close()
            if page_errors:
                raise AssertionError(f"Unexpected page errors: {page_errors}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        mock_server.shutdown()
        shutil.rmtree(tmp_dir, ignore_errors=True)

    if args.out_json:
        Path(args.out_json).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print("\n=== PERF SUMMARY ===")
    print(json.dumps(report["perf"], ensure_ascii=False, indent=2))
    failed = [c for c in report["checks"] if not c["ok"]]
    if failed:
        print(f"FAILED: {len(failed)}")
        sys.exit(1)
    print(f"ALL {len(report['checks'])} CHECKS PASSED.")


if __name__ == "__main__":
    main()
