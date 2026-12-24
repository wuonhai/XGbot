#!/usr/bin/env python3
"""
Reproducible head-to-head benchmark & E2E verification suite:
  Latest Go XGbot (main d76d2b5) vs Blood 0.0.22 Zero-GC + Meta Astryx Workbench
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
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO = Path("/home/antigravity/wuonhai/XGbot")
ARTIFACT_DIR = Path(
    "/home/antigravity/.gemini/jetski/brain/v1/default/jetski_remote_agents_3p_devbox/4e33241a-bb12-4b42-b4a9-df4c526dc626"
)
OUT_DIR = ARTIFACT_DIR / "compare_blood_out"
OUT_DIR.mkdir(parents=True, exist_ok=True)

GO_BIN = ARTIFACT_DIR / "scratch" / "xgbot-go-main"
GO_BENCH = ARTIFACT_DIR / "scratch" / "bench-go"
BLOOD_BIN = REPO / "blood" / "xgbot-blood-stripped"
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
                    kb = int(line.split()[1])
                    return round(kb / 1024.0, 2)
    except Exception:
        pass
    return -1.0


def run_json_cmd(cmd: list[str], cwd: Path = REPO) -> dict:
    proc = subprocess.run(cmd, cwd=str(cwd), capture_output=True, text=True, check=True)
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
            time.sleep(0.002)
    raise RuntimeError(f"server on port {port} did not become healthy in {timeout_s}s")


def bench_cold_startup(cmd_fn, runs: int = 7) -> dict:
    samples = []
    for _ in range(runs):
        port = free_port()
        with tempfile.TemporaryDirectory(prefix="xg-boot-") as td:
            cmd = cmd_fn(port, td)
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=str(REPO))
            try:
                ms = wait_health(port)
                samples.append(round(ms, 2))
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
    return {
        "runs": runs,
        "samples_ms": samples,
        "median_ms": round(statistics.median(samples), 2),
        "min_ms": min(samples),
        "max_ms": max(samples),
    }


def bench_http_concurrency(port: int, total_reqs: int = 2000, concurrency: int = 32) -> dict:
    latencies_ms = []
    errors = 0

    def worker(n: int):
        nonlocal errors
        local_lats = []
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
        for _ in range(n):
            t0 = time.perf_counter()
            try:
                conn.request("GET", "/health")
                resp = conn.getresponse()
                _ = resp.read()
                if resp.status != 200:
                    errors += 1
                local_lats.append((time.perf_counter() - t0) * 1000.0)
            except Exception:
                errors += 1
                try:
                    conn.close()
                except Exception:
                    pass
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
        conn.close()
        return local_lats

    per_worker = total_reqs // concurrency
    t_start = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as ex:
        futs = [ex.submit(worker, per_worker) for _ in range(concurrency)]
        for f in futs:
            latencies_ms.extend(f.result())
    elapsed = time.perf_counter() - t_start
    latencies_ms.sort()
    p50 = latencies_ms[int(len(latencies_ms) * 0.50)] if latencies_ms else 0.0
    p95 = latencies_ms[int(len(latencies_ms) * 0.95)] if latencies_ms else 0.0
    p99 = latencies_ms[int(len(latencies_ms) * 0.99)] if latencies_ms else 0.0
    return {
        "requests": len(latencies_ms),
        "errors": errors,
        "elapsed_s": round(elapsed, 3),
        "rps": round(len(latencies_ms) / elapsed, 1) if elapsed > 0 else 0.0,
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "p99_ms": round(p99, 3),
    }


def verify_blood_http_and_browser() -> dict:
    port = free_port()
    with tempfile.TemporaryDirectory(prefix="xg-blood-live-") as td:
        db_path = os.path.join(td, "xgbot.db")
        # Pre-seed 1000 turns into the live DB so FTS5 search in the UI has rich data!
        subprocess.run(
            [str(BLOOD_BIN), "bench-fts", db_path, "1000", "settlement merchant alpha", "1"],
            cwd=str(REPO),
            check=True,
            capture_output=True,
        )

        proc = subprocess.Popen(
            [
                str(BLOOD_BIN),
                "serve",
                "--port",
                str(port),
                "--cwd",
                str(REPO),
                "--db",
                db_path,
                "--web-dir",
                str(ASTRYX_DIST),
            ],
            cwd=str(REPO),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            boot_ms = wait_health(port)
            idle_rss_mb = read_rss_mb(proc.pid)

            # 1. HTTP concurrency benchmark on Blood
            http_bench = bench_http_concurrency(port, total_reqs=2000, concurrency=32)
            post_load_rss_mb = read_rss_mb(proc.pid)

            # 2. Verify Brotli / Gzip / 304 / Security headers / Path Jail
            assets_dir = ASTRYX_DIST / "assets"
            main_js = next(f.name for f in assets_dir.iterdir() if f.name.startswith("index-") and f.name.endswith(".js"))
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5.0)
            conn.request("GET", f"/assets/{main_js}", headers={"Accept-Encoding": "br, gzip"})
            r_br = conn.getresponse()
            br_body = r_br.read()
            br_etag = r_br.getheader("ETag")
            br_enc = r_br.getheader("Content-Encoding")
            br_vary = r_br.getheader("Vary")
            br_csp = r_br.getheader("Content-Security-Policy")

            conn.request("GET", f"/assets/{main_js}", headers={"Accept-Encoding": "br, gzip", "If-None-Match": br_etag or ""})
            r_304 = conn.getresponse()
            _ = r_304.read()

            conn.request("GET", f"/assets/{main_js}", headers={"Accept-Encoding": "gzip"})
            r_gz = conn.getresponse()
            gz_body = r_gz.read()
            gz_enc = r_gz.getheader("Content-Encoding")

            conn.request("GET", "/files/download?path=../etc/passwd")
            r_trav = conn.getresponse()
            _ = r_trav.read()

            conn.request("GET", "/files/download?path=.env")
            r_env = conn.getresponse()
            _ = r_env.read()
            conn.close()

            transport_checks = {
                "asset": main_js,
                "br_status": r_br.status,
                "br_encoding": br_enc,
                "br_bytes": len(br_body),
                "br_etag": br_etag,
                "br_vary": br_vary,
                "br_has_csp": bool(br_csp and "default-src 'self'" in br_csp),
                "etag_304_status": r_304.status,
                "gz_encoding": gz_enc,
                "gz_bytes": len(gz_body),
                "traversal_blocked_status": r_trav.status,
                "dotenv_blocked_status": r_env.status,
            }

            # 3. Real Headless Chromium E2E + Visual Verification
            console_errors = []
            page_errors = []
            failed_requests = []
            asset_encodings = {}

            with sync_playwright() as p:
                browser = p.chromium.launch(headless=True)
                context = browser.new_context(viewport={"width": 1280, "height": 800})
                page = context.new_page()
                page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
                page.on("pageerror", lambda e: page_errors.append(str(e)))
                page.on("requestfailed", lambda r: failed_requests.append(f"{r.url}: {r.failure}"))
                page.on(
                    "response",
                    lambda r: asset_encodings.__setitem__(
                        r.url.split("/")[-1],
                        {"status": r.status, "encoding": r.headers.get("content-encoding", "none")},
                    )
                    if "/assets/" in r.url
                    else None,
                )

                t_nav = time.perf_counter()
                page.goto(f"http://127.0.0.1:{port}/", wait_until="networkidle")
                nav_ms = round((time.perf_counter() - t_nav) * 1000.0, 2)
                page.wait_for_selector("text=XGbot · Blood", timeout=10000)
                page.wait_for_selector("text=Zero-GC", timeout=10000)

                # Run FTS5 search in right inspector
                page.get_by_role("button", name="检索").click()
                page.wait_for_selector("text=merchant alpha", timeout=8000)

                # Send a live prompt triggering Blood SIMD grep
                composer = page.locator("textarea, [contenteditable='true']").first
                composer.click()
                composer.fill("/grep PrefixGuard")
                composer.press("Enter")
                page.wait_for_selector("text=Blood SIMD Grep", timeout=10000)
                page.wait_for_timeout(400)

                # Screenshot 1: Desktop 1280x800 Neutral Light
                page.screenshot(path=str(OUT_DIR / "blood_astryx_desktop_neutral.png"), full_page=False)

                # Switch to Gothic Dark theme + inspect SIMD Grep tab
                page.get_by_role("button", name="Gothic").click()
                page.get_by_role("radio", name="SIMD Grep").click()
                page.get_by_role("button", name="搜索").click()
                page.wait_for_selector("text=blood/sse.blood", timeout=8000)
                page.wait_for_timeout(400)

                # Screenshot 2: Desktop 1280x800 Gothic Dark
                page.screenshot(path=str(OUT_DIR / "blood_astryx_desktop_gothic.png"), full_page=False)

                # Also test Memory Tombstone + SHA-256 Audit tabs
                page.get_by_role("radio", name="SHA256 审计").click()
                page.wait_for_selector("text=SHA-256 Chain Verified", timeout=8000)

                # Measure performance timings
                perf_timing = page.evaluate(
                    """() => {
                        const nav = performance.getEntriesByType('navigation')[0];
                        const paints = Object.fromEntries(performance.getEntriesByType('paint').map(p => [p.name, Math.round(p.startTime)]));
                        const resources = performance.getEntriesByType('resource');
                        const transferBytes = resources.reduce((acc, r) => acc + (r.transferSize || 0), 0);
                        return {
                            domContentLoadedMs: nav ? Math.round(nav.domContentLoadedEventEnd) : 0,
                            loadEventMs: nav ? Math.round(nav.loadEventEnd) : 0,
                            paints,
                            transferBytes,
                        };
                    }"""
                )

                # Mobile 390x844 viewport screenshot
                mobile_ctx = browser.new_context(viewport={"width": 390, "height": 844})
                m_page = mobile_ctx.new_page()
                m_page.on("console", lambda m: console_errors.append(f"[mobile] {m.text}") if m.type == "error" else None)
                m_page.on("pageerror", lambda e: page_errors.append(f"[mobile] {e}"))
                m_page.goto(f"http://127.0.0.1:{port}/", wait_until="networkidle")
                m_page.wait_for_selector("text=XGbot · Blood", timeout=10000)
                m_page.wait_for_timeout(400)
                m_page.screenshot(path=str(OUT_DIR / "blood_astryx_mobile390.png"), full_page=False)
                mobile_ctx.close()
                browser.close()

            return {
                "boot_ms": round(boot_ms, 2),
                "idle_rss_mb": idle_rss_mb,
                "post_load_rss_mb": post_load_rss_mb,
                "http_concurrency": http_bench,
                "transport_checks": transport_checks,
                "browser": {
                    "nav_ms": nav_ms,
                    "perf": perf_timing,
                    "asset_encodings": asset_encodings,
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


def bench_go_server() -> dict:
    port = free_port()
    with tempfile.TemporaryDirectory(prefix="xg-go-live-") as td:
        proc = subprocess.Popen(
            [str(GO_BIN), "--port", str(port), "--cwd", td],
            cwd=str(REPO),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            boot_ms = wait_health(port)
            idle_rss_mb = read_rss_mb(proc.pid)
            http_bench = bench_http_concurrency(port, total_reqs=2000, concurrency=32)
            post_load_rss_mb = read_rss_mb(proc.pid)
            return {
                "boot_ms": round(boot_ms, 2),
                "idle_rss_mb": idle_rss_mb,
                "post_load_rss_mb": post_load_rss_mb,
                "http_concurrency": http_bench,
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
            "go_main_bytes": GO_BIN.stat().st_size,
            "blood_stripped_bytes": BLOOD_BIN.stat().st_size,
        },
    }

    print("[1/6] Cold startup benchmark (7 runs each)...")
    report["cold_startup"] = {
        "go": bench_cold_startup(lambda p, td: [str(GO_BIN), "--port", str(p), "--cwd", td], runs=7),
        "blood": bench_cold_startup(
            lambda p, td: [
                str(BLOOD_BIN),
                "serve",
                "--port",
                str(p),
                "--cwd",
                td,
                "--db",
                os.path.join(td, "b.db"),
                "--web-dir",
                str(ASTRYX_DIST),
            ],
            runs=7,
        ),
    }

    print("[2/6] Transcript search scaling (100 / 1,000 / 5,000 / 10,000 turns)...")
    scaling = []
    for n_docs, iters in [(100, 50), (1000, 30), (5000, 15), (10000, 10)]:
        go_res = run_json_cmd([str(GO_BENCH), "transcripts", str(n_docs), "settlement merchant alpha", str(iters)])
        with tempfile.TemporaryDirectory(prefix="xg-fts-") as td:
            db = os.path.join(td, "fts.db")
            blood_res = run_json_cmd(
                [str(BLOOD_BIN), "bench-fts", db, str(n_docs), "settlement merchant alpha", str(iters * 10)]
            )
        speedup = round(go_res["query_avg_us"] / max(1, blood_res["query_avg_us"]), 1)
        scaling.append({"docs": n_docs, "go": go_res, "blood": blood_res, "speedup_x": speedup})
    report["transcript_scaling"] = scaling

    print("[3/6] Secret redaction & SSE JSON parsing (50,000 iterations each)...")
    go_red = run_json_cmd([str(GO_BENCH), "redact", "50000"])
    bl_red = run_json_cmd([str(BLOOD_BIN), "bench-redact", "50000"])
    go_sse = run_json_cmd([str(GO_BENCH), "sse", "50000"])
    bl_sse = run_json_cmd([str(BLOOD_BIN), "bench-sse", "50000"])
    report["hot_loops"] = {
        "redact_50k": {
            "go": go_red,
            "blood": bl_red,
            "speedup_x": round(go_red["elapsed_us"] / max(1, bl_red["elapsed_us"]), 2),
        },
        "sse_50k": {
            "go": go_sse,
            "blood": bl_sse,
            "speedup_x": round(go_sse["elapsed_us"] / max(1, bl_sse["elapsed_us"]), 2),
        },
    }

    print("[4/6] Workspace grep & find on real XGbot /internal tree (median of 5 runs)...")
    go_grep_runs = [run_json_cmd([str(GO_BENCH), "grep", "RedactSecrets", str(REPO / "internal")])["elapsed_us"] for _ in range(5)]
    bl_grep_runs = [run_json_cmd([str(BLOOD_BIN), "grep", "RedactSecrets", str(REPO / "internal"), "500"])["elapsed_us"] for _ in range(5)]
    go_find_runs = [run_json_cmd([str(GO_BENCH), "find", str(REPO / "internal"), "*.go"])["elapsed_us"] for _ in range(5)]
    bl_find_runs = [run_json_cmd([str(BLOOD_BIN), "find", str(REPO / "internal"), ".go"])["elapsed_us"] for _ in range(5)]
    report["workspace_tools"] = {
        "grep_internal": {
            "go_median_us": statistics.median(go_grep_runs),
            "blood_median_us": statistics.median(bl_grep_runs),
            "speedup_x": round(statistics.median(go_grep_runs) / max(1, statistics.median(bl_grep_runs)), 2),
        },
        "find_internal": {
            "go_median_us": statistics.median(go_find_runs),
            "blood_median_us": statistics.median(bl_find_runs),
            "speedup_x": round(statistics.median(go_find_runs) / max(1, statistics.median(bl_find_runs)), 2),
        },
    }

    print("[5/6] Live Go server RSS & HTTP concurrency...")
    report["go_server"] = bench_go_server()

    print("[6/6] Live Blood server RSS, HTTP concurrency, Brotli/304/Security & Chromium Astryx UI...")
    report["blood_server_and_ui"] = verify_blood_http_and_browser()

    out_path = OUT_DIR / "go_vs_blood_report.json"
    out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
    print("\n=== SUMMARY ===")
    print(json.dumps(report, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
