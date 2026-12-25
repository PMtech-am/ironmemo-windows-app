"""Click-through of what the window offers for an interrupted recording (WP2a2: 11a, 11b), mocked IPC.

Uses the helpers of clickthrough.py (same folder): builds the mock bundle into
D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-mock-dist-wp2a2, serves it on 127.0.0.1 from a child process (stopped through
its saved handle) and checks in headless Chromium:
1. The engine stops a recording with an error before any audio was sealed (0 ms): the saved card and the History row
   offer no export (.opus or .wav; the engine refuses both), the folder can still be opened, and the History pill
   says the recording was stopped by an error, not recovered after a crash. Rows with audio keep their export.
2. The same error after 42 s of audio: both exports stay offered and work; the pill is the error-stop one.
3. A row with the text the engine's start-up repair writes (state `interrupted`, the "repaired" lastError) keeps the
   "recovered after a crash" pill and shows no error line for it.
4. Pause and Stop answered with the engine's two storage errors (a command it could not deliver, a stop that stopped
   waiting for the disk; the page makes the next calls fail the way the shell does) show their own localized texts;
   any other storage error keeps the generic one.
Screenshots go to D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-shots-wp2a2. Fails on any console error or warning, page
error or request to a host other than 127.0.0.1; prints "DISPLAY RULES CHECK OK" otherwise.

Run from the repository root: python -I ui/tests/clickthrough_display_rules.py
"""

from __future__ import annotations

import importlib.util
import pathlib
import re
import subprocess
import sys

from playwright.sync_api import Locator, Page, sync_playwright

sys.dont_write_bytecode = True  # no __pycache__ next to the tests
_spec = importlib.util.spec_from_file_location("clickthrough", pathlib.Path(__file__).with_name("clickthrough.py"))
assert _spec is not None and _spec.loader is not None
ct = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ct)

OUT = ct.TEMP / "ui-mock-dist-wp2a2"
SHOTS = ct.TEMP / "ui-shots-wp2a2"
WRITE_ERROR = "could not write the recording to disk"
RECOVERED = "The app stopped unexpectedly; the recording was repaired up to the last saved second."
PILL_STOPPED = "Остановлена из-за ошибки"
PILL_RECOVERED = "Восстановлена после сбоя"
STORAGE_RU = "Не удалось сохранить данные на диск."
EXPORT_WAV = "Экспорт .wav"
OPEN_FOLDER = "Открыть папку"
# The engine's texts (engine/mod.rs) and the window's words for them (ru.ts).
NOT_RESPONDING = "the recording is not responding: the disk or the recordings folder is busy; try again in a moment"
STOP_PENDING = "the disk is not answering; the recording is closed as soon as it answers"
NOT_RESPONDING_RU = "Запись не отвечает: диск или папка с записями заняты. Попробуйте ещё раз через несколько секунд."
STOP_PENDING_RU = "Диск не отвечает. Запись будет закрыта и сохранена, как только он ответит."


def shot(page: Page, name: str) -> None:
    page.screenshot(path=str(SHOTS / f"{name}.png"))


