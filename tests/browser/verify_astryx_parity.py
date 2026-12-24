#!/usr/bin/env python3
"""
End-to-end Playwright Chromium verification of Go-aligned Meta Astryx + Blood Workbench.
Tests every Go-parity screen, drawer, dialog, HITL approval flow, CAS interactive card,
FTS5 + SIMD Grep search, shell classifier, two-stage memory, and mobile 390px layout.
"""
import json
import urllib.request
from pathlib import Path
from playwright.sync_api import sync_playwright

BASE = "http://127.0.0.1:3000"
OUT_DIR = Path(
    "/home/antigravity/.gemini/jetski/brain/v1/default/jetski_remote_agents_3p_devbox/4e33241a-bb12-4b42-b4a9-df4c526dc626/compare_blood_out"
)
OUT_DIR.mkdir(parents=True, exist_ok=True)


def api_post(path: str, payload: dict | None = None):
    data = json.dumps(payload or {}).encode("utf-8")
    req = urllib.request.Request(
        f"{BASE}{path}",
        data=data,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))


def main():
    # Seed rich preview state (memory + cron schedule)
    api_post("/memories/inbox", {"topic_hint": "architecture", "statement": "XGbot Blood 0.0.22 零 GC + Meta Astryx 1:1 功能对齐"})
    api_post("/memories/consolidate")
    api_post("/schedules", {"name": "工作日代码审计早报", "cron": "0 9 * * 1-5", "prompt": "汇总代码变更与 SHA-256 审计链状态"})

    console_errors = []
    page_errors = []
    failed_requests = []

    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True)
        ctx = browser.new_context(viewport={"width": 1280, "height": 800})
        page = ctx.new_page()
        page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
        page.on("pageerror", lambda e: page_errors.append(str(e)))
        page.on("requestfailed", lambda r: failed_requests.append(f"{r.url}: {r.failure}"))

        # 1. Load Welcome Stage (Go #welcome parity)
        page.goto(f"{BASE}/", wait_until="networkidle")
        page.wait_for_selector("text=你好，我是 XGbot", timeout=10000)
        page.wait_for_selector("text=体验工具调用与交互卡片", timeout=10000)
        page.wait_for_timeout(300)
        page.screenshot(path=str(OUT_DIR / "parity_desktop_welcome.png"))

        # 2. Interactive Demo Playback + Live HITL Approval + Linked Astryx Rollout Card (CAS)
        page.get_by_text("体验工具调用与交互卡片").first.click()
        page.wait_for_selector("text=等待人工审批", timeout=8000)
        page.get_by_role("button", name="允许本次").click()
        page.wait_for_selector("text=灰度批处理与超时模拟", timeout=8000)
        # Click 12 个/批 comparison bar to verify linked state + Blood CAS persistence
        page.get_by_text("12 个/批（4 批）").first.click()
        page.wait_for_selector("text=/rev\\.[1-9]/", timeout=8000)
        page.wait_for_timeout(300)
        page.screenshot(path=str(OUT_DIR / "parity_desktop_demo_rollout.png"))

        # 3. Right Bot Profile Drawer (Tasks / Topics / Permissions / Identity)
        page.get_by_role("button", name="XGbot ▾").click()
        page.wait_for_selector("text=新建任务会话", timeout=8000)
        page.wait_for_selector("text=工作日代码审计早报", timeout=8000)
        page.wait_for_timeout(450)
        page.screenshot(path=str(OUT_DIR / "parity_desktop_profile_drawer.png"))
        page.get_by_role("radio", name="权限").click()
        page.wait_for_selector("text=SHA-256 防篡改审计链", timeout=8000)
        page.get_by_role("button", name="关闭智能体面板").click()
        page.wait_for_timeout(200)

        # 4. Left History Drawer (Go aside#sidebar parity)
        page.get_by_role("button", name="历史").click()
        page.wait_for_selector("text=历史聊天", timeout=8000)
        page.get_by_role("button", name="收起侧栏").click()
        page.wait_for_timeout(200)

        # 5. Global Search Dialog (Ctrl+K): FTS5 + SIMD Grep
        page.keyboard.press("Control+k")
        page.wait_for_selector("text=搜索聊天与代码", timeout=8000)
        page.get_by_role("button", name="检索").click()
        page.wait_for_selector("text=merchant alpha", timeout=8000)
        page.keyboard.press("Escape")
        page.wait_for_timeout(200)

        # 6. Settings Dialog (Ctrl+,): Shell classifier test + Memory + Gothic Dark theme
        page.keyboard.press("Control+,")
        page.wait_for_selector("text=XGbot 设置", timeout=8000)
        page.get_by_role("button", name="切换 Gothic 深色").click()
        page.get_by_role("radio", name="权限策略").click()
        page.get_by_role("button", name="立即预检").click()
        page.wait_for_selector("text=命中受保护凭证存储：是", timeout=8000)
        page.wait_for_timeout(300)
        page.screenshot(path=str(OUT_DIR / "parity_desktop_settings_gothic.png"))
        page.get_by_role("radio", name="长期记忆").click()
        page.wait_for_selector("text=1:1 功能对齐", timeout=8000)
        page.keyboard.press("Escape")

        # 7. Mobile 390x844 layout check
        m_ctx = browser.new_context(viewport={"width": 390, "height": 844})
        m_page = m_ctx.new_page()
        m_page.on("console", lambda m: console_errors.append(f"[mobile] {m.text}") if m.type == "error" else None)
        m_page.on("pageerror", lambda e: page_errors.append(f"[mobile] {e}"))
        m_page.goto(f"{BASE}/", wait_until="networkidle")
        m_page.wait_for_selector("text=你好，我是 XGbot", timeout=10000)
        m_page.wait_for_timeout(300)
        m_page.screenshot(path=str(OUT_DIR / "parity_mobile390.png"))
        m_ctx.close()
        browser.close()

    result = {
        "ok": len(console_errors) == 0 and len(page_errors) == 0 and len(failed_requests) == 0,
        "console_errors": console_errors,
        "page_errors": page_errors,
        "failed_requests": failed_requests,
    }
    print(json.dumps(result, indent=2, ensure_ascii=False))
    if not result["ok"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
