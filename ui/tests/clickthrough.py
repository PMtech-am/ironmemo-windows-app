"""Click-through of the built UI with the mocked IPC (gate G4).

1. Builds the production bundle (ui/dist) and checks it does NOT contain the dev-mock marker.
2. Builds the mock bundle (`vite build --mode mock`) into D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-mock-dist and
   checks it DOES contain the marker.
3. Serves the mock bundle on 127.0.0.1 (random port, the shell's CSP header) from a child process.
4. Walks every screen in headless Chromium (Tauri's frozen Object.prototype emulated; waits use selectors
   because the CSP forbids eval), saves screenshots to
   D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-shots, and fails on any console error or warning, page error or
   request to a host other than 127.0.0.1.
5. Stops the server through its saved process handle and prints "UI CLICKTHROUGH OK".

Run from the worktree root: python -I ui/tests/clickthrough.py
"""

from __future__ import annotations

import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import time
import urllib.parse

from playwright.sync_api import Page, sync_playwright

ROOT = pathlib.Path(__file__).resolve().parents[2]
UI = ROOT / "ui"
TEMP = pathlib.Path(os.environ.get("IRONMEMO_TEMP", r"D:\CLAUDE PROJECT\Temp\ironmemo-win"))
MOCK_DIST = TEMP / "ui-mock-dist"
SHOTS = TEMP / "ui-shots"
MARKER = "IRONMEMO_DEV_MOCK"
# The shell's CSP (tauri.conf.json) with the IPC origins replaced by 'self' for the HTTP server.
CSP = (
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; "
    "font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'none'; "
    "frame-ancestors 'none'"
)
SERVER = r"""
import functools, http.server, sys
port, root, csp = int(sys.argv[1]), sys.argv[2], sys.argv[3]
class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml",
                      ".png": "image/png", ".json": "application/json", ".ico": "image/x-icon", "": "application/octet-stream"}
    def end_headers(self):
        self.send_header("Content-Security-Policy", csp)
        self.send_header("Cache-Control", "no-store")
        super().end_headers()
    def log_message(self, *args):
        pass
http.server.ThreadingHTTPServer(("127.0.0.1", port), functools.partial(Handler, directory=root)).serve_forever()
"""

failures: list[str] = []
problems: list[str] = []
external: list[str] = []
shots: list[str] = []


def check(condition: bool, message: str) -> None:
    if not condition:
        failures.append(message)
        print(f"  FAIL: {message}")


def npm_build(*extra: str) -> None:
    npm = shutil.which("npm.cmd") or shutil.which("npm")
    if not npm:
        raise SystemExit("npm not found on PATH")
    env = dict(os.environ)
    env.setdefault("npm_config_cache", str(TEMP / "npm-cache"))
    cmd = [npm, "--prefix", str(UI), "run", "build"]
    if extra:
        cmd += ["--", *extra]
    result = subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace")
    if result.returncode != 0:
        print(result.stdout[-4000:])
        print(result.stderr[-4000:])
        raise SystemExit(f"build failed: {' '.join(extra) or 'production'}")


def bundle_has_marker(dist: pathlib.Path) -> bool:
    return any(MARKER in js.read_text(encoding="utf-8", errors="replace") for js in (dist / "assets").glob("*.js"))


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_port(port: int, proc: subprocess.Popen, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise SystemExit("the HTTP server exited early")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.1)
    raise SystemExit("the HTTP server did not start")


def watch(page: Page, name: str) -> None:
    def on_console(msg) -> None:
        if msg.type in ("error", "warning"):
            problems.append(f"[{name}] console.{msg.type}: {msg.text}")

    def on_request(request) -> None:
        url = request.url
        if url.startswith(("data:", "blob:")):
            return
        host = urllib.parse.urlsplit(url).hostname
        if host != "127.0.0.1":
            external.append(f"[{name}] {url}")

    page.on("console", on_console)
    page.on("pageerror", lambda err: problems.append(f"[{name}] pageerror: {err}"))
    page.on("request", on_request)


def shot(page: Page, name: str, transparent: bool = False) -> None:
    path = SHOTS / f"{len(shots) + 1:02d}-{name}.png"
    page.screenshot(path=str(path), omit_background=transparent)
    shots.append(path.name)


