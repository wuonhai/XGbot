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
"""
import argparse
import http.server
import json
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
            except Exception:
                pass

            with ctrl.lock:
                chunks = list(ctrl.chunks)
                finish_reason = ctrl.finish_reason
                pause_idx = ctrl.pause_after_index
                cdelay = ctrl.chunk_delay
                ctrl.calls += 1

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()

            def emit(delta, fin=None):
                body = {
                    "id": "mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": fin}],
                }
                self.wfile.write(("data: " + json.dumps(body, ensure_ascii=False) + "\n\n").encode("utf-8"))
                self.wfile.flush()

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
            emit({}, finish_reason)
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


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True)
    parser.add_argument("--out-json", default="")
    args = parser.parse_args()

    ctrl = MockLLMController()
    mock_server, mock_port = start_mock_server(ctrl)
    xgbot_port = find_free_port()
    base = f"http://127.0.0.1:{xgbot_port}"
    tmp_dir = Path(tempfile.mkdtemp(prefix="xgbot-ob-perf-"))
    data_dir = tmp_dir / "sessions"
    data_dir.mkdir(parents=True, exist_ok=True)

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
            browser = pw.chromium.launch(headless=True, args=["--no-first-run", "--disable-background-networking"])
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page.set_default_timeout(12000)
            page_errors = []
            console_errors = []
            page.on("pageerror", lambda e: page_errors.append(str(e)))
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

            # 10. Live #demo playback
            page.goto("about:blank")
            page.goto(f"{base}/#demo")
            page.locator(".hitlBtn.approve").wait_for(timeout=10000)
            page.locator(".hitlBtn.approve").click()
            df0 = page.frame_locator(".xg-ob-root iframe").first
            df0.locator('input[type="range"]').first.wait_for(timeout=10000)
            page.frame_locator(".xg-ob-root iframe").nth(1).locator("svg").first.wait_for(timeout=10000)
            df0.locator('input[type="range"]').first.evaluate(
                "(el) => { el.value = '12'; el.dispatchEvent(new Event('input', {bubbles:true})); }"
            )
            df0.get_by_text(re.compile(r"4\s*批")).first.wait_for(timeout=5000)
            record("10. 本地 #demo 端到端验证", True, {"iframes": page.locator(".xg-ob-root iframe").count()})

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
