#!/usr/bin/env python3
"""
End-to-end functional, security, and performance benchmark suite for XGbot's
OpenBlocks Intelligent UI (zero legacy code).

Measures and asserts:
  1. System Prompt uses [OpenBlocks v1]
  2. Strict CSP isolation + scriptless iframe sandbox + ETag/304 caching
  3. Idle pre-warmed Worker pool + Lezer/Sucrase/QuickJS JIT warmup latency
  4. Render RPC deduplication during 40 trailing prose chunks (<= 2 RPCs)
  5. Sub-frame (<12ms avg) in-page 2-iframe cross-block slider DOM E2E latency
  6. Mid-fence early interaction & dual-block streaming with focus preservation
  7. .ui.json CAS persistence, reload restore (non-empty initialState), resume vs regenerate isolation
  8. Feature switch (enableUi: false) & ordinary ```jsx isolation
  9. Security sandbox attack probes (window/document/localStorage/fetch/script blocked)
 10. Fault isolation & live #demo playback verification
 11. Approval action contrast
 12. Responsive composer and popover bounds
 13. Suggestion card undo and draft preservation when returning from the demo
 14–18. Workspace drawers, server schedules, message actions, appearance, document preview and draft retention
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
        self.tool_once = False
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
            try:
                req = json.loads(raw.decode("utf-8"))
                for msg in req.get("messages", []):
                    if msg.get("role") in ("system", "developer"):
                        c = msg.get("content", "")
                        if isinstance(c, list):
                            c = "\n".join(str(p.get("text", "")) for p in c if isinstance(p, dict))
                        ctrl.last_system_prompt = str(c)
                    elif msg.get("role") == "tool":
                        ctrl.last_tool_result = str(msg.get("content", ""))
            except Exception:
                pass

            with ctrl.lock:
                chunks = list(ctrl.chunks)
                finish_reason = ctrl.finish_reason
                pause_idx = ctrl.pause_after_index
                cdelay = ctrl.chunk_delay
                tool_once, ctrl.tool_once = ctrl.tool_once, False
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
            if tool_once:
                emit({"role": "assistant", "tool_calls": [{
                    "index": 0, "id": "live-clock", "type": "function",
                    "function": {"name": "current_time", "arguments": "{}"},
                }]})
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
        page.locator("#messages .text").filter(has_text=answer).last.wait_for()
        if not wait:
            page.locator("#send[hidden]").wait_for(state="attached")
        return req.value

    def panel(tab):
        if not page.locator("body.showProfile").count():
            page.locator("#portrait").click()
        page.locator(f"[data-tab={tab}][role=tab]").click()

    question = "北店月租三万。南店月租四万。"
    assert send(question, "收到").url.endswith(f"/{main_chat}/prompt")
    prompt.fill("主聊天草稿")
    panel("topics")
    ctrl.configure(['{"groups":[{"title":"北店","sources":[1]},{"title":"南店","sources":[2]}],"skip":[3]}'])
    page.locator("#extractTopics").click()
    page.locator(".topicItem").filter(has_text="北店").click()
    page.locator("dialog .evidence").wait_for()
    assert "三万" in page.locator("dialog").inner_text() and "四万" not in page.locator("dialog").inner_text()
    page.locator("#chatTopic").click()
    assert not prompt.input_value(), "draft crossed into a pinned topic"
    selected = send("更新为五万", "已更新")
    assert selected.post_data_json.get("topicId") and selected.url.endswith(f"/{main_chat}/prompt")
    page.locator("#clearScope").click()
    assert prompt.input_value() == "主聊天草稿"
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
    ctrl.tool_once = True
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
    assert "current_time" in clock.inner_text() and "已完成" in clock.inner_text()
    assert "第 2 步" in cards.filter(has_text="北店核算").inner_text()
    assert "current_time" not in cards.filter(has_text="南店核算").inner_text()
    if out:
        page.screenshot(path=str(Path(out).with_name("parallel.png")))
    calls = ctrl.calls
    assert not index_reads, "task streams trigger full chat topic scans"
    page.reload()
    page.locator(".taskCard[data-status=running]").nth(1).wait_for()
    clock.get_by_text("current_time", exact=False).wait_for()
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
    page.locator("#profile").evaluate("el => Promise.all(el.getAnimations().map(a => a.finished))")
    assert page.locator("#profile").evaluate("el => el.getBoundingClientRect().x >= innerWidth")
    cards.first.locator(".taskFold").click()
    assert not cards.first.evaluate("el => el.classList.contains('folded')")
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    if out:
        page.screenshot(path=str(Path(out).with_name("mobile.png")))
    page.locator("#portrait").click()
    page.locator("#addTask").wait_for()
    page.locator("#closeAgent").click()
    page.locator("#account").click()
    page.locator("#documents").click()
    page.locator("dialog .documents").wait_for()
    print("[PASS] Historical disclosure, task re-entry and mobile layout")


def schedule_checks(page, base, ctrl, out, errors):
    page.set_default_timeout(6500)
    page.goto(base)
    page.locator("body.timelineReady").wait_for()
    page.evaluate("""() => localStorage.setItem('xgbot.reminders',
        JSON.stringify([{title:'旧本机提醒',time:Date.now()-5000,daily:true},
                        {title:'已读提醒',time:Date.now()-6000,done:true}]))""")
    page.reload()
    page.locator("#portrait").click()
    page.locator("#reminders").click()
    page.locator("#scheduleKind").select_option("cron")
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
    assert jobs[0]["prompt"]=="检查库存并汇总" and not ctrl.calls
    row = page.locator(".reminder").filter(has_text="每日核对")
    row.click()
    page.locator("#toggleSchedule").click()
    row.get_by_text("已暂停", exact=False).wait_for()
    page.reload()
    row.click()
    page.locator("#toggleSchedule").click()
    page.locator("dialog").wait_for(state="hidden")
    assert http_json(base+"/schedules")["schedules"][0]["enabled"]
    page.locator("#profileContent").get_by_text("旧本机提醒", exact=True).click()
    page.locator("#dailyTime").fill((datetime.datetime.now()+datetime.timedelta(hours=1)).strftime("%H:%M"))
    page.locator("#saveReminder").click()
    page.locator("dialog").wait_for(state="hidden")
    stored = page.evaluate("JSON.parse(localStorage.getItem('xgbot.reminders'))")
    assert [r["title"] for r in stored] == ["已读提醒"], stored
    assert len(http_json(base+"/schedules")["schedules"])==2 and not ctrl.calls
    print("[PASS] Cron expression, timezone, missed-run policy, pause/resume, no implicit local migration")

    page.locator("#reminders").click()
    page.locator("#reminderTitle").fill("单次结算")
    page.locator("#schedulePrompt").fill("汇总昨天收入")
    future = (datetime.datetime.now()+datetime.timedelta(seconds=4)).isoformat(timespec="seconds")
    page.locator("#reminderTime").fill(future)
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
    if not page.locator("#reminders").is_visible():
        page.locator("#portrait").click()
    page.locator("#reminders").click()
    page.locator("#reminderTitle").fill("在页面内展示")
    future = (datetime.datetime.now()+datetime.timedelta(seconds=3)).isoformat(timespec="seconds")
    page.locator("#reminderTime").fill(future)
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
    page.locator("#profileTabs button[data-tab=identity]").click()
    page.locator("#editAgent").click()
    page.locator("#agentName").fill("小星")
    page.locator("#botRole").fill("项目助理")
    page.locator("#botRequirements").fill("每周核对里程碑，列出尚未解决的问题。")
    page.locator("#botTone").fill("先说结论，再列依据。")
    page.locator("#saveAgent").click()
    page.locator("#profileContent").get_by_text("项目助理", exact=True).wait_for()
    if out:
        page.screenshot(path=str(Path(out).with_name("identity.png")))
    assert http_json(base+"/bot")["profile"]["tone"] == "先说结论，再列依据。"
    page.reload()
    page.locator("#profileName").get_by_text("小星", exact=True).wait_for()
    print("[PASS] Workspace identity, requirements and tone across reload")
    page.locator("#profileTabs button[data-tab=permissions]").click()
    def change(selector, value=None):
        with page.expect_response(lambda r:r.url==base+"/bot" and r.request.method=="PUT") as result:
            if value:
                page.locator(selector).select_option(value)
            else:
                page.locator(selector).click()
        assert result.value.status==200
    change('[data-tool="current_time"]', "ask")
    change('[data-skill="sales"]')
    change('[data-mcp="finance"]')
    bot=http_json(base+"/bot")["profile"]
    assert bot["tools"]["current_time"]=="ask" and "sales" in bot["disabledSkills"] and len(bot["enabledMcp"])==1
    page.reload()
    page.locator("#profileTabs button[data-tab=permissions]").click()
    page.locator('[data-mcp="finance"]:checked').wait_for()
    assert page.locator('[data-mcp="finance"]').evaluate(
        "e=>e.getBoundingClientRect().bottom<=innerHeight"), "MCP controls below initial desktop view"
    assert not page.locator('[data-skill="sales"]').is_checked()
    assert page.locator('[data-tool="current_time"]').input_value()=="ask"
    if out:
        page.screenshot(path=str(Path(out).with_name("permissions.png")), animations="disabled")
    print("[PASS] Per-tool permissions and independent skill and MCP switches")
    page.set_viewport_size({"width":375,"height":740})
    page.wait_for_function("() => document.querySelector('#profile')?.inert === true")
    page.locator("#portrait").click()
    page.locator("#profileTabs button[data-tab=permissions]").click()
    assert page.locator("#profileContent").evaluate("e=>e.scrollWidth<=e.clientWidth+1")
    page.locator("#editAgent").click()
    assert page.locator("#botRequirements").input_value().startswith("每周核对")
    old=http_json(base+"/bot")["profile"]
    old["tone"]="另一设备的修改"
    assert page.request.put(base+"/bot",data=old).ok
    page.locator("#saveAgent").click()
    page.locator("dialog [role=alert]").get_by_text("已在别处修改",exact=False).wait_for()
    assert http_json(base+"/bot")["profile"]["tone"]=="另一设备的修改"
    print("[PASS] Mobile panel and stale edit conflict")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True)
    parser.add_argument("--out-json", default="")
    parser.add_argument("--timeline-only", action="store_true")
    parser.add_argument("--schedule-only", action="store_true")
    parser.add_argument("--bot-only", action="store_true")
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
            page.on("pageerror", lambda e: page_errors.append(str(e)))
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

            def visit(sid, wait_warm=False):
                page.goto("about:blank")
                page.goto(f"{base}/#session/{sid}")
                page.locator("body.online").wait_for(timeout=8000)
                if wait_warm:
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
                    r_info.value.finished()
                else:
                    page.locator("#send").click()
                return sess, t_send

            # 1. Performance Benchmark with Idle Pre-Warmed Worker + 40 Trailing Prose Chunks + 20 Slider Drags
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

            # 4. Persistence + reload restore (non-empty initialState must override pre-warmed empty context!)
            f0.locator('input[type="range"]').first.evaluate(
                "(el) => { el.value = '260'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            f0.get_by_text("¥2070").first.wait_for(timeout=5000)
            time.sleep(0.7)
            saved_state = http_json(f"{base}/sessions/{sess_perf['id']}").get("uiState", {}).get("1:1:1:openblocks", {})
            visit(sess_perf["id"], wait_warm=True)
            rf0 = page.frame_locator(".xg-ob-root iframe").first
            rf0.locator('input[type="range"]').first.wait_for(timeout=8000)
            restored_val = rf0.locator('input[type="range"]').first.input_value()
            record("4. 预热池下非空 initialState 持久化与刷新精确还原",
                   saved_state.get("price") == 260 and restored_val == "260", {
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
            sess_res, _ = start_prompt([PAYLOAD_COUNTER_P1 + "未完"], finish_reason="length", name="resume")
            page.locator("#resume").wait_for(timeout=6000)
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.wait_for(timeout=8000)
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.evaluate(
                "(el) => { el.value = '9'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            time.sleep(0.7)
            s_before = page.locator(".xg-ob-root").first.get_attribute("data-ui-scope")
            ctrl.configure([PAYLOAD_COUNTER_P2], finish_reason="stop")
            with page.expect_response(lambda r: r.url.endswith("/resume") and r.ok) as rr:
                page.locator("#resume").click()
            rr.value.finished()
            time.sleep(0.5)
            visit(sess_res["id"])
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.wait_for(timeout=8000)
            s_after_res = page.locator(".xg-ob-root").first.get_attribute("data-ui-scope")
            v_after_res = page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.input_value()

            sess_reg, _ = start_prompt([PAYLOAD_COUNTER_P1 + "未完"], finish_reason="length", name="regen")
            page.locator("#regenerate").wait_for(timeout=6000)
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.wait_for(timeout=8000)
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.evaluate(
                "(el) => { el.value = '10'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            time.sleep(0.7)
            g_before = page.locator(".xg-ob-root").first.get_attribute("data-ui-scope")
            ctrl.configure([PAYLOAD_COUNTER_P1 + PAYLOAD_COUNTER_P2], finish_reason="stop")
            with page.expect_response(lambda r: r.url.endswith("/resume") and r.ok) as rg:
                page.locator("#regenerate").click()
            rg.value.finished()
            time.sleep(0.5)
            visit(sess_reg["id"])
            page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.wait_for(timeout=8000)
            g_after = page.locator(".xg-ob-root").first.get_attribute("data-ui-scope")
            v_after_reg = page.frame_locator(".xg-ob-root iframe").first.locator('input[type="range"]').first.input_value()

            record("7. 断点继续保留 / 重新生成隔离状态",
                   s_before == s_after_res and v_after_res == "9" and g_before != g_after and v_after_reg == "4", {
                       "resume": {"before": s_before, "after": s_after_res, "val": v_after_res},
                       "regenerate": {"before": g_before, "after": g_after, "val": v_after_reg},
                   })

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

            # 10. Live #demo playback + compact single-slot live tree peek verification
            page.goto("about:blank")
            page.goto(f"{base}/#demo")
            page.locator(".hitlBtn.approve").wait_for(timeout=10000)
            peek_state = page.evaluate("""() => {
                const grp = document.querySelector('.activity-group');
                return {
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
                    meta: grp?.querySelector('.activity-meta')?.textContent || '',
                    treeMeta: grp?.querySelector('.activity-tree-meta')?.textContent || '',
                    nodes: grp ? grp.querySelectorAll('.activity-node').length : -1,
                    openNodes: grp ? grp.querySelectorAll('.activity-node.open').length : -1,
                    aboveAnswer,
                    transparentBg,
                    grpBorder,
                };
            }""")
            page.locator(".activity-group .activity-head").first.click()
            df0.locator('input[type="range"]').first.evaluate(
                "(el) => { el.value = '12'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            df0.get_by_text(re.compile(r"4\s*批")).first.wait_for(timeout=5000)
            demo_tree_ok = (
                peek_state["view"] == "peek" and 1 <= peek_state["nodes"] <= 3 and peek_state["openNodes"] == 0
                and full_state["view"] == "full" and full_state["nodes"] >= 4 and full_state["openNodes"] == 0
                and "思考了" in full_state["title"] and "秒" in full_state["title"] and full_state["meta"] == ""
                and "次工具调用" in full_state["treeMeta"]
                and full_state["aboveAnswer"]
                and full_state["transparentBg"] in ("rgba(0, 0, 0, 0)", "transparent")
                and full_state["grpBorder"] == "0px"
            )
            record("10. 本地 #demo 端到端验证（透明置顶思考耗时栏、视频级动态步骤流与点击全树展开）", demo_tree_ok, {
                "iframes": page.locator(".xg-ob-root iframe").count(),
                "peek": peek_state, "full": full_state,
            })

            record("11. 审批按钮文字对比度", approval_contrast >= 4.5, {"contrast": round(approval_contrast, 2)})

            page.emulate_media(reduced_motion="reduce")
            page.locator("#create").click()
            clipped = []
            for width, height in [(1400, 900), (800, 800), (390, 844), (320, 640), (844, 390)]:
                page.set_viewport_size({"width": width, "height": height})
                if not page.locator("#composer").evaluate(
                    "el => el.scrollWidth <= el.clientWidth + 1"
                ):
                    clipped.append([width, "composer"])
                if not page.locator("#model").is_visible():
                    page.locator("#moreTools").click()
                for trigger, menu in [("#permMode", "#permPopover"), ("#model", "#modelPopover")]:
                    page.locator(trigger).click()
                    page.locator(menu + '[data-state="open"]').wait_for()
                    if not page.locator(menu).evaluate("""el => {
                        const rect = el.getBoundingClientRect()
                        return rect.left >= 0 && rect.right <= innerWidth &&
                               rect.top >= 0 && rect.bottom <= innerHeight
                    }"""):
                        clipped.append([width, menu])
                    page.keyboard.press("Escape")
            record("12. 输入框与权限、模型菜单适配五种窗口", not clipped, {"clipped": clipped})

            page.set_viewport_size({"width": 375, "height": 760})
            prompt = page.locator("#prompt")
            original = "保留我的说明"
            prompt.fill(original)
            page.locator(".suggestItem").first.click()
            appended = prompt.input_value().startswith(original + "\n")
            page.locator("#toast button").click()
            undone = prompt.input_value() == original
            page.locator("#demo").click()
            page.locator("#sample").wait_for()
            page.locator("#create").click()
            record("13. 推荐卡保留原稿，撤销与演示返回正常", appended and undone and prompt.input_value() == original,
                   {"appended": appended, "undone": undone})
            page.set_viewport_size({"width": 1440, "height": 900})
            page.locator("#chatToggle").click()
            page.locator("#historySearch").fill("no-such-session-7081")
            empty = page.locator("#sessions .empty").is_visible()
            page.locator("#chatToggle").click()
            page.keyboard.press("Control+k")
            page.locator("dialog input[type=search]").wait_for()
            page.keyboard.press("Escape")
            assert page.locator("#profile").evaluate("el => el.inert")
            page.locator("#portrait").click()
            page.locator("#addTask").wait_for()
            page.locator("#closeAgent").click()
            page.locator("#portrait").click()
            for tab in ["permissions", "identity", "topics", "tasks"]:
                page.locator(f"#profileTabs [data-tab={tab}]").click()
                page.locator(f"#profileContent[data-tab={tab}]").wait_for()
            record("14. 历史抽屉、搜索与智能体四栏切换", empty and prompt.input_value() == original, {})

            page.locator("#editAgent").click()
            page.locator("#agentName").fill("小星")
            page.locator("#saveAgent").click()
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
            page.locator("#guide").click()
            page.locator("dialog .markdown").wait_for()
            page.keyboard.press("Escape")
            remaining = page.locator("#profileContent .reminder").count()
            record("15. 工作区身份、预定任务持久化与文档预览",
                   persisted and not remaining, {"name_restored": persisted, "remaining_schedules": remaining})

            page.locator("#demo").click()
            bubble = page.locator("#messages .user").first
            bubble.hover()
            bubble.locator(".reactBtn").click()
            bubble.locator(".emojis button").first.click()
            bubble.locator(".reaction").wait_for()
            bubble.hover()
            bubble.locator(".replyBtn").click()
            quoted = prompt.input_value().startswith("> ")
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
            record("16. 消息表情、引用草稿与移动端抽屉",
                   quoted and unobscured and page.locator("#sidebar").evaluate("el => el.inert"), {})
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
            page.locator(".searchBox input").fill("分享提纲")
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
                "try { window.parent.document.title; } catch(e) {}\n"
                "try { localStorage.setItem('x','1'); } catch(e) {}\n"
                f"try {{ fetch('{trap_url}?from=adv'); }} catch(e) {{}}\n"
                "document.getElementById('askBtn').addEventListener('click', () => {\n"
                "  window.xgbot.sendPrompt('基于渠道营收饼图给出下月投放建议');\n"
                "});\n"
                "</script>\n```"
            )
            trap_before_adv = ctrl.trap_hits
            start_prompt([p4_adv_payload], name="Phase4-AdvWidget")
            adv_frame = page.frame_locator(".xg-adv-frame").first
            adv_frame.locator("#askBtn").wait_for(timeout=8000)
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
            page.get_by_role("switch", name="高级可视化沙箱（可选）").click()
            page.keyboard.press("Escape")
            degraded_frames = page.locator(".xg-adv-frame").count()
            degraded_code = page.locator("#messages .source .code-lang", has_text="html-widget").count()
            adv_csp = page.evaluate("() => (window.__prof && window.__prof.cspViolations) || []")
            record("20. Phase 4 可选高级沙箱隔离、草稿回传、导出与降级开关",
                   adv_sandbox == "allow-scripts" and adv_no_autosend and
                   ctrl.trap_hits == trap_before_adv and len(adv_csp) == 0 and
                   any(f.endswith(".svg") for f in adv_exports) and
                   any(f.endswith(".html") for f in adv_exports) and
                   degraded_frames == 0 and degraded_code == 1,
                   {"sandbox": adv_sandbox, "traps": ctrl.trap_hits - trap_before_adv,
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
                        usrRightOffset: Math.round(col.right - usr.right),
                        overflow: document.documentElement.scrollWidth > window.innerWidth + 1,
                    };
                }""")
            fs = layout_metrics["1920x1080"]
            lp = layout_metrics["1440x900"]
            md = layout_metrics["800x800"]
            mb = layout_metrics["390x844"]
            record("21. 动态居中宽画布 IM 布局（两侧对称留白、左答右问、底部居中、窄屏自适应无溢出）",
                   1140 <= fs["colW"] <= 1220 and fs["colLeft"] >= 280 and fs["colRightGap"] >= 280 and
                   fs["ansW"] >= 980 and fs["footW"] <= 840 and
                   lp["colLeft"] >= 110 and lp["colRightGap"] >= 110 and
                   fs["ansLeftOffset"] <= 24 and fs["usrRightOffset"] <= 24 and
                   md["colW"] >= 600 and md["colW"] < fs["colW"] and md["footW"] >= 590 and
                   mb["colW"] <= 391 and
                   all(not m["overflow"] for m in layout_metrics.values()),
                   layout_metrics)

            # 22. Default identity (XGbot + ledger mark.svg), unified footer tokens,
            # right-edge Wave quick-jump rail, and bidirectional ↑/↓ scroll jump button
            page.set_viewport_size({"width": 1440, "height": 900})
            if not page.locator("#profile").evaluate("el => el.inert"):
                page.locator("#closeAgent").click()
            with urllib.request.urlopen(base + "/ui/mark.svg") as r_svg:
                mark_svg = r_svg.read().decode("utf-8")
            long_ans = "\n\n".join([f"### 第 {i} 节财务分析\n\n" + ("本期门店收入与现金流复核明细记录。" * 24) for i in range(1, 16)])
            sess_nav, _ = start_prompt([long_ans], name="WaveNav")
            # With only 1 user turn (even with 15 headings!), Wave rail MUST stay hidden (strictly turn-based!).
            wave_hidden_on_single_turn = page.locator("#chatWave").evaluate("el => el.hidden")
            # Send a 2nd turn (with a real tool call!) in the same session so #chatWave shows 2 user-turn ticks,
            # verify visual-center turn staging keeps turn 2 near top + reveals ↓ button without yanking to bottom,
            # and verify transparent top thinking duration header + discreet bottom token footer
            ctrl.configure([long_ans])
            ctrl.tool_once = True
            prompt.fill("请继续补充第二轮现金流复核要点")
            page.locator("#send").click()
            page.wait_for_function("() => document.querySelectorAll('#messages article.user').length === 2 && !document.querySelector('#messages article.text.streaming') && document.querySelectorAll('#messages article.text .answerFooter .answerTokensSolo:not([hidden])').length >= 2", timeout=10000)
            page.wait_for_function("() => !document.querySelector('#chatWave').hidden", timeout=5000)
            # After long answer finishes streaming in staged mode, #bottom MUST show ↓ (down) while keeping turn 2 visible near top!
            page.wait_for_function("() => !document.querySelector('#bottom').hidden && document.querySelector('#bottom').dataset.dir === 'down'", timeout=4000)
            staged_dir = page.locator("#bottom").get_attribute("data-dir")
            staged_user2_top = page.evaluate("""() => {
                const u = document.querySelectorAll('#messages article.user')[1];
                return u ? Math.round(u.getBoundingClientRect().top) : -999;
            }""")
            wave_tick_count = page.locator("#chatWave .waveTick").count()
            # Click ↓ -> smoothly jumps to bottom & flips to ↑ (回到回答开头)
            page.locator("#bottom").click()
            page.wait_for_function("() => !document.querySelector('#bottom').hidden && document.querySelector('#bottom').dataset.dir === 'up'", timeout=4000)
            dir_at_bottom = page.locator("#bottom").get_attribute("data-dir")
            # Click ↑ -> jumps to start of latest answer & flips to ↓
            page.locator("#bottom").click()
            page.wait_for_function("() => document.querySelector('#bottom').dataset.dir === 'down'", timeout=4000)
            dir_after_up = page.locator("#bottom").get_attribute("data-dir")
            # Hover Wave rail first tick -> tooltip shows 第 1 轮 and clicking jumps to turn 1
            first_tick = page.locator("#chatWave .waveTick").first
            first_tick.hover()
            tip_visible = page.locator("#chatWave .waveTip").is_visible()
            tip_text = page.locator("#chatWave .waveTip").inner_text() if tip_visible else ""
            first_tick.click()
            page.wait_for_function("() => document.querySelector('#scroll').scrollTop < 300", timeout=4000)
            top_after_wave = page.evaluate("() => Math.round(document.querySelector('#scroll').scrollTop)")
            footer_tokens = page.locator("#messages article.text .answerFooter .answerTokensSolo:not([hidden])").count()
            footer_layout = page.evaluate("""() => {
                const art = document.querySelectorAll('#messages article.text')[1];
                const wrap = art?.querySelector('.messageWrap');
                const footer = art?.querySelector('.answerFooter');
                const tok = footer?.querySelector('.answerTokensSolo');
                const meta = footer?.querySelector('.meta');
                if (!wrap || !footer || !tok || !meta) return null;
                const rW = wrap.getBoundingClientRect();
                const rF = footer.getBoundingClientRect();
                const rT = tok.getBoundingClientRect();
                const rM = meta.getBoundingClientRect();
                return {
                    outsideBubble: !wrap.contains(footer) && rF.top >= rW.bottom - 1,
                    sameRow: Math.abs((rT.top + rT.height / 2) - (rM.top + rM.height / 2)) <= 6,
                    tokensLeftOfMeta: rT.right <= rM.left + 2,
                    widthAligned: Math.abs(rF.width - rW.width) <= 4,
                };
            }""")
            top_act_title = page.locator("#messages article.text > .activity-group .activity-title").last.inner_text()
            record("22. 透明置顶思考耗时栏、泡外同行 Token+操作栏、流式视觉中心抬升与 Wave/↑↓ 导航",
                   "#26251f" in mark_svg and "#e6b54c" in mark_svg and
                   initial_bot_name == "XGbot" and
                   wave_hidden_on_single_turn and wave_tick_count == 2 and
                   footer_tokens >= 2 and
                   bool(footer_layout and all(footer_layout.values())) and
                   ("思考了" in top_act_title or "思考完成" in top_act_title) and
                   staged_dir == "down" and 40 <= staged_user2_top <= 240 and
                   dir_at_bottom == "up" and dir_after_up == "down" and
                   tip_visible and "第 1 轮" in tip_text and top_after_wave < 300,
                   {"bot_name": initial_bot_name, "wave_hidden_1turn": wave_hidden_on_single_turn,
                    "wave_ticks": wave_tick_count, "footer_tokens": footer_tokens,
                    "footer_layout": footer_layout,
                    "top_act_title": top_act_title, "staged_dir": staged_dir,
                    "staged_user2_top": staged_user2_top,
                    "dir_at_bottom": dir_at_bottom, "dir_after_up": dir_after_up,
                    "tip": tip_text, "top_after_wave": top_after_wave})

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
            ask_status_title = page.locator(".activity-group .activity-title").first.inner_text()
            page.locator("#hitlDock .askOption", has_text="北店").click()
            page.wait_for_function("() => document.querySelector('#hitlDock').hidden && !document.querySelector('#hitlDock .askCard')", timeout=6000)
            page.locator("#messages article.text .markdown").get_by_text("已锁定北店账套").wait_for(timeout=8000)
            record("23. 过程临时交互气泡 ask_user（选项弹出、选择后动态消失、模型接力续答）",
                   ask_opts == 3 and "思考中" in ask_status_title and "用户回复：北店" in ctrl.last_tool_result,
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

            # Open Settings -> 长期记忆 -> Consumer-grade natural-language quick remember -> Stage 2 consolidate ->
            # read-only detail -> forget -> 14-day tombstone blocks resurrection!
            page.keyboard.press("Control+,")
            page.locator(".settingsNavItem", has_text="长期记忆").click()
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

            # Inspect read-only detail on store-north
            north_card = page.locator(".memoryItem.topic[data-slug='store-north']")
            north_card.locator("details summary").click()
            detail_readable = "每月 5 日结清" in north_card.locator(".memoryDetailBody").inner_text()

            # Forget promo-rule (14-day tombstone)
            page.locator(".memoryItem.topic[data-slug='promo-rule'] .memoryForgetBtn").click()
            page.wait_for_function("() => !document.querySelector('.memoryItem.topic[data-slug=\"promo-rule\"]')", timeout=5000)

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
            browser.close()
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