def vu_width(page: Page, tone: str) -> float:
    style = page.eval_on_selector(f'[data-testid="vu-{tone}"] i', "e => e.style.width")
    return float(str(style).rstrip("%") or 0)


def timer_seconds(page: Page) -> int:
    h, m, s = (int(x) for x in page.inner_text(".timer").strip().split(":"))
    return h * 3600 + m * 60 + s


def toast_gone(page: Page) -> None:
    page.wait_for_selector("#toast", state="detached", timeout=8000)


def walk_main(page: Page, base: str) -> None:
    print("main window: record tab")
    page.goto(f"{base}/index.html")
    page.wait_for_selector("#recBtn", timeout=15000)
    page.wait_for_timeout(400)
    app = page.locator(".app").bounding_box()
    check(app is not None and round(app["width"]) == 360 and round(app["height"]) == 520, f"window is 360x520: {app}")
    rec = page.locator("#recBtn").bounding_box()
    check(rec is not None and app is not None and rec["y"] + rec["height"] <= app["y"] + app["height"], "record button visible without scrolling")
    check(page.locator("#recBtn").is_disabled(), "record button disabled until consent")
    check(page.locator(".row").count() >= 3, "source list shows playing apps and the whole PC")
    check(page.locator("text=Весь звук ПК").count() >= 1, "whole-PC source present")
    shot(page, "idle-record-tab")

    page.click("#showAll")
    page.wait_for_timeout(150)
    check(page.locator(".row").count() >= 8, "show all apps expands the list")
    page.click("#showAll")

    page.select_option("#micSel", "mic-airpods")
    page.wait_for_selector(".banner.warn", timeout=3000)
    check("HFP" in page.inner_text(".banner.warn"), "Bluetooth warning text")
    shot(page, "bluetooth-warning")
    page.get_by_role("button", name="Встроенный микрофон").click()
    page.wait_for_timeout(150)
    check(page.locator(".banner.warn").count() == 0, "built-in microphone clears the Bluetooth warning")
    check(page.input_value("#micSel") == "mic-realtek", "built-in microphone selected")

    page.check("#consent")
    check(page.locator("#recBtn").is_enabled(), "record button enabled after consent")
    page.click("#copyNotice")
    page.wait_for_selector("#toast", timeout=3000)
    check("скопирован" in page.inner_text("#toast"), "notice copied toast")
    check("copy_consent_notice" in page.evaluate("window.__IRONMEMO_MOCK__.calls"), "copy_consent_notice invoked")
    shot(page, "consent-checked")

    print("main window: recording")
    page.click("#recBtn")
    page.wait_for_selector(".timer", timeout=5000)
    page.wait_for_timeout(1500)
    first = (vu_width(page, "me"), vu_width(page, "them"))
    page.wait_for_timeout(400)
    second = (vu_width(page, "me"), vu_width(page, "them"))
    check(first[0] > 0 and second[0] > 0 and first[0] != second[0], f"'Me' meter moves: {first[0]} -> {second[0]}")
    check(first[1] > 0 and second[1] > 0 and first[1] != second[1], f"'Others' meter moves: {first[1]} -> {second[1]}")
    check("Идёт запись" in page.inner_text("#recStatus"), "recording status line")
    page.click("#bmBtn")
    page.wait_for_timeout(400)
    check("(1)" in page.inner_text("#bmBtn"), "bookmark counter")
    shot(page, "recording-two-vu-meters")

    page.evaluate("window.__IRONMEMO_MOCK__.raise('sourceSilentWhilePlaying')")
    page.wait_for_selector(".banner.warn", timeout=3000)
    shot(page, "silence-warning-switch")
    page.locator(".banner.warn").get_by_role("button", name="Весь звук ПК").click()
    page.wait_for_selector('#recStatus:has-text("Весь звук ПК")', timeout=3000)
    check(page.locator(".banner.warn").count() == 0, "switching to the whole PC clears the warning")

    page.click("#pauseBtn")
    page.wait_for_selector('#recStatus:has-text("Пауза")', timeout=3000)
    shot(page, "paused")
    page.click("#pauseBtn")
    page.wait_for_selector('#recStatus:has-text("Идёт запись")', timeout=3000)

    deadline = time.monotonic() + 15
    while timer_seconds(page) < 7 and time.monotonic() < deadline:
        page.wait_for_timeout(250)
    page.click("#stopBtn")
    page.wait_for_selector('[data-testid="saved-card"]', timeout=5000)
    page.wait_for_timeout(300)
    check("Запись сохранена" in page.inner_text('[data-testid="saved-card"]'), "after-stop card")
    shot(page, "after-stop")

    page.fill("#titleInput", "Созвон с поставщиком")
    page.press("#titleInput", "Enter")
    page.wait_for_selector('#toast:has-text("Название сохранено")', timeout=3000)
    page.click("#uploadBtn")
    page.wait_for_selector("text=Отправить всё равно", timeout=3000)
    shot(page, "after-stop-low-speech-confirm")
    page.get_by_role("button", name="Отправить всё равно").click()
    page.wait_for_selector('[data-testid="saved-card"] .pill.ok', timeout=8000)
    check("Загружено" in page.inner_text('[data-testid="saved-card"]'), "upload finished")

    print("main window: history and settings")
    page.click('[data-tab="history"]')
    page.wait_for_selector(".hitem", timeout=3000)
    page.wait_for_timeout(200)
    check(page.locator(".hitem").count() >= 5, "history lists the new recording")
    check(page.locator(".hitem").first.inner_text().find("Созвон с поставщиком") >= 0, "renamed recording on top")
    toast_gone(page)
    shot(page, "history")
    page.locator(".hitem").nth(1).locator(".btn.icon").click()
    page.wait_for_selector(".menu", timeout=2000)
    shot(page, "history-row-menu")
    page.locator(".hitem").nth(1).locator(".btn.icon").click()

    page.click('[data-tab="settings"]')
    page.wait_for_selector(".settings", timeout=3000)
    page.wait_for_timeout(200)
    check(page.locator('input[role="switch"]').count() == 4, "settings switches")
    toast_gone(page)
    shot(page, "settings")
    page.click("#diagBtn")
    page.wait_for_selector('#toast:has-text("ironmemo-diagnostics")', timeout=3000)
    page.eval_on_selector("#view", "e => { e.scrollTop = e.scrollHeight; }")
    page.wait_for_timeout(200)
    shot(page, "settings-bottom")
    page.eval_on_selector("#view", "e => { e.scrollTop = 0; }")
    toast_gone(page)
    page.select_option("#langSel", "en")
    page.wait_for_selector('[data-tab="settings"]:has-text("Settings")', timeout=3000)
    page.wait_for_timeout(200)
    shot(page, "settings-english")


