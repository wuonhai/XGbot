#!/usr/bin/env python3
"""
4-Way Empirical Benchmark & Playwright Chromium E2E Verification:
  Old Go (d76d2b5) vs New Go (go-refactoring, Go 1.28 RC + AVX2 SIMD + WAL FTS5 + Bunny)
  vs Blood v2 (e2f8330) vs Rust v2 (03298c7)
"""
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO = Path("/home/antigravity/wuonhai/XGbot")
ART_DIR = Path("/home/antigravity/.gemini/jetski/brain/v1/default/jetski_remote_agents_3p_devbox/4e33241a-bb12-4b42-b4a9-df4c526dc626")
SCRATCH = ART_DIR / "scratch"
OUT_DIR = ART_DIR / "compare_go_v2_out"
OUT_DIR.mkdir(parents=True, exist_ok=True)

BINS = {
    "old_go": SCRATCH / "xgbot-go-main",
    "new_go": SCRATCH / "xgbot-go-v2",
    "blood_v2": SCRATCH / "xgbot-blood-v2-e2f8330",
    "rust_v2": SCRATCH / "xgbot-rust-v2-03298c7",
}
HTTPBENCH = SCRATCH / "httpbench"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def rss_mb(pid: int) -> float:
    try:
        with open(f"/proc/{pid}/status", "r") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    kb = int(line.split()[1])
                    return round(kb / 1024.0, 2)
    except Exception:
        return 0.0
    return 0.0


def http_json(url: str, method: str = "GET", body=None, timeout: float = 10.0):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"} if body is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw)
        except Exception:
            parsed = {"raw": raw}
        return e.code, parsed


def wait_health(port: int, timeout: float = 10.0) -> float:
    t0 = time.perf_counter()
    url = f"http://127.0.0.1:{port}/health"
    while time.perf_counter() - t0 < timeout:
        try:
            with urllib.request.urlopen(url, timeout=0.5) as resp:
                if resp.status == 200:
                    return round((time.perf_counter() - t0) * 1000.0, 2)
        except Exception:
            time.sleep(0.005)
    raise RuntimeError(f"server on port {port} failed to become healthy within {timeout}s")


def run_httpbench(url: str, conc: int, dur: float = 2.5) -> dict:
    out = subprocess.check_output(
        [str(HTTPBENCH), "-url", url, "-c", str(conc), "-d", str(dur)],
        text=True,
    )
    return json.loads(out.strip())


