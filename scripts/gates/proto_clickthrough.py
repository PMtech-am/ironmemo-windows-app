# Click through docs/05-prototype.html in headless Chromium (fresh context), collect console/page errors, save screenshots.
import sys, pathlib, time
from playwright.sync_api import sync_playwright
proto = pathlib.Path(sys.argv[1]).resolve(); out = pathlib.Path(sys.argv[2]); out.mkdir(parents=True, exist_ok=True)
errors, steps = [], []
def shot(page, name): page.screenshot(path=str(out / f"{len(steps):02d}-{name}.png")); steps.append(name)
with sync_playwright() as p:
    b = p.chromium.launch(headless=True)
    ctx = b.new_context(viewport={"width": 1000, "height": 760})
    page = ctx.new_page()
    page.on("console", lambda m: errors.append(f"console.{m.type}: {m.text}") if m.type in ("error", "warning") else None)
    page.on("pageerror", lambda e: errors.append(f"pageerror: {e}"))
    reqs = []
    page.on("request", lambda r: reqs.append(r.url) if not r.url.startswith(("file:", "data:")) else None)
    page.goto(proto.as_uri()); page.wait_for_timeout(500); shot(page, "idle-recorder")
    app = page.locator('.app').bounding_box(); assert app['width'] == 360 and app['height'] == 520
    rb = page.locator('#recBtn').bounding_box(); assert rb and rb['y'] + rb['height'] <= app['y'] + app['height'], "record button must be visible without scrolling"
    page.click('#showAll'); page.wait_for_timeout(150); shot(page, "all-apps"); page.click('#showAll')
    page.click('[data-src="chrome"]'); page.click('#scBt'); page.wait_for_timeout(200); assert page.locator('.banner.warn').is_visible(); shot(page, "bluetooth-warning")
    page.click('#btBuiltin'); page.check('#consent'); page.click('#copyNotice'); page.wait_for_timeout(200); shot(page, "consent-checked")
    page.click('#recBtn'); page.wait_for_timeout(6200); page.click('#bmBtn'); shot(page, "recording")
    assert page.locator('#ind').is_visible(), "indicator must be visible while recording"
    page.click('#pauseBtn'); page.wait_for_timeout(300); shot(page, "paused"); page.click('#pauseBtn')
    page.click('#scSilence'); page.wait_for_timeout(300); shot(page, "silence-banner")
    page.click('[data-bact="switch"]'); page.wait_for_timeout(1200); page.click('#stopBtn'); page.wait_for_timeout(300); shot(page, "saved")
    page.click('#scOffline'); page.click('#uploadBtn'); page.wait_for_timeout(300); shot(page, "offline-queued")
    page.click('[data-tab="hist"]'); page.wait_for_timeout(200); page.click('[data-retry="3"]') if page.locator('[data-retry="3"]').count() else None
    page.wait_for_timeout(200); shot(page, "history")
    page.click('[data-tab="set"]'); page.wait_for_timeout(200); shot(page, "settings")
    for st in ["idle", "recording", "paused", "uploading", "offline", "error"]:
        page.click(f'[data-tray="{st}"]'); page.wait_for_timeout(120)
    page.click('#trayIcon'); page.wait_for_timeout(200); shot(page, "tray-error-menu")
    page.click('#scWin10'); page.click('[data-tab="rec"]'); page.wait_for_timeout(200); shot(page, "win10-whole-pc-only"); page.click('#scWin10')
    page.click('#showOnb'); page.wait_for_timeout(200); shot(page, "onboarding-1-login")
    page.click('#onbLogin'); page.click('#onbMic'); page.wait_for_timeout(5600); page.click('#onbClip'); page.wait_for_timeout(2500); shot(page, "onboarding-2-sound-test")
    page.click('#onbNext2'); page.check('#onbOk'); shot(page, "onboarding-3-consent"); page.click('#onbDone')
    page.click('#showInd'); page.click('#indMin'); page.wait_for_timeout(200); shot(page, "indicator-dot")
    page.keyboard.press("Control+Alt+Shift+R"); page.wait_for_timeout(1500); page.keyboard.press("Control+Alt+Shift+B"); page.wait_for_timeout(300); shot(page, "hotkeys-recording")
    b.close()
print(f"steps={len(steps)} screenshots={len(list(out.glob('*.png')))}")
print(f"external_requests={len(reqs)} {reqs[:5]}")
print(f"console_errors={len(errors)}")
for e in errors: print("  ", e)
print("CLICKTHROUGH OK" if not errors and not reqs else "CLICKTHROUGH FAILED")