def walk_onboarding(page: Page, base: str) -> None:
    print("main window: onboarding")
    page.goto(f"{base}/index.html?scenario=first-run")
    page.wait_for_selector('#onb [data-method="browser"]', timeout=15000)
    page.wait_for_timeout(300)
    shot(page, "onboarding-1-sign-in")
    page.click('#onb [data-method="browser"]')
    page.wait_for_selector("#onbMic", timeout=6000)
    page.click("#onbMic")
    page.wait_for_timeout(2000)
    check(vu_width(page, "me") > 0, "'Me' meter moves during the microphone test")
    page.wait_for_selector('#onbStatus:has-text("✓")', timeout=9000)
    page.click("#onbClip")
    page.wait_for_timeout(1200)
    check(vu_width(page, "them") > 0, "'Others' meter moves during the capture test")
    page.wait_for_selector('#onbStatus2:has-text("✓")', timeout=6000)
    shot(page, "onboarding-2-sound-check")
    page.click("#onbNext2")
    page.wait_for_selector("#onbOk", timeout=3000)
    check(page.locator("#onbDone").is_disabled(), "Done disabled until consent is acknowledged")
    page.check("#onbOk")
    shot(page, "onboarding-3-consent")
    page.click("#onbDone")
    page.wait_for_selector("#onb", state="detached", timeout=3000)
    check(page.locator("#recBtn").count() == 1, "onboarding ends on the record tab")


