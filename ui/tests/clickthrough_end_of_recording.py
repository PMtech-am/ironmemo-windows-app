"""Click-through of the end-of-recording notices and of the warning reset at a start (D103, D107), mocked IPC.

Uses the helpers of clickthrough.py (same folder): builds the mock bundle into
D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-mock-dist-end, serves it on 127.0.0.1 from a child process (stopped through
its saved handle) and checks in headless Chromium:
1. The engine stops a recording after a write error with no audio: the card says the recording was stopped by an
   error and shows the localized storage text, there is no Upload and no "deleted" toast. History shows the cause on
   the row and no Upload for it, while the failed and the saved rows keep their actions.
2. Stop before 5 s: the recording is gone, so the "too short" toast and no card.
3. A LowCredits warning that arrives after the stop does not show in the next recording.
Screenshots go to D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-shots-end. Fails on any console error or warning, page
error or request to a host other than 127.0.0.1; prints "END OF RECORDING CHECK OK" otherwise.

Run from the repository root: python -I ui/tests/clickthrough_end_of_recording.py
"""

from __future__ import annotations

import importlib.util
import pathlib
import re
import subprocess
import sys

from playwright.sync_api import Page, sync_playwright

sys.dont_write_bytecode = True  # no __pycache__ next to the tests
_spec = importlib.util.spec_from_file_location("clickthrough", pathlib.Path(__file__).with_name("clickthrough.py"))
assert _spec is not None and _spec.loader is not None
ct = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ct)

OUT = ct.TEMP / "ui-mock-dist-end"
SHOTS = ct.TEMP / "ui-shots-end"
WRITE_ERROR = "could not write the recording to disk"
STORAGE_RU = "Не удалось сохранить данные на диск."
LOW_CREDITS_RU = "Кредитов может не хватить"


def shot(page: Page, name: str) -> None:
    page.screenshot(path=str(SHOTS / f"{name}.png"))


def start_recording(page: Page) -> None:
    page.wait_for_selector("#recBtn", timeout=15000)
    page.check("#consent")
    page.click("#recBtn")
    page.wait_for_selector("#stopBtn:enabled", timeout=5000)


def walk_stop_error(page: Page, base: str) -> None:
    print("engine error before any audio was sealed")
    page.goto(f"{base}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    page.evaluate("([message, keptMs]) => window.__IRONMEMO_MOCK__.failRecording(message, keptMs)", [WRITE_ERROR, 0])
    page.wait_for_selector('[data-testid="saved-card"]', timeout=5000)
    page.wait_for_timeout(400)
    card = page.inner_text('[data-testid="saved-card"]')
    ct.check(card.startswith("Запись остановлена из-за ошибки"), f"card title for an engine error: {card.splitlines()[0]!r}")
    ct.check("Запись сохранена" not in card, "no 'Recording saved' title for an engine error")
    ct.check(page.inner_text('[data-testid="stop-error"]') == STORAGE_RU, "the banner shows the localized storage text")
    ct.check(page.get_attribute('[data-testid="stop-error"]', "title") == WRITE_ERROR, "the engine text stays in the tooltip")
    ct.check(page.locator("#uploadBtn").count() == 0, "no Upload for a recording without audio")
    ct.check(page.locator('#toast:has-text("удалена")').count() == 0, "no 'deleted' toast")
    shot(page, "stop-error-card")

    page.click('[data-tab="history"]')
    page.wait_for_selector(".hitem", timeout=3000)
    page.wait_for_timeout(200)
    row = page.locator(".hitem").first
    ct.check(STORAGE_RU in row.inner_text(), "History shows the cause on the interrupted row")
    ct.check(row.locator("[data-send]").count() + row.locator("[data-retry]").count() == 0, "History offers no Upload for it")
    ct.check(page.inner_text('[data-rec="rec-1115"] .err-text') == "network error: connection reset", "a failed row keeps its upload error")
    ct.check(page.locator('[data-retry="rec-1115"]').count() == 1, "a failed row keeps Retry")
    ct.check(page.locator('[data-send="rec-0900"]').count() == 1, "a saved row keeps Upload")
    shot(page, "stop-error-history")


def walk_too_short(page: Page, base: str) -> None:
    print("stop before 5 s")
    page.goto(f"{base}/index.html")
    start_recording(page)
    page.click("#stopBtn")
    page.wait_for_selector('#toast:has-text("Слишком короткая запись")', timeout=5000)
    page.wait_for_timeout(300)
    ct.check(page.locator('[data-testid="saved-card"]').count() == 0, "no card for a discarded recording")
    ct.check(page.locator("#recBtn").count() == 1, "back on the start screen")
    shot(page, "too-short-toast")


def walk_late_warning(page: Page, base: str) -> None:
    print("LowCredits that arrives after the stop")
    page.goto(f"{base}/index.html")
    start_recording(page)
    page.evaluate("window.__IRONMEMO_MOCK__.raise('lowCredits')")
    page.wait_for_selector(f'.banner:has-text("{LOW_CREDITS_RU}")', timeout=3000)
    page.click("#stopBtn")
    page.wait_for_selector("#recBtn, #newRec", timeout=5000)
    if page.locator("#newRec").count():
        page.click("#newRec")
    # The credits check of the finished recording answers after its idle status: a Warning event while idle.
    page.evaluate("window.__IRONMEMO_MOCK__.raise('lowCredits')")
    page.wait_for_timeout(300)
    start_recording(page)
    page.wait_for_timeout(1500)
    ct.check(page.locator(f'.banner:has-text("{LOW_CREDITS_RU}")').count() == 0, "a late LowCredits does not show in the next recording")
    shot(page, "next-recording-without-stale-warning")
    page.click("#stopBtn")


def main() -> int:
    SHOTS.mkdir(parents=True, exist_ok=True)
    for old in SHOTS.glob("*.png"):
        if re.match(r"^(stop-error|too-short|next-recording|failure)-[a-z-]+\.png$", old.name):
            old.unlink()
    print("building the mock bundle")
    ct.npm_build("--mode", "mock", "--outDir", str(OUT), "--emptyOutDir")
    ct.check(ct.bundle_has_marker(OUT), f"mock bundle must contain {ct.MARKER}")

    port = ct.free_port()
    server = subprocess.Popen([sys.executable, "-I", "-c", ct.SERVER, str(port), str(OUT), ct.CSP])
    try:
        ct.wait_for_port(port, server)
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            try:
                context = browser.new_context(viewport={"width": 360, "height": 520}, device_scale_factor=2, locale="ru-RU")
                context.add_init_script("Object.freeze(Object.prototype)")
                for name, walk in (("stop-error", walk_stop_error), ("too-short", walk_too_short), ("late-warning", walk_late_warning)):
                    page = context.new_page()
                    ct.watch(page, name)
                    try:
                        walk(page, base)
                    except Exception as err:  # noqa: BLE001 - report every walk, then fail
                        ct.failures.append(f"{name}: {type(err).__name__}: {str(err).splitlines()[0]}")
                        print(f"  FAIL: {ct.failures[-1]}")
                        page.screenshot(path=str(SHOTS / f"failure-{name}.png"))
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

    print(f"screenshots dir={SHOTS}")
    print(f"console_problems={len(ct.problems)}")
    for line in ct.problems:
        print(f"  {line}")
    print(f"external_requests={len(ct.external)}")
    for line in ct.external:
        print(f"  {line}")
    print(f"failed_checks={len(ct.failures)}")
    if ct.failures or ct.problems or ct.external:
        print("END OF RECORDING CHECK FAILED")
        return 1
    print("END OF RECORDING CHECK OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
