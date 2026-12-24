#!/usr/bin/env python3
"""
Apples-to-apples 3-way empirical benchmark & E2E verification suite:
  1. Go baseline (main d76d2b5)
  2. Blood 0.0.22 zero-GC rewrite (blood-rewrite)
  3. Rust Ultra 1.100.0 rewrite (feat/rust-nsh-rewrite, built on Blood architecture conclusions)
"""
import concurrent.futures
import http.client
import json
import os
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from playwright.sync_api import sync_playwright

REPO = Path("/home/antigravity/wuonhai/XGbot")
ARTIFACT_DIR = Path(
    "/home/antigravity/.gemini/jetski/brain/v1/default/jetski_remote_agents_3p_devbox/4e33241a-bb12-4b42-b4a9-df4c526dc626"
)
OUT_DIR = ARTIFACT_DIR / "compare_3way_out"
OUT_DIR.mkdir(parents=True, exist_ok=True)

GO_BIN = ARTIFACT_DIR / "scratch" / "xgbot-go-main"
GO_BENCH = ARTIFACT_DIR / "scratch" / "bench-go"
BLOOD_BIN = REPO / "blood" / "xgbot-blood-stripped"
RUST_BIN = REPO / "rust" / "target" / "release" / "xgbot-rust"
ASTRYX_DIST = REPO / "web_astryx" / "dist"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def read_rss_mb(pid: int) -> float:
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return round(int(line.split()[1]) / 1024.0, 2)
    except Exception:
        pass
    return -1.0


def run_json_cmd(cmd: list[str]) -> dict:
    proc = subprocess.run(cmd, cwd=str(REPO), capture_output=True, text=True, check=True)
    return json.loads(proc.stdout.strip().splitlines()[-1])


def wait_health(port: int, timeout_s: float = 10.0) -> float:
    t0 = time.perf_counter()
    deadline = t0 + timeout_s
    while time.perf_counter() < deadline:
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1.0)
            conn.request("GET", "/health")
            resp = conn.getresponse()
            _ = resp.read()
            conn.close()
            if resp.status == 200:
                return (time.perf_counter() - t0) * 1000.0
        except Exception:
            time.sleep(0.001)
    raise RuntimeError(f"server on port {port} failed health check")


def bench_cold_startup(cmd_fn, runs: int = 7) -> dict:
    samples = []
    for _ in range(runs):
        port = free_port()
        with tempfile.TemporaryDirectory(prefix="xg-boot-") as td:
            proc = subprocess.Popen(cmd_fn(port, td), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=str(REPO))
            try:
                samples.append(round(wait_health(port), 2))
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
    return {
        "runs": runs,
        "median_ms": round(statistics.median(samples), 2),
        "min_ms": min(samples),
        "max_ms": max(samples),
        "samples_ms": samples,
    }


def bench_http_concurrency(port: int, total_reqs: int = 2000, concurrency: int = 32) -> dict:
    latencies = []
    errors = 0

    def worker(n: int):
        nonlocal errors
        local = []
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
        for _ in range(n):
            t0 = time.perf_counter()
            try:
                conn.request("GET", "/health")
                r = conn.getresponse()
                _ = r.read()
                if r.status != 200:
                    errors += 1
                local.append((time.perf_counter() - t0) * 1000.0)
            except Exception:
                errors += 1
                try:
                    conn.close()
                except Exception:
                    pass
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
        conn.close()
        return local

    per_worker = total_reqs // concurrency
    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as ex:
        for f in [ex.submit(worker, per_worker) for _ in range(concurrency)]:
            latencies.extend(f.result())
    elapsed = time.perf_counter() - t0
    latencies.sort()
    return {
        "requests": len(latencies),
        "errors": errors,
        "rps": round(len(latencies) / elapsed, 1),
        "p50_ms": round(latencies[int(len(latencies) * 0.50)], 3),
        "p95_ms": round(latencies[int(len(latencies) * 0.95)], 3),
        "p99_ms": round(latencies[int(len(latencies) * 0.99)], 3),
    }