def walk_indicator(page: Page, base: str) -> None:
    print("indicator window")
    page.set_viewport_size({"width": 180, "height": 36})
    page.goto(f"{base}/indicator.html")
    page.wait_for_selector("#indT", timeout=15000)
    page.wait_for_timeout(1300)
    check(page.title() == "IronMemo indicator", f"indicator title: {page.title()}")
    check(page.inner_text("#indT").startswith("00:12:"), f"indicator timer: {page.inner_text('#indT')}")
    check(page.inner_text("#indS") == "Zoom", "indicator source label")
    shot(page, "indicator", transparent=True)
    page.hover(".pill")
    page.wait_for_timeout(200)
    check(page.locator("#indStop").is_visible(), "indicator buttons on hover")
    shot(page, "indicator-hover-buttons", transparent=True)
    page.click("#indPause")
    page.wait_for_selector(".pill .dot.paused", timeout=3000)
    page.click("#indPause")
    page.click("#indMin")
    page.wait_for_timeout(200)
    check(page.title() == "IronMemo indicator dot", f"dot mode signalled through the title: {page.title()}")
    page.set_viewport_size({"width": 24, "height": 24})
    page.wait_for_timeout(200)
    shot(page, "indicator-dot", transparent=True)
    page.click(".dotonly")
    page.wait_for_timeout(200)
    check(page.title() == "IronMemo indicator", "click on the dot restores the pill")


def walk_no_engine(page: Page, base: str) -> None:
    print("main window: build without the audio engine")
    page.set_viewport_size({"width": 360, "height": 520})
    page.goto(f"{base}/index.html?scenario=no-engine")
    page.wait_for_selector(".banner.info", timeout=15000)
    page.wait_for_timeout(300)
    check("Аудиодвижок не подключён" in page.inner_text(".banner.info"), "engine-not-linked banner")
    page.check("#consent")
    check(page.locator("#recBtn").is_disabled(), "no recording without the engine")
    check(page.locator(".row").count() == 0, "no fake sources without the engine")
    shot(page, "no-engine-build")
    page.click('[data-tab="history"]')
    page.wait_for_selector("text=История недоступна", timeout=3000)


def main() -> int:
    TEMP.mkdir(parents=True, exist_ok=True)
    SHOTS.mkdir(parents=True, exist_ok=True)
    for old in SHOTS.glob("*.png"):
        if re.match(r"^\d\d-[a-z0-9-]+\.png$", old.name):
            old.unlink()

    print("building the production bundle")
    npm_build()
    check(not bundle_has_marker(UI / "dist"), f"production ui/dist/assets/*.js must not contain {MARKER}")
    print("building the mock bundle")
    npm_build("--mode", "mock", "--outDir", str(MOCK_DIST), "--emptyOutDir")
    check(bundle_has_marker(MOCK_DIST), f"mock bundle must contain {MARKER}")

    port = free_port()
    server = subprocess.Popen([sys.executable, "-I", "-c", SERVER, str(port), str(MOCK_DIST), CSP])
    try:
        wait_for_port(port, server)
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            try:
                context = browser.new_context(viewport={"width": 360, "height": 520}, device_scale_factor=2, locale="ru-RU")
                context.add_init_script("Object.freeze(Object.prototype)")
                for name, walk in (("main", walk_main), ("onboarding", walk_onboarding), ("indicator", walk_indicator), ("no-engine", walk_no_engine)):
                    page = context.new_page()
                    watch(page, name)
                    try:
                        walk(page, base)
                    except Exception as err:  # noqa: BLE001 - report every walk, then fail
                        failures.append(f"{name}: {type(err).__name__}: {str(err).splitlines()[0]}")
                        print(f"  FAIL: {failures[-1]}")
                        page.screenshot(path=str(TEMP / f"clickthrough-failure-{name}.png"))
                    finally:
                        page.close()
            finally:
                browser.close()
    finally:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait(timeout=10)

    print(f"screenshots={len(shots)} dir={SHOTS}")
    for name in shots:
        print(f"  {name}")
    print(f"console_problems={len(problems)}")
    for line in problems:
        print(f"  {line}")
    print(f"external_requests={len(external)}")
    for line in external:
        print(f"  {line}")
    print(f"failed_checks={len(failures)}")
    if failures or problems or external:
        print("UI CLICKTHROUGH FAILED")
        return 1
    print("UI CLICKTHROUGH OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