def end_with_error(page: Page, base: str, message: str, kept_ms: int) -> None:
    page.goto(f"{base}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    page.evaluate("([message, keptMs]) => window.__IRONMEMO_MOCK__.failRecording(message, keptMs)", [message, kept_ms])
    page.wait_for_selector('[data-testid="saved-card"]', timeout=5000)
    page.wait_for_timeout(300)


def newest_row(page: Page) -> Locator:
    page.click('[data-tab="history"]')
    page.wait_for_selector(".hitem", timeout=3000)
    page.wait_for_timeout(200)
    return page.locator(".hitem").first


def open_menu(row: Locator) -> Locator:
    row.locator("button.btn.icon").click()
    menu = row.locator('[role="menu"]')
    menu.wait_for(timeout=3000)
    return menu


def walk_no_audio(page: Page, base: str) -> None:
    print("engine error before any audio was sealed")
    end_with_error(page, base, WRITE_ERROR, 0)
    ct.check(page.locator("#expOpus").count() == 0, "the card offers no .opus export for a recording without audio")
    ct.check(page.locator("#expWav").count() == 0, "the card offers no .wav export for a recording without audio")
    ct.check(page.locator("#openDir").count() == 1, "the card still opens the folder")
    shot(page, "no-audio-card")

    row = newest_row(page)
    ct.check(row.locator(".pill").inner_text() == PILL_STOPPED, f"History pill of an error stop: {row.locator('.pill').inner_text()!r}")
    ct.check(row.locator(".err-text").inner_text() == STORAGE_RU, "History shows the cause of the error stop")
    ct.check(row.locator("[data-exp]").count() == 0, "History offers no Export for a recording without audio")
    menu = open_menu(row)
    ct.check(menu.locator(f'button:has-text("{EXPORT_WAV}")').count() == 0, "the row menu offers no .wav export for it")
    ct.check(menu.locator(f'button:has-text("{OPEN_FOLDER}")').count() == 1, "the row menu still opens the folder")
    shot(page, "no-audio-history")
    ct.check(page.locator('[data-exp="rec-0900"]').count() == 1, "a saved row keeps Export")
    ct.check(page.locator('[data-exp="rec-1115"]').count() == 1, "a failed row keeps Export")
    ct.check(page.inner_text('[data-rec="rec-1115"] .pill') == "Ошибка", "a failed row keeps its pill")


def walk_with_audio(page: Page, base: str) -> None:
    print("the same engine error after 42 s of audio")
    end_with_error(page, base, WRITE_ERROR, 42_000)
    ct.check(page.locator("#expOpus").count() == 1, "the card offers the .opus export for a recording with audio")
    ct.check(page.locator("#expWav").count() == 1, "the card offers the .wav export for a recording with audio")
    page.click("#expOpus")
    page.wait_for_selector('#toast:has-text("Сохранено:")', timeout=3000)
    shot(page, "with-audio-card")

    row = newest_row(page)
    ct.check(row.locator(".pill").inner_text() == PILL_STOPPED, f"History pill of an error stop with audio: {row.locator('.pill').inner_text()!r}")
    ct.check(row.locator("[data-exp]").count() == 1, "History offers Export for a recording with audio")
    menu = open_menu(row)
    ct.check(menu.locator(f'button:has-text("{EXPORT_WAV}")').count() == 1, "the row menu offers the .wav export for it")
    shot(page, "with-audio-history")


def walk_recovered(page: Page, base: str) -> None:
    print("a row the start-up repair left")
    end_with_error(page, base, RECOVERED, 42_000)
    row = newest_row(page)
    ct.check(row.locator(".pill").inner_text() == PILL_RECOVERED, f"History pill of a crash recovery: {row.locator('.pill').inner_text()!r}")
    ct.check(row.locator(".err-text").count() == 0, "the repair text is not shown as an error (the pill says it)")
    ct.check(row.locator("[data-exp]").count() == 1, "a recovered recording with audio keeps Export")
    shot(page, "recovered-history")


def refuse(page: Page, command: str, message: str) -> None:
    """From now on `command` fails the way the shell answers a storage error (code `storage`, the engine's text)."""
    page.evaluate(
        """([command, message]) => {
            const internals = window.__TAURI_INTERNALS__;
            const next = internals.invoke;
            internals.invoke = (cmd, args, options) =>
                cmd === command ? Promise.reject({ code: 'storage', message }) : next(cmd, args, options);
        }""",
        [command, message],
    )


def toast_says(page: Page, text: str) -> bool:
    try:
        page.wait_for_function("(text) => document.querySelector('#toast')?.textContent === text", arg=text, timeout=3000)
        return True
    except Exception:  # noqa: BLE001 - a timeout is the answer
        return False


def toast_text(page: Page) -> str:
    return page.inner_text("#toast") if page.locator("#toast").count() else "(no toast)"


def walk_storage_errors(page: Page, base: str) -> None:
    print("the engine's storage errors in the window's words")
    page.goto(f"{base}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    refuse(page, "pause_recording", f"storage error: {NOT_RESPONDING}")
    page.click("#pauseBtn")
    ct.check(toast_says(page, NOT_RESPONDING_RU), f"a command the engine could not deliver: {toast_text(page)!r}")
    shot(page, "storage-not-responding")
    refuse(page, "stop_recording", f"storage error: {STOP_PENDING}")
    page.click("#stopBtn")
    ct.check(toast_says(page, STOP_PENDING_RU), f"a stop that stopped waiting for the disk: {toast_text(page)!r}")
    shot(page, "storage-stop-pending")
    refuse(page, "pause_recording", "storage error: database is locked")
    page.click("#pauseBtn")
    ct.check(toast_says(page, STORAGE_RU), f"any other storage error: {toast_text(page)!r}")


def main() -> int:
    SHOTS.mkdir(parents=True, exist_ok=True)
    for old in SHOTS.glob("*.png"):
        if re.match(r"^(no-audio|with-audio|recovered|storage|failure)-[a-z-]+\.png$", old.name):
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
                walks = (
                    ("no-audio", walk_no_audio),
                    ("with-audio", walk_with_audio),
                    ("recovered", walk_recovered),
                    ("storage-errors", walk_storage_errors),
                )
                for name, walk in walks:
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
        print("DISPLAY RULES CHECK FAILED")
        return 1
    print("DISPLAY RULES CHECK OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