def bench_server_full(name: str, cmd_fn, test_prompt: bool = False) -> dict:
    port = free_port()
    with tempfile.TemporaryDirectory(prefix=f"xg-{name}-") as td:
        db = os.path.join(td, f"{name}.db")
        if name == "blood":
            subprocess.run([str(BLOOD_BIN), "bench-fts", db, "1000", "settlement", "1"], cwd=str(REPO), check=True, capture_output=True)
        elif name == "rust":
            subprocess.run([str(RUST_BIN), "bench-fts", db, "1000", "settlement", "1"], cwd=str(REPO), check=True, capture_output=True)

        proc = subprocess.Popen(cmd_fn(port, td, db), cwd=str(REPO), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            boot_ms = round(wait_health(port), 2)
            idle_rss_mb = read_rss_mb(proc.pid)
            http_bench = bench_http_concurrency(port, total_reqs=2000, concurrency=32)
            post_load_rss_mb = read_rss_mb(proc.pid)

            prompt_lat_ms = None
            if test_prompt:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
                conn.request("POST", "/sessions", body=b'{"name":"Bench"}', headers={"Content-Type": "application/json"})
                sess = json.loads(conn.getresponse().read().decode())
                sid = sess["id"]
                lats = []
                for _ in range(10):
                    t0 = time.perf_counter()
                    conn.request(
                        "POST",
                        f"/sessions/{sid}/prompt",
                        body=b'{"message":"settlement merchant alpha"}',
                        headers={"Content-Type": "application/json"},
                    )
                    resp = conn.getresponse()
                    _ = resp.read()
                    assert resp.status == 200
                    lats.append((time.perf_counter() - t0) * 1000.0)
                conn.close()
                prompt_lat_ms = round(statistics.median(lats), 2)

            return {
                "boot_ms": boot_ms,
                "idle_rss_mb": idle_rss_mb,
                "post_load_rss_mb": post_load_rss_mb,
                "http_concurrency": http_bench,
                "prompt_median_ms": prompt_lat_ms,
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def verify_rust_browser_and_transport() -> dict:
    port = free_port()
    with tempfile.TemporaryDirectory(prefix="xg-rust-ui-") as td:
        db = os.path.join(td, "ui.db")
        subprocess.run([str(RUST_BIN), "bench-fts", db, "500", "settlement", "1"], cwd=str(REPO), check=True, capture_output=True)
        proc = subprocess.Popen(
            [str(RUST_BIN), "serve", "--port", str(port), "--cwd", str(REPO), "--db", db, "--web-dir", str(ASTRYX_DIST)],
            cwd=str(REPO),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_health(port)
            # Transport & security checks
            assets_dir = ASTRYX_DIST / "assets"
            main_js = next(f.name for f in assets_dir.iterdir() if f.name.startswith("index-") and f.name.endswith(".js"))
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
            conn.request("GET", f"/assets/{main_js}", headers={"Accept-Encoding": "br, gzip"})
            r_br = conn.getresponse()
            br_bytes = len(r_br.read())
            br_etag = r_br.getheader("ETag")
            br_enc = r_br.getheader("Content-Encoding")

            conn.request("GET", f"/assets/{main_js}", headers={"Accept-Encoding": "br, gzip", "If-None-Match": br_etag or ""})
            r_304 = conn.getresponse()
            _ = r_304.read()

            conn.request("GET", "/files/download?path=../etc/passwd")
            r_trav = conn.getresponse()
            _ = r_trav.read()

            conn.request("GET", "/files/download?path=.env")
            r_env = conn.getresponse()
            _ = r_env.read()

            conn.request("POST", "/memories/inbox", body=b'{"topic_hint":"arch","statement":"Rust Ultra + Meta Astryx 1:1 parity"}', headers={"Content-Type": "application/json"})
            _ = conn.getresponse().read()
            conn.request("POST", "/memories/consolidate", body=b"{}", headers={"Content-Type": "application/json"})
            _ = conn.getresponse().read()
            conn.close()

            console_errors = []
            page_errors = []
            failed_requests = []
            with sync_playwright() as p:
                browser = p.chromium.launch(headless=True)
                page = browser.new_page(viewport={"width": 1280, "height": 800})
                page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
                page.on("pageerror", lambda e: page_errors.append(str(e)))
                page.on("requestfailed", lambda r: failed_requests.append(f"{r.url}: {r.failure}"))

                page.goto(f"http://127.0.0.1:{port}/", wait_until="networkidle")
                page.wait_for_selector("text=你好，我是 XGbot", timeout=10000)

                # Interactive Demo + HITL approval + CAS rollout card
                page.get_by_text("体验工具调用与交互卡片").first.click()
                page.wait_for_selector("text=等待人工审批", timeout=8000)
                page.get_by_role("button", name="允许本次").click()
                page.wait_for_selector("text=灰度批处理与超时模拟", timeout=8000)
                page.get_by_text("12 个/批（4 批）").first.click()
                page.wait_for_selector("text=/rev\\.[1-9]/", timeout=8000)
                page.wait_for_timeout(300)
                page.screenshot(path=str(OUT_DIR / "rust_astryx_demo.png"))

                # Open Profile Drawer -> verify engine = rust-ultra-1.100
                page.get_by_role("button", name="XGbot ▾").click()
                page.wait_for_selector("text=rust-ultra-1.100", timeout=8000)
                page.wait_for_timeout(400)
                page.screenshot(path=str(OUT_DIR / "rust_astryx_profile.png"))
                page.get_by_role("button", name="关闭智能体面板").click()

                # Global Search Ctrl+K -> FTS5
                page.keyboard.press("Control+k")
                page.wait_for_selector("text=搜索聊天与代码", timeout=8000)
                page.get_by_role("button", name="检索").click()
                page.wait_for_selector("text=merchant alpha", timeout=8000)
                page.keyboard.press("Escape")

                # Settings Ctrl+, -> Shell check cat .env -> block
                page.keyboard.press("Control+,")
                page.wait_for_selector("text=XGbot 设置", timeout=8000)
                page.get_by_role("radio", name="权限策略").click()
                page.get_by_role("button", name="立即预检").click()
                page.wait_for_selector("text=命中受保护凭证存储：是", timeout=8000)
                browser.close()

            return {
                "transport": {
                    "br_status": r_br.status,
                    "br_encoding": br_enc,
                    "br_bytes": br_bytes,
                    "etag_304_status": r_304.status,
                    "traversal_blocked": r_trav.status,
                    "dotenv_blocked": r_env.status,
                },
                "browser": {
                    "ok": len(console_errors) == 0 and len(page_errors) == 0 and len(failed_requests) == 0,
                    "console_errors": console_errors,
                    "page_errors": page_errors,
                    "failed_requests": failed_requests,
                },
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def main():
    report = {
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "binaries": {
            "go_bytes": GO_BIN.stat().st_size,
            "blood_bytes": BLOOD_BIN.stat().st_size,
            "rust_bytes": RUST_BIN.stat().st_size,
        },
        "formal_verify": run_json_cmd([str(RUST_BIN), "verify"]),
    }

    print("[1/6] Cold startup (7 runs each)...")
    report["cold_startup"] = {
        "go": bench_cold_startup(lambda p, td: [str(GO_BIN), "--port", str(p), "--cwd", td]),
        "blood": bench_cold_startup(lambda p, td: [str(BLOOD_BIN), "serve", "--port", str(p), "--cwd", td, "--db", os.path.join(td, "b.db"), "--web-dir", str(ASTRYX_DIST)]),
        "rust": bench_cold_startup(lambda p, td: [str(RUST_BIN), "serve", "--port", str(p), "--cwd", td, "--db", os.path.join(td, "r.db"), "--web-dir", str(ASTRYX_DIST)]),
    }

    print("[2/6] Transcript search scaling (100 / 1,000 / 5,000 / 10,000 / 50,000 turns)...")
    scaling = []
    for n_docs, go_iters, fts_iters in [(100, 40, 1000), (1000, 25, 1000), (5000, 10, 500), (10000, 8, 500), (50000, 5, 200)]:
        go_r = run_json_cmd([str(GO_BENCH), "transcripts", str(n_docs), "settlement merchant alpha", str(go_iters)])
        with tempfile.TemporaryDirectory(prefix="xg-3fts-") as td:
            b_db = os.path.join(td, "b.db")
            r_db = os.path.join(td, "r.db")
            blood_r = run_json_cmd([str(BLOOD_BIN), "bench-fts", b_db, str(n_docs), "settlement merchant alpha", str(max(50, fts_iters // 5))])
            rust_r = run_json_cmd([str(RUST_BIN), "bench-fts", r_db, str(n_docs), "settlement merchant alpha", str(fts_iters)])
        scaling.append({
            "docs": n_docs,
            "go_us": go_r["query_avg_us"],
            "blood_us": blood_r["query_avg_us"],
            "rust_us": rust_r["query_avg_us"],
            "rust_vs_go_x": round(go_r["query_avg_us"] / max(1, rust_r["query_avg_us"]), 1),
            "rust_vs_blood_x": round(blood_r["query_avg_us"] / max(1, rust_r["query_avg_us"]), 1),
        })
    report["transcript_scaling"] = scaling

    print("[3/6] Hot loops: 50,000x Secret Redaction & SSE JSON Parsing...")
    go_red = run_json_cmd([str(GO_BENCH), "redact", "50000"])
    bl_red = run_json_cmd([str(BLOOD_BIN), "bench-redact", "50000"])
    ru_red = run_json_cmd([str(RUST_BIN), "bench-redact", "50000"])
    assert go_red["checksum"] == bl_red["checksum"] == ru_red["checksum"]

    go_sse = run_json_cmd([str(GO_BENCH), "sse", "50000"])
    bl_sse = run_json_cmd([str(BLOOD_BIN), "bench-sse", "50000"])
    ru_sse = run_json_cmd([str(RUST_BIN), "bench-sse", "50000"])
    assert go_sse["checksum"] == bl_sse["checksum"] == ru_sse["checksum"]

    report["hot_loops"] = {
        "redact_50k": {
            "go_us": go_red["elapsed_us"],
            "blood_us": bl_red["elapsed_us"],
            "rust_us": ru_red["elapsed_us"],
            "rust_vs_go_x": round(go_red["elapsed_us"] / max(1, ru_red["elapsed_us"]), 2),
            "rust_vs_blood_x": round(bl_red["elapsed_us"] / max(1, ru_red["elapsed_us"]), 2),
        },
        "sse_50k": {
            "go_us": go_sse["elapsed_us"],
            "blood_us": bl_sse["elapsed_us"],
            "rust_us": ru_sse["elapsed_us"],
            "rust_vs_go_x": round(go_sse["elapsed_us"] / max(1, ru_sse["elapsed_us"]), 2),
            "rust_vs_blood_x": round(bl_sse["elapsed_us"] / max(1, ru_sse["elapsed_us"]), 2),
        },
    }

    print("[4/6] Workspace grep & find on real /internal (median of 5 runs)...")
    go_g = statistics.median([run_json_cmd([str(GO_BENCH), "grep", "RedactSecrets", str(REPO / "internal")])["elapsed_us"] for _ in range(5)])
    bl_g = statistics.median([run_json_cmd([str(BLOOD_BIN), "grep", "RedactSecrets", str(REPO / "internal"), "500"])["elapsed_us"] for _ in range(5)])
    ru_g = statistics.median([run_json_cmd([str(RUST_BIN), "grep", "RedactSecrets", str(REPO / "internal"), "500"])["elapsed_us"] for _ in range(5)])

    go_f = statistics.median([run_json_cmd([str(GO_BENCH), "find", str(REPO / "internal"), "*.go"])["elapsed_us"] for _ in range(5)])
    bl_f = statistics.median([run_json_cmd([str(BLOOD_BIN), "find", str(REPO / "internal"), ".go"])["elapsed_us"] for _ in range(5)])
    ru_f = statistics.median([run_json_cmd([str(RUST_BIN), "find", str(REPO / "internal"), ".go"])["elapsed_us"] for _ in range(5)])
    report["workspace_tools"] = {
        "grep_internal": {
            "go_us": go_g,
            "blood_us": bl_g,
            "rust_us": ru_g,
            "rust_vs_go_x": round(go_g / max(1, ru_g), 2),
            "rust_vs_blood_x": round(bl_g / max(1, ru_g), 2),
        },
        "find_internal": {
            "go_us": go_f,
            "blood_us": bl_f,
            "rust_us": ru_f,
            "rust_vs_go_x": round(go_f / max(1, ru_f), 2),
            "rust_vs_blood_x": round(bl_f / max(1, ru_f), 2),
        },
    }

    print("[5/6] Live server RSS, HTTP concurrency & end-to-end prompt latency...")
    report["servers"] = {
        "go": bench_server_full("go", lambda p, td, _db: [str(GO_BIN), "--port", str(p), "--cwd", td], test_prompt=False),
        "blood": bench_server_full("blood", lambda p, td, db: [str(BLOOD_BIN), "serve", "--port", str(p), "--cwd", str(REPO), "--db", db, "--web-dir", str(ASTRYX_DIST)], test_prompt=True),
        "rust": bench_server_full("rust", lambda p, td, db: [str(RUST_BIN), "serve", "--port", str(p), "--cwd", str(REPO), "--db", db, "--web-dir", str(ASTRYX_DIST)], test_prompt=True),
    }

    print("[6/6] Rust Ultra + Meta Astryx transport, security & headless Chromium E2E...")
    report["rust_e2e"] = verify_rust_browser_and_transport()

    out_path = OUT_DIR / "go_blood_rust_3way_report.json"
    out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
    print("\n=== 3-WAY SUMMARY ===")
    print(json.dumps(report, indent=2, ensure_ascii=False))
    if not report["rust_e2e"]["browser"]["ok"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