def bench_server(name: str, bin_path: Path, args_builder):
    tmp = Path(tempfile.mkdtemp(prefix=f"xgbot-bench-{name}-"))
    port = free_port()
    cmd = args_builder(bin_path, port, tmp)
    log_f = open(tmp / "server.log", "w")
    proc = subprocess.Popen(cmd, stdout=log_f, stderr=subprocess.STDOUT)
    try:
        cold_ms = wait_health(port, timeout=12.0)
        time.sleep(0.25)
        idle_rss = rss_mb(proc.pid)

        load32 = run_httpbench(f"http://127.0.0.1:{port}/health", 32, 2.5)
        load64 = run_httpbench(f"http://127.0.0.1:{port}/health", 64, 2.5)
        post_rss = rss_mb(proc.pid)

        return {
            "name": name,
            "binary_mb": round(bin_path.stat().st_size / (1024 * 1024), 2),
            "cold_boot_ms": cold_ms,
            "idle_rss_mb": idle_rss,
            "post_load_rss_mb": post_rss,
            "http_32c": load32,
            "http_64c": load64,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except Exception:
            proc.kill()
        log_f.close()
        shutil.rmtree(tmp, ignore_errors=True)


def run_new_go_cli_benches() -> dict:
    bin_path = str(BINS["new_go"])
    verify = json.loads(subprocess.check_output([bin_path, "verify"], text=True))
    redact = json.loads(subprocess.check_output([bin_path, "bench-redact", "50000"], text=True))
    sse = json.loads(subprocess.check_output([bin_path, "bench-sse", "50000"], text=True))
    fts = {}
    for n in [100, 1000, 10000, 50000]:
        fts[str(n)] = json.loads(subprocess.check_output([bin_path, "bench-fts", str(n)], text=True))
    t0 = time.perf_counter()
    grep_out = json.loads(subprocess.check_output([bin_path, "grep", "BunnyActor", str(REPO / "internal")], text=True))
    grep_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    return {
        "verify": verify,
        "redact_50k": redact,
        "sse_50k": sse,
        "fts_scaling": fts,
        "grep_internal": {"elapsed_ms": grep_ms, "files_scanned": grep_out["files_scanned"], "match_count": grep_out["match_count"], "isa": grep_out["isa"]},
    }


def run_live_bunny_and_playwright_e2e() -> dict:
    tmp = Path(tempfile.mkdtemp(prefix="xgbot-go-v2-e2e-"))
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    cmd = [
        str(BINS["new_go"]),
        "--host", "127.0.0.1",
        "--port", str(port),
        "--cwd", str(tmp),
        "--sessions-dir", str(tmp / ".xgbot" / "sessions"),
        "--db", str(tmp / ".xgbot" / "xgbot.db"),
        "--coalesce-ms", "80",
        "--no-memory",
    ]
    log_f = open(tmp / "server.log", "w")
    proc = subprocess.Popen(cmd, stdout=log_f, stderr=subprocess.STDOUT)
    checks = {}
    try:
        wait_health(port, timeout=10.0)

        # 1. Health check + Alma PM-448 live cross-origin guard check
        st, h = http_json(f"{base}/health")
        assert st == 200 and h["simd_avx2"] is True and h["bunny_always_on"] is True and h["origin_guard"] is True and h["formal_models"] == 5, h
        req_evil = urllib.request.Request(f"{base}/health", headers={"Origin": "https://evil.example.com"})
        evil_status = 200
        try:
            with urllib.request.urlopen(req_evil, timeout=3.0) as resp:
                evil_status = resp.status
        except urllib.error.HTTPError as e:
            evil_status = e.code
        assert evil_status == 403, f"PM-448 expected 403 for cross-origin request, got {evil_status}"
        checks["health_simd_bunny_originguard"] = True

        # 2. Space Brief OCC 409 + 200
        st, sp = http_json(f"{base}/bunny/spaces/default/brief")
        assert st == 200 and len(sp["revision"]) == 12
        st409, _ = http_json(f"{base}/bunny/spaces/default/brief", "PUT", {"expected_revision": "deadbeef0000", "sections": {"Goal": "- stale"}})
        assert st409 == 409, f"expected 409, got {st409}"
        st200, sp2 = http_json(f"{base}/bunny/spaces/default/brief", "PUT", {"expected_revision": sp["revision"], "sections": {"Goal": "- Ship Go 1.28 AVX2 SIMD + Always-On Bunny"}})
        assert st200 == 200 and sp2["revision"] != sp["revision"]
        checks["space_brief_occ"] = True

        # 3. 70/30 Work-State Ledger
        st, led = http_json(f"{base}/bunny/ledger", "POST", {"space_id": "default", "kind": "constraint", "content": "严禁跳过两步验收直接发布生产变更"})
        assert st == 201 and "严禁跳过两步验收" in led["constraints"]
        checks["ledger_70_30"] = True

        # 4. Coalescing + Typing Deferral + Flush
        http_json(f"{base}/bunny/presence", "POST", {"busy": False, "typing": True, "steering": False})
        for i in range(4):
            http_json(f"{base}/bunny/inbox", "POST", {"kind": "worker_done", "summary": f"burst-{i}"})
        time.sleep(0.14)
        _, ov1 = http_json(f"{base}/bunny/overview")
        assert ov1["pending_coalesce"] == 4 and ov1["coalesced_batches"] == 0, ov1
        http_json(f"{base}/bunny/presence", "POST", {"busy": False, "typing": False, "steering": False})
        time.sleep(0.16)
        _, ov2 = http_json(f"{base}/bunny/overview")
        assert ov2["coalesced_batches"] >= 1 and ov2["pending_coalesce"] == 0, ov2
        checks["coalesce_typing_deferral"] = True

        # 5. WAL CJK FTS5 + /btw zero-pollution side-lane
        st, _ = http_json(f"{base}/bunny/fts/index", "POST", {
            "docs": [
                {"msg_id": "m-veto-1", "session_id": "s-arch", "role": "user", "content": "关键红线：OMEGA_MIGRATION_88 必须保留双列中文 FTS5 索引，不可回退 JSONL。", "created_ms": int(time.time() * 1000) - 60000},
            ]
        })
        assert st == 200
        st, btw = http_json(f"{base}/bunny/btw", "POST", {"space_id": "default", "question": "/btw 核对 OMEGA_MIGRATION_88 的红线"})
        assert st == 200 and btw["zero_pollution"] is True and len(btw["rare_word_hits"]) >= 1, btw
        checks["cjk_fts_and_btw_zero_pollution"] = True

        # 6. Timeline <-> Bunny 1:1 linkage + 2-step acceptance + L0 silent rework + strict claim_verdict
        st, tl = http_json(f"{base}/timeline", "PUT")
        assert st in (200, 201)
        st, task = http_json(f"{base}/tasks", "POST", {"timelineId": tl["id"], "title": "Production security migration verification"})
        assert st == 201 and task.get("bunnyAssignmentId") and task.get("bunnyTier") == "heavy", task
        asg_id = task["bunnyAssignmentId"]

        # Trigger 1 L0 silent rework via placeholder TODO
        st, d1 = http_json(f"{base}/bunny/assignments/{asg_id}/deliver", "POST", {"output": "Draft output with TODO placeholder"})
        assert st == 200 and d1["assignment"]["rework_count"] == 1 and d1["outbox"] is None, d1
        # Deliver clean passing deliverable -> ClaimPending + L2 pyramid
        st, d2 = http_json(f"{base}/bunny/assignments/{asg_id}/deliver", "POST", {
            "output": "Security migration verified cleanly with zero vulnerabilities and SHA-256 audit chain intact.",
            "artifacts": ["security_audit.md"],
        })
        assert st == 200 and d2["assignment"]["status"] == "claim_pending" and d2["outbox"] is not None, d2
        checks["timeline_bunny_2step_and_claim_pending"] = True

        # 7. Repeated workflow >=3 -> SKILL.md candidate promotion
        for _ in range(3):
            http_json(f"{base}/bunny/assignments", "POST", {"title": "Daily SIMD performance regression check", "prompt": "Run AVX2 benchmarks and inspect p99"})
        _, ov3 = http_json(f"{base}/bunny/overview")
        promoted = [c for c in ov3["skill_candidates"] if c.get("promoted")]
        assert len(promoted) >= 1, ov3["skill_candidates"]
        checks["skill_candidate_promotion"] = True

        # 8. Early 60% soft compaction (8 msgs ~ 776 tokens = 77.6% of 1000-token window -> soft_60!)
        big_msgs = [{"id": f"m{i}", "role": "user", "content": "context pressure token payload " * 12} for i in range(8)]
        st, comp = http_json(f"{base}/bunny/compaction/run", "POST", {"space_id": "default", "context_window": 1000, "messages": big_msgs})
        assert st == 200 and comp["health"]["needs_soft_compaction"] is True and comp["result"]["mode"] == "soft_60", comp
        checks["early_60pct_compaction"] = True

        # 9. Playwright Headless Chromium E2E on Native Single-Screen Web UI
        console_errors = []
        page_errors = []
        req_failures = []
        screenshots = {}

        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            context = browser.new_context(viewport={"width": 1440, "height": 900})
            page = context.new_page()
            page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
            page.on("pageerror", lambda err: page_errors.append(str(err)))
            page.on("requestfailed", lambda req: req_failures.append(f"{req.method} {req.url}: {req.failure}") if "/bunny/events" not in req.url else None)

            page.goto(base, wait_until="networkidle")
            page.wait_for_selector(".taskCard", timeout=8000)

            # Verify Timeline task card shows Bunny tier, L2 badge, rework count, and 确认验收 button!
            card_text = page.locator(".taskCard").first.inner_text()
            assert "验收:heavy" in card_text and "L2" in card_text and "确认验收" in card_text, card_text
            p1 = OUT_DIR / "go_v2_timeline_bunny_card.png"
            page.screenshot(path=str(p1), full_page=False)
            screenshots["timeline_bunny_card"] = str(p1)

            # Click inline 确认验收 (claim_verdict) directly on Timeline card!
            page.locator(".bunnyClaimBtn").first.click()
            page.wait_for_timeout(400)
            assert page.locator(".bunnyClaimBtn").count() == 0, "claim button should disappear after confirmation"

            # Open right-hand Task/Topic Extraction Panel (#profile) -> switch to 常驻 (bunny) tab!
            if page.locator("#profile").evaluate("el => el.inert"):
                page.click("#portrait")
                page.wait_for_timeout(250)
            page.click('#profileTabs button[data-tab="bunny"]')
            page.wait_for_selector("#bunnyBriefEditor", timeout=5000)
            bunny_panel_text = page.locator("#profileContent").inner_text()
            assert "go1.28-archsimd-avx2-256bit" in bunny_panel_text and "60% 提前压缩仪表" in bunny_panel_text, bunny_panel_text
            p2 = OUT_DIR / "go_v2_bunny_panel.png"
            page.screenshot(path=str(p2), full_page=False)
            screenshots["bunny_panel"] = str(p2)

            # Click 5 模型 BFS 验证 button inside Bunny panel -> verify modal!
            page.click("#bunnyVerifyBtn")
            page.wait_for_selector("dialog[open] .bunnyVerifyList", timeout=5000)
            page.wait_for_timeout(320)
            modal_text = page.locator("dialog[open]").inner_text()
            assert "BunnyCoalesceAndGateModel" in modal_text and "BunnyVerdictGateModel" in modal_text and "CompactionAntiThrashModel" in modal_text, modal_text
            p3 = OUT_DIR / "go_v2_bunny_verify_modal.png"
            page.screenshot(path=str(p3), full_page=False)
            screenshots["bunny_verify_modal"] = str(p3)
            page.click("dialog .icon")
            page.wait_for_timeout(200)

            # Test /btw zero-pollution side-lane right from main Composer!
            msg_count_before = page.locator("#messages article").count()
            page.fill("#prompt", "/btw 查一下 OMEGA_MIGRATION_88 的红线")
            page.click("#send")
            page.wait_for_selector("#btwDock:not([hidden])", timeout=5000)
            btw_text = page.locator("#btwDock").inner_text()
            assert "零污染侧通道" in btw_text and "OMEGA_MIGRATION_88" in btw_text, btw_text
            assert page.locator("#messages article").count() == msg_count_before, "main transcript was polluted by /btw!"
            p4 = OUT_DIR / "go_v2_btw_zero_pollution.png"
            page.screenshot(path=str(p4), full_page=False)
            screenshots["btw_zero_pollution"] = str(p4)

            # Open native OpenBlocks Demo playback to confirm zero regression on Intelligent UI!
            page.goto(base + "/#demo", wait_until="networkidle")
            page.wait_for_timeout(1200)
            p5 = OUT_DIR / "go_v2_demo_openblocks.png"
            page.screenshot(path=str(p5), full_page=False)
            screenshots["demo_openblocks"] = str(p5)

            # Mobile 390x844 responsive check
            mctx = browser.new_context(viewport={"width": 390, "height": 844})
            mpage = mctx.new_page()
            mpage.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
            mpage.on("pageerror", lambda err: page_errors.append(str(err)))
            mpage.goto(base, wait_until="networkidle")
            mpage.wait_for_timeout(400)
            p6 = OUT_DIR / "go_v2_mobile390.png"
            mpage.screenshot(path=str(p6), full_page=False)
            screenshots["mobile390"] = str(p6)
            mctx.close()
            browser.close()

        return {
            "api_checks": checks,
            "playwright": {
                "console_errors": console_errors,
                "page_errors": page_errors,
                "request_failures": req_failures,
                "screenshots": screenshots,
            },
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except Exception:
            proc.kill()
        log_f.close()
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    results = {"timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "servers": {}}

    results["servers"]["old_go"] = bench_server(
        "old_go",
        BINS["old_go"],
        lambda b, p, tmp: [str(b), "--host", "127.0.0.1", "--port", str(p), "--cwd", str(tmp), "--sessions-dir", str(tmp / "sessions"), "--no-memory"],
    )
    results["servers"]["new_go"] = bench_server(
        "new_go",
        BINS["new_go"],
        lambda b, p, tmp: [str(b), "--host", "127.0.0.1", "--port", str(p), "--cwd", str(tmp), "--sessions-dir", str(tmp / "sessions"), "--db", str(tmp / "xgbot.db"), "--no-memory"],
    )
    results["servers"]["blood_v2"] = bench_server(
        "blood_v2",
        BINS["blood_v2"],
        lambda b, p, tmp: [str(b), "serve", "--port", str(p), "--cwd", str(tmp), "--db", str(tmp / "blood.db"), "--web-dir", str(REPO / "web_astryx" / "dist")],
    )
    results["servers"]["rust_v2"] = bench_server(
        "rust_v2",
        BINS["rust_v2"],
        lambda b, p, tmp: [str(b), "serve", "--port", str(p), "--cwd", str(tmp), "--db", str(tmp / "rust.db")],
    )

    results["new_go_cli"] = run_new_go_cli_benches()
    results["e2e"] = run_live_bunny_and_playwright_e2e()

    out_json = OUT_DIR / "go_refactoring_4way_report.json"
    out_json.write_text(json.dumps(results, indent=2, ensure_ascii=False))
    print(json.dumps(results, indent=2, ensure_ascii=False))

    pw = results["e2e"]["playwright"]
    if pw["console_errors"] or pw["page_errors"] or pw["request_failures"]:
        print("E2E ERRORS DETECTED!", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
