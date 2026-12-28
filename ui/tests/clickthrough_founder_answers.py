"""Click-through of the window's answers to the founder's questions (round "founder answers"), mocked IPC.

Uses the helpers of clickthrough.py (same folder): builds the production bundle (it must not contain the dev mock) and
the mock bundle into D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-mock-dist-founder, serves the mock bundle on 127.0.0.1
from a child process (stopped through its saved handle) and walks in headless Chromium:
1. Sign-in (13): the methods the account lists, side by side and in its order (OAuth only when listed); the browser
   confirmation with its countdown, "Open the browser again", "Use an e-mail code instead" and "Cancel", and its
   declined / guest / device-mismatch / expired / connection-lost answers; the e-mail code with the new-account line
   and its Terms and Privacy links, every refusal, the code entry, resend after the wait, a wrong code with the
   attempts left, an expired code, a locked step, "Change e-mail", "finish on the website", the second factor and its
   expired challenge; the same in English; a single method and none; the sign-in step of the first-run dialog.
2. Session expired (30 А): the banner on the record and History tabs and in Settings, the parked upload in the
   window's words on a History row and on the saved card, signing in from there and uploading again.
3. Microphones (20): both Windows default marks, the "Windows default" item naming its role, the role setting, and
   the headset warning following the chosen role.
4. The Windows microphone privacy page (10 А) from the microphone banners and from the first-run sound check: the
   button calls open_link with that target and nothing else.
5. The remote-session hint (17 Б), the shared-folder warning (33) and the ducking help (18).
6. The warnings (15, 16 В, 19, 21, 32): the four new ones in Russian and English, and silence on «Весь звук ПК»
   speaking of another output and offering the apps that play sound.
Screenshots go to D:\\CLAUDE PROJECT\\Temp\\ironmemo-win\\ui-shots-founder. Fails on any failed check, console error
or warning, page error or request to a host other than 127.0.0.1; prints "FOUNDER ANSWERS UI CHECK OK" otherwise.

Run from the repository root: python -I ui/tests/clickthrough_founder_answers.py
"""

from __future__ import annotations

import importlib.util
import pathlib
import re
import subprocess
import sys
from typing import Any

from playwright.sync_api import Page, sync_playwright

sys.dont_write_bytecode = True  # no __pycache__ next to the tests
_spec = importlib.util.spec_from_file_location("clickthrough", pathlib.Path(__file__).with_name("clickthrough.py"))
assert _spec is not None and _spec.loader is not None
ct = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ct)

OUT = ct.TEMP / "ui-mock-dist-founder"
SHOTS = ct.TEMP / "ui-shots-founder"
NBSP = "\u00a0"
shots: list[str] = []

# Commands the window sends by itself (refreshes); the checks look at what a click sends.
BACKGROUND = {"list_sources", "list_microphones", "list_recordings", "get_status", "get_account", "get_settings"}

# The window's words (ru.ts, en.ts) for what each screen must show.
REMOTE_RU = (
    "Это сеанс удалённого рабочего стола: микрофон в нём может не передаваться. Проверьте перенаправление микрофона "
    "в настройках подключения."
)
SHARED_RU = "Записи в этой папке могут читать другие пользователи этого ПК. Лучше выбрать личную папку, например в «Документах»."
DUCKING_RU = (
    "Если во время звонка другие звуки становятся тише, это Windows приглушает их на время разговора. Отключить: Панель "
    "управления → Звук → вкладка «Связь» → «Действие не требуется»."
)
EXPIRED_RU = "Сессия истекла. Войдите снова, чтобы отправлять записи."
EXPIRED_UPLOAD_RU = "Сессия истекла. Войдите и нажмите «Отправить в IronMemo», чтобы отправить эту запись."
PRIVACY_RU = "Открыть настройки микрофона Windows"
PC_SILENT_RU = (
    "Звук играет на другом устройстве вывода, а «Весь звук ПК» записывает тишину. Выберите это устройство вывода в "
    "настройках звука Windows или запишите само приложение звонка."
)
PC_SILENCE_RU = "«Весь звук ПК» не слышит звука уже 20 с. Возможно, звонок играет на другом устройстве вывода."
PC_SILENT_EN = (
    "Sound is playing on another output device while “All PC audio” records silence. Choose that output in the Windows "
    "sound settings, or record the call app itself."
)
NEW_WARNINGS = {
    "outputMuted": (
        "warn",
        "Звук в Windows выключен — «Весь звук ПК» записывает тишину вместо собеседников. Включите звук.",
        "Windows sound is muted, so “All PC audio” records silence instead of the other side. Unmute it.",
    ),
    "lowOutputVolume": (
        "warn",
        "Громкость Windows очень низкая — собеседники могут записаться слишком тихо. Прибавьте громкость.",
        "The Windows volume is very low, so the other side may be recorded too quietly. Turn the volume up.",
    ),
    "microphoneClipping": (
        "warn",
        "Микрофон перегружен — голос может хрипеть. Уменьшите уровень микрофона в настройках звука Windows.",
        "The microphone is overloaded and your voice may distort. Lower the microphone level in the Windows sound settings.",
    ),
    "diskNotResponding": (
        "err",
        "Диск с записями не отвечает: пока он молчит, часть звука может не сохраниться. Проверьте диск или папку с записями.",
        "The recordings drive is not responding: some sound may be lost until it answers. Check the drive or the recordings folder.",
    ),
}


def shot(page: Page, name: str) -> None:
    path = SHOTS / f"{len(shots) + 1:02d}-{name}.png"
    page.screenshot(path=str(path))
    shots.append(path.name)


def text(page: Page, selector: str) -> str:
    return page.locator(selector).inner_text()


def expect(page: Page, selector: str, wanted: str, what: str) -> None:
    got = text(page, selector)
    ct.check(got == wanted, f"{what}: {got!r}")


def expect_match(page: Page, selector: str, pattern: str, what: str) -> None:
    got = text(page, selector)
    ct.check(re.fullmatch(pattern, got) is not None, f"{what}: {got!r}")


def plain_words(page: Page, selector: str, where: str) -> None:
    """What the person reads names no protocol (founder answer 13)."""
    found = re.findall(r"\b(?:OAuth|TOTP|QR|PKCE|OTP)\b", text(page, selector), flags=re.IGNORECASE)
    ct.check(not found, f"{where}: protocol names in the window: {found}")


def control(page: Page, name: str, value: Any) -> None:
    page.evaluate("([name, value]) => { window.__IRONMEMO_MOCK__[name] = value; }", [name, value])


def log_len(page: Page) -> int:
    return int(page.evaluate("window.__IRONMEMO_MOCK__.log.length"))


def commands_after(page: Page, start: int, settle_ms: int = 300) -> list[tuple[str, Any]]:
    page.wait_for_timeout(settle_ms)
    entries = page.evaluate("(start) => window.__IRONMEMO_MOCK__.log.slice(start)", start)
    return [(e["command"], e["args"]) for e in entries if e["command"] not in BACKGROUND]


def methods(page: Page) -> list[list[str]]:
    return page.eval_on_selector_all("#signin [data-method], #onb [data-method]", "els => els.map(e => [e.dataset.method, e.textContent])")


def options(page: Page, selector: str) -> list[list[str]]:
    return page.eval_on_selector_all(f"{selector} option", "els => els.map(e => [e.value, e.textContent])")


def buttons(page: Page, selector: str) -> list[str]:
    return page.eval_on_selector_all(f"{selector} button", "els => els.map(e => e.textContent)")


def open_settings(page: Page, query: str) -> None:
    page.goto(f"{BASE}/index.html?{query}")
    page.wait_for_selector("#recBtn", timeout=15000)
    page.click('[data-tab="settings"]')
    page.wait_for_selector("#accountState", timeout=3000)


def open_sheet(page: Page) -> None:
    page.click("#loginBtn")
    page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)


def sign_in_by_browser(page: Page) -> None:
    """In an open sheet: the browser confirmation goes through, the sheet closes by itself."""
    control(page, "browserOutcome", "confirm")
    page.click('#signin [data-method="browser"]')
    page.wait_for_selector("#siDone", timeout=6000)
    page.wait_for_selector("#signin", state="detached", timeout=3000)


def request_code(page: Page, address: str) -> None:
    page.fill("#siEmail", address)
    page.click("#siSend")
    page.wait_for_selector("#siCode", timeout=3000)


def submit(page: Page, field: str, value: str) -> None:
    page.fill(field, value)
    page.click("#siSubmit")


BASE = ""


# ---------------------------------------------------------------------------------------------------------------------
# 1. Sign-in
# ---------------------------------------------------------------------------------------------------------------------


def walk_signin_browser(page: Page) -> None:
    print("sign-in: the choice and the browser confirmation")
    open_settings(page, "scenario=signed-out")
    expect(page, "#accountState", "Вход не выполнен", "Settings before the sign-in")
    open_sheet(page)
    ct.check(
        methods(page) == [["browser", "Подтвердить в браузере"], ["emailCode", "Войти по коду из письма"]],
        f"the methods the account lists, side by side, no OAuth: {methods(page)}",
    )
    boxes = [page.locator(f'#signin [data-method="{m}"]').bounding_box() for m in ("browser", "emailCode")]
    ct.check(all(boxes) and abs(boxes[0]["y"] - boxes[1]["y"]) < 1 and boxes[0]["x"] < boxes[1]["x"], f"side by side: {boxes}")
    plain_words(page, "#signin", "the choice")
    shot(page, "signin-choose")

    control(page, "browserOutcome", "wait")
    start = log_len(page)
    page.click('#signin [data-method="browser"]')
    page.wait_for_selector("#siCountdown", timeout=3000)
    ct.check(commands_after(page, start) == [("start_login", {"method": "browser"})], "the browser method calls start_login(browser)")
    expect(page, "#siWaiting h3", "Подтвердите вход в браузере", "waiting title")
    expect_match(page, "#siCountdown", r"Запрос действует ещё (5:00|4:5\d)", "countdown to expiresAtMs")
    expect(page, "#siOpenAgain", "Открыть браузер ещё раз", "open again")
    expect(page, "#siUseEmail", "Войти по коду из письма", "use an e-mail code instead")
    expect(page, "#siCancel", "Отмена", "cancel")
    plain_words(page, "#signin", "browser waiting")
    shot(page, "signin-browser-waiting")
    before = text(page, "#siCountdown")
    page.wait_for_timeout(1300)
    ct.check(text(page, "#siCountdown") != before, "the countdown moves")
    start = log_len(page)
    page.click("#siOpenAgain")
    ct.check([c for c, _ in commands_after(page, start)] == ["start_login"], "Open the browser again asks the shell again")
    start = log_len(page)
    page.click("#siCancel")
    page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)
    ct.check([c for c, _ in commands_after(page, start)] == ["cancel_login"], "Cancel stops the request in the shell")

    answers = (
        ("declined", "Вход отклонён в браузере.", "#siTryAgain"),
        ("guestAccount", "Войдите в браузере в свой аккаунт IronMemo (не как гость) и попробуйте снова.", "#siTryAgain"),
        (
            "deviceMismatch",
            "Подтверждение из браузера не дошло до приложения. Попробуйте снова или войдите по коду из письма.",
            "#siUseEmail",
        ),
        ("expire", "Запрос на вход устарел. Начните заново.", "#siTryAgain"),
    )
    for outcome, wanted, way_out in answers:
        control(page, "browserOutcome", outcome)
        page.click('#signin [data-method="browser"]')
        page.wait_for_selector('#signin [data-view="browser-result"]', timeout=8000)
        expect(page, "#siError", wanted, f"browser answer {outcome}")
        ct.check("primary" in (page.get_attribute(way_out, "class") or ""), f"{outcome}: {way_out} is the first way out")
        shot(page, f"signin-browser-{outcome.lower()}")
        page.click("#siBack")
        page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)

    control(page, "browserOutcome", "network")
    page.click('#signin [data-method="browser"]')
    page.wait_for_selector("#siNetwork", timeout=3000)
    expect(page, "#siNetwork", "Связь с IronMemo прервалась. Жду подтверждения дальше.", "connection lost note")
    ct.check(page.locator("#siError").count() == 0, "a lost connection is a quiet note, not an error")
    shot(page, "signin-browser-connection-lost")
    page.wait_for_selector("#siDone", timeout=6000)
    expect(page, "#siDone", "✓ Вход выполнен: alex@example.com", "signed in")
    page.wait_for_selector("#signin", state="detached", timeout=3000)
    expect(page, "#accountState", "Вход выполнен: alex@example.com", "Settings after the sign-in")

    # The sheet closes with Escape and with its button; closing it while waiting stops the request.
    page.click("#logoutBtn")
    page.wait_for_selector("#loginBtn", timeout=3000)
    open_sheet(page)
    page.keyboard.press("Escape")
    page.wait_for_selector("#signin", state="detached", timeout=2000)
    open_sheet(page)
    control(page, "browserOutcome", "wait")
    page.click('#signin [data-method="browser"]')
    page.wait_for_selector("#siCountdown", timeout=3000)
    start = log_len(page)
    page.click("#siClose")
    page.wait_for_selector("#signin", state="detached", timeout=2000)
    ct.check([c for c, _ in commands_after(page, start)] == ["cancel_login"], "closing the sheet stops the waiting request")


def walk_signin_email(page: Page) -> None:
    print("sign-in: the e-mail code, its refusals and the second factor")
    open_settings(page, "scenario=signed-out")
    open_sheet(page)
    page.click('#signin [data-method="emailCode"]')
    page.wait_for_selector("#siEmail", timeout=3000)
    ct.check(
        text(page, "#siNewAccount").startswith("Нет аккаунта? Он будет создан для этого e-mail."),
        f"new-account line: {text(page, '#siNewAccount')!r}",
    )
    expect(page, "#siTerms", "Условия использования", "Terms link")
    # B3 (question 41 A): the links sit inside the consent sentence, so the privacy link takes the accusative.
    expect(page, "#siPrivacy", "Политику конфиденциальности", "Privacy link")
    ct.check(
        " ".join(text(page, "#siNewAccount").split()).endswith(
            "Продолжая, вы принимаете Условия использования и Политику конфиденциальности."
        ),
        f"consent sentence: {text(page, '#siNewAccount')!r}",
    )
    ct.check(page.locator("#siSend").is_disabled(), "no code for an empty address")
    start = log_len(page)
    page.click("#siTerms")
    page.click("#siPrivacy")
    ct.check(
        commands_after(page, start) == [("open_link", {"target": {"kind": "terms"}}), ("open_link", {"target": {"kind": "privacy"}})],
        "the links open the Terms and the Privacy Policy",
    )
    shot(page, "signin-email")

    refusals = (
        ("alex", r"Введите корректный адрес e-mail\."),
        ("busy@example.com", rf"Слишком много запросов кода\. Повторите через (2{NBSP}мин|1{NBSP}мин 5\d{NBSP}с)\."),
        ("closed@example.com", r"Создать новый аккаунт сейчас нельзя\."),
        ("off@example.com", r"Этот способ входа сейчас недоступен\. Попробуйте другой\."),
        ("offline@example.com", r"Нет связи с IronMemo\. Проверьте интернет и попробуйте снова\."),
        ("disabled@example.com", r"Этот аккаунт отключён\. Обратитесь в поддержку IronMemo\."),
        # A reason added to the contract after this build: the English fallback of the shell.
        ("odd@example.com", r"Sign-in is paused for maintenance\. Try again in an hour\."),
    )
    for address, pattern in refusals:
        page.fill("#siEmail", address)
        ct.check(page.locator("#siError").count() == 0, f"{address}: the previous error goes away while typing")
        page.click("#siSend")
        page.wait_for_selector("#siError", timeout=3000)
        expect_match(page, "#siError", pattern, f"refusal for {address}")
        if address.startswith("busy"):
            ct.check(page.locator("#siSend").is_disabled(), "no new request while too many codes were requested")
            shot(page, "signin-email-rate-limited")

    control(page, "resendCooldown", 2500)
    start = log_len(page)
    request_code(page, "alex@example.com")
    ct.check(commands_after(page, start) == [("request_login_code", {"email": "alex@example.com"})], "request_login_code with the address")
    expect(page, "#siCodeSent", "Код отправлен на a***@example.com.", "code sent to the masked address")
    expect(page, "#siCodeLabel", "Код из письма (6 цифр)", "code width from codeLength")
    ct.check(page.locator("#siResend").is_disabled(), "resend waits for retryAfterMs")
    expect_match(page, "#siResend", r"Отправить код ещё раз через 0:0[1-3]", "resend countdown")
    shot(page, "signin-code")
    page.fill("#siCode", "12a34-5")
    ct.check(page.input_value("#siCode") == "12345", f"digits only: {page.input_value('#siCode')!r}")
    ct.check(page.locator("#siSubmit").is_disabled(), "five digits are not a six-digit code")
    page.fill("#siCode", "123 456")
    ct.check(page.input_value("#siCode") == "123456", f"a pasted code keeps all its digits: {page.input_value('#siCode')!r}")
    ct.check(page.locator("#siSubmit").is_enabled(), "six digits may be sent")
    submit(page, "#siCode", "111111")
    page.wait_for_selector("#siError", timeout=3000)
    expect(page, "#siError", "Код не подходит. Проверьте последнее письмо. Осталось попыток: 4.", "wrong code with the attempts left")
    ct.check(page.input_value("#siCode") == "", "a wrong code is cleared for the next try")
    shot(page, "signin-code-wrong")
    page.wait_for_selector("#siResend:enabled", timeout=4000)
    expect(page, "#siResend", "Отправить код ещё раз", "resend after the wait")
    start = log_len(page)
    page.click("#siResend")
    ct.check(commands_after(page, start) == [("request_login_code", {"email": "alex@example.com"})], "resend asks for a new code")

    submit(page, "#siCode", "999999")
    page.wait_for_selector('#siError:has-text("Срок действия кода истёк")', timeout=3000)
    expect(page, "#siError", "Срок действия кода истёк. Отправьте новый.", "expired code")
    ct.check(page.locator("#siCode").count() == 0, "an expired code is not typed again")
    expect(page, "#siResend", "Отправить новый код", "a new code is offered")
    ct.check(page.locator("#siResend").is_enabled(), "the new code may be requested at once")
    shot(page, "signin-code-expired")
    page.click("#siResend")
    page.wait_for_selector("#siCode", timeout=3000)

    submit(page, "#siCode", "000000")
    page.wait_for_selector('#siError:has-text("Слишком много попыток")', timeout=3000)
    expect_match(page, "#siError", rf"Слишком много попыток\. Повторите через (5{NBSP}мин|4{NBSP}мин 5\d{NBSP}с)\.", "locked step")
    page.fill("#siCode", "123456")
    ct.check(page.locator("#siSubmit").is_disabled(), "a locked step takes no code")
    shot(page, "signin-code-locked")
    start = log_len(page)
    page.click("#siChange")
    page.wait_for_selector("#siEmail", timeout=3000)
    ct.check(page.input_value("#siEmail") == "alex@example.com", "Change e-mail keeps the address to correct")
    ct.check([c for c, _ in commands_after(page, start)] == ["cancel_login"], "Change e-mail cancels the code in the shell first")

    request_code(page, "web@example.com")
    submit(page, "#siCode", "123456")
    page.wait_for_selector("#siOpenWeb", timeout=3000)
    expect(page, "#siError", "Завершите настройку аккаунта на app.ironmemo.com и войдите здесь.", "finish on the website")
    start = log_len(page)
    page.click("#siOpenWeb")
    ct.check(commands_after(page, start) == [("open_link", {"target": {"kind": "webApp"}})], "the website opens")
    shot(page, "signin-finish-on-web")
    page.click("#siRestart")
    page.wait_for_selector("#siEmail", timeout=3000)

    request_code(page, "totp@example.com")
    submit(page, "#siCode", "123456")
    page.wait_for_selector("#siSecond", timeout=3000)
    expect(page, "#siSecondLabel", "Введите код из приложения-аутентификатора или резервный код", "second-factor step")
    plain_words(page, "#signin", "second factor")
    shot(page, "signin-second-factor")
    submit(page, "#siSecond", "111111")
    page.wait_for_selector("#siError", timeout=3000)
    expect(
        page,
        "#siError",
        "Код не подходит. Проверьте код в приложении-аутентификаторе или введите резервный код. Осталось попыток: 4.",
        "wrong second-factor code",
    )
    submit(page, "#siSecond", "abcd-1234")
    page.wait_for_selector("#siDone", timeout=3000)
    expect(page, "#siDone", "✓ Вход выполнен: totp@example.com", "signed in with a backup code")
    page.wait_for_selector("#signin", state="detached", timeout=3000)
    expect(page, "#accountState", "Вход выполнен: totp@example.com", "Settings after the e-mail sign-in")

    # The second-factor challenge expired: the sign-in starts again.
    page.click("#logoutBtn")
    page.wait_for_selector("#loginBtn", timeout=3000)
    open_sheet(page)
    page.click('#signin [data-method="emailCode"]')
    page.wait_for_selector("#siEmail", timeout=3000)
    request_code(page, "totp@example.com")
    submit(page, "#siCode", "123456")
    page.wait_for_selector("#siSecond", timeout=3000)
    submit(page, "#siSecond", "999999")
    page.wait_for_selector("#siRestart", timeout=3000)
    expect(page, "#siError", "Запрос на вход устарел. Начните заново.", "expired second-factor challenge")
    ct.check(page.locator("#siSecond").count() == 0, "an expired challenge takes no code")
    shot(page, "signin-second-factor-expired")


def walk_signin_english(page: Page) -> None:
    print("sign-in in English, with OAuth listed")
    open_settings(page, "scenario=signed-out&lang=en&methods=browser,emailCode,oauth")
    expect(page, "#accountState", "Not signed in", "Settings in English")
    open_sheet(page)
    ct.check(
        methods(page)
        == [["browser", "Confirm in the browser"], ["emailCode", "Sign in with an e-mail code"], ["oauth", "Sign in on the IronMemo website"]],
        f"OAuth appears when listed, in plain words: {methods(page)}",
    )
    plain_words(page, "#signin", "the English choice")
    shot(page, "signin-choose-english")
    page.click('#signin [data-method="emailCode"]')
    page.wait_for_selector("#siEmail", timeout=3000)
    ct.check(
        text(page, "#siNewAccount").startswith("No account yet? One will be created for this e-mail."),
        f"new-account line in English: {text(page, '#siNewAccount')!r}",
    )
    # B3: "Terms of Use" matches the Russian «Условия использования».
    expect(page, "#siTerms", "Terms of Use", "Terms link in English")
    expect(page, "#siPrivacy", "Privacy Policy", "Privacy link in English")
    ct.check(
        " ".join(text(page, "#siNewAccount").split()).endswith(
            "By continuing, you agree to the Terms of Use and Privacy Policy."
        ),
        f"consent sentence in English: {text(page, '#siNewAccount')!r}",
    )
    page.fill("#siEmail", "busy@example.com")
    page.click("#siSend")
    page.wait_for_selector("#siError", timeout=3000)
    expect_match(page, "#siError", rf"Too many codes requested\. Try again in (2{NBSP}min|1{NBSP}min 5\d{NBSP}s)\.", "English refusal")
    shot(page, "signin-email-english")
    request_code(page, "totp@example.com")
    expect(page, "#siCodeLabel", "Code from the e-mail (6 digits)", "English code label")
    submit(page, "#siCode", "123457")
    page.wait_for_selector("#siError", timeout=3000)
    expect(page, "#siError", "That code is not right. Check the latest e-mail. 4 attempts left.", "English wrong code")
    submit(page, "#siCode", "123456")
    page.wait_for_selector("#siSecond", timeout=3000)
    expect(page, "#siSecondLabel", "Enter the code from your authenticator app, or a backup code", "English second-factor step")
    plain_words(page, "#signin", "the English second factor")
    shot(page, "signin-second-factor-english")
    submit(page, "#siSecond", "654321")
    page.wait_for_selector("#siDone", timeout=3000)
    expect(page, "#siDone", "✓ Signed in as totp@example.com", "English signed in")
    page.wait_for_selector("#signin", state="detached", timeout=3000)

    page.click("#logoutBtn")
    page.wait_for_selector("#loginBtn", timeout=3000)
    open_sheet(page)
    control(page, "browserOutcome", "wait")
    page.click('#signin [data-method="oauth"]')
    page.wait_for_selector("#siWaiting", timeout=3000)
    expect(page, "#siWaiting h3", "Finish signing in in the browser", "the website sign-in waits")
    plain_words(page, "#signin", "the website sign-in")
    shot(page, "signin-website-english")
    page.click("#siCancel")
    page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)
    control(page, "browserOutcome", "confirm")
    page.click('#signin [data-method="oauth"]')
    page.wait_for_selector("#signin", state="detached", timeout=6000)
    expect(page, "#accountState", "Signed in: alex@example.com", "signed in through the website")


def walk_signin_methods(page: Page) -> None:
    print("sign-in: one method, and none")
    open_settings(page, "scenario=signed-out&methods=emailCode")
    open_sheet(page)
    ct.check(methods(page) == [["emailCode", "Войти по коду из письма"]], f"only the listed method: {methods(page)}")
    sheet = page.locator("#signin .si").bounding_box()
    button = page.locator('#signin [data-method="emailCode"]').bounding_box()
    ct.check(bool(sheet and button and button["width"] > sheet["width"] - 2), f"a single method takes the row: {button} in {sheet}")
    page.click('#signin [data-method="emailCode"]')
    page.wait_for_selector("#siEmail", timeout=3000)
    ct.check(page.locator("#siBack").count() == 0, "no way back to a choice of one")
    shot(page, "signin-single-method")
    page.click("#siClose")
    page.wait_for_selector("#signin", state="detached", timeout=2000)

    open_settings(page, "scenario=signed-out&methods=")
    ct.check(page.locator("#loginBtn").count() == 0, "no sign-in button without a method")
    ct.check(
        page.locator("text=Вход недоступен в этой сборке — запись и экспорт работают локально.").count() == 1,
        "Settings say sign-in is unavailable",
    )


def walk_onboarding_signin(page: Page) -> None:
    print("sign-in in the first-run dialog, with the e-mail code")
    page.goto(f"{BASE}/index.html?scenario=first-run")
    page.wait_for_selector('#onb [data-method="browser"]', timeout=15000)
    ct.check(
        methods(page) == [["browser", "Подтвердить в браузере"], ["emailCode", "Войти по коду из письма"]],
        f"the first-run dialog offers the listed methods: {methods(page)}",
    )
    ct.check(page.locator("#onbLocal").count() == 1, "the dialog still offers local mode")
    plain_words(page, "#onb", "first-run sign-in")
    shot(page, "onboarding-sign-in")
    page.click('#onb [data-method="emailCode"]')
    page.wait_for_selector("#onb #siEmail", timeout=3000)
    request_code(page, "alex@example.com")
    submit(page, "#siCode", "123456")
    page.wait_for_selector("#onbSignedIn", timeout=3000)
    expect(page, "#onbSignedIn", "✓ Вход выполнен: alex@example.com", "first-run dialog signed in")
    page.wait_for_selector("#onbMic", timeout=3000)


# ---------------------------------------------------------------------------------------------------------------------
# 2. Session expired
# ---------------------------------------------------------------------------------------------------------------------


def walk_session_expired(page: Page) -> None:
    print("session expired: banners, the parked upload on a History row")
    page.goto(f"{BASE}/index.html?expired=1")
    banner = '[data-testid="session-expired"]'
    page.wait_for_selector(banner, timeout=15000)
    ct.check(text(page, banner).startswith(EXPIRED_RU), f"record tab banner: {text(page, banner)!r}")
    ct.check(buttons(page, banner) == ["Войти"], f"the banner offers the sign-in: {buttons(page, banner)}")
    ct.check(page.locator("text=Не удалось отправить запись.").count() == 0, "no upload-failed banner while the session has expired")
    shot(page, "session-expired-record")
    page.click('[data-tab="settings"]')
    page.wait_for_selector("#accountState", timeout=3000)
    expect(page, "#accountState", EXPIRED_RU, "Settings say the session expired")
    page.click('[data-tab="history"]')
    row = '[data-rec="rec-expired"]'
    page.wait_for_selector(row, timeout=3000)
    ct.check(page.locator(banner).count() == 1, "History shows the banner too")
    ct.check(page.locator("text=Не удалось отправить запись.").count() == 0, "History: no upload-failed banner while the session has expired")
    expect(page, f"{row} .err-text", EXPIRED_UPLOAD_RU, "the parked upload in the window's words")
    expect(page, '[data-rec="rec-1115"] .err-text', "network error: connection reset", "another upload error stays as written")
    shot(page, "session-expired-history")
    page.click(f'[data-retry="rec-expired"]')
    page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)
    sign_in_by_browser(page)
    page.wait_for_selector(banner, state="detached", timeout=3000)
    ct.check(page.locator("text=Не удалось отправить запись.").count() == 0, "signed in again: no stale upload banner")
    page.click('[data-retry="rec-expired"]')
    page.wait_for_selector(f"{row} .pill.ok", timeout=8000)
    ct.check(page.locator(f"{row} .err-text").count() == 0, "the error goes with the upload")
    shot(page, "session-expired-uploaded")


def walk_session_expired_upload(page: Page) -> None:
    print("session expired during an upload: the saved card")
    page.goto(f"{BASE}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    page.click("#stopBtn")
    page.wait_for_selector('[data-testid="saved-card"]', timeout=5000)
    page.click("#uploadBtn")
    page.wait_for_selector('[data-testid="saved-card"] .pill.blue', timeout=3000)
    page.evaluate("window.__IRONMEMO_MOCK__.expireSession()")
    page.wait_for_selector("#savedUploadError", timeout=3000)
    expect(page, "#savedUploadError", EXPIRED_UPLOAD_RU, "saved card: the parked upload in the window's words")
    ct.check(page.locator("#savedSignIn").count() == 1, "saved card offers the sign-in")
    ct.check(page.locator("#savedSignInText").count() == 0, "the upload error already says what to do")
    shot(page, "session-expired-saved-card")
    page.click("#savedSignIn")
    page.wait_for_selector('#signin [data-view="choose"]', timeout=3000)
    sign_in_by_browser(page)
    page.wait_for_selector("#uploadBtn", timeout=3000)
    page.click("#uploadBtn")
    page.wait_for_selector('[data-testid="saved-card"] .pill.ok', timeout=8000)
    ct.check(page.locator("#savedUploadError").count() == 0, "the error goes with the new upload")


# ---------------------------------------------------------------------------------------------------------------------
# 3-5. Microphones, the privacy page, the remote session, the shared folder, ducking
# ---------------------------------------------------------------------------------------------------------------------


def walk_microphones(page: Page) -> None:
    print("microphones: both defaults, the role, the remote-session hint")
    page.goto(f"{BASE}/index.html?remote=1")
    page.wait_for_selector("#micSel", timeout=15000)
    page.wait_for_selector('#micSel option[value="mic-realtek"]', state="attached", timeout=3000)
    listed = options(page, "#micSel")
    ct.check(listed[0] == ["", "Микрофон Windows по умолчанию (для связи)"], f"the default item names its role: {listed[0]}")
    ct.check(["mic-realtek", "Микрофон (Realtek Audio) · для связи"] in listed, f"communications default marked: {listed}")
    ct.check(["mic-airpods", "Гарнитура AirPods Pro (Bluetooth) · по умолчанию"] in listed, f"console default marked: {listed}")
    expect(page, "#remoteHint", REMOTE_RU, "remote-session hint near the microphone")
    shot(page, "microphones-record")
    page.select_option("#micSel", "")
    page.wait_for_timeout(300)
    ct.check(page.locator(".banner.warn").count() == 0, "'Windows default' for calls is the built-in microphone: no headset warning")

    page.click('[data-tab="settings"]')
    page.wait_for_selector("#micRoleSel", timeout=3000)
    ct.check(options(page, "#micRoleSel") == [["communications", "для связи"], ["console", "основной"]], "the role choice")
    ct.check(page.input_value("#micRoleSel") == "communications", "the shell's default role")
    ct.check(options(page, "#micSelSettings")[0] == ["", "Микрофон Windows по умолчанию (для связи)"], "Settings list names the role")
    expect(page, "#remoteHintSettings", REMOTE_RU, "remote-session hint in Settings")
    ct.check(page.locator('input[role="switch"]').count() == 4, "still four switches")
    start = log_len(page)
    page.select_option("#micRoleSel", "console")
    ct.check(
        commands_after(page, start) == [("update_settings", {"patch": {"defaultMicrophoneRole": "console"}})],
        "the role goes through update_settings",
    )
    ct.check(options(page, "#micSelSettings")[0] == ["", "Микрофон Windows по умолчанию (основной)"], "the default item follows the role")
    shot(page, "microphones-settings")

    page.click('[data-tab="record"]')
    page.wait_for_selector("#micSel", timeout=3000)
    ct.check(options(page, "#micSel")[0] == ["", "Микрофон Windows по умолчанию (основной)"], "record tab follows the role")
    ct.check(page.input_value("#micSel") == "", "the chosen 'Windows default' stays chosen")
    page.wait_for_selector(".banner.warn", timeout=3000)
    ct.check("HFP" in text(page, ".banner.warn"), "the main default is the headset: its hands-free warning shows")
    shot(page, "microphones-main-default")


def raise_warning(page: Page, code: str) -> str:
    page.evaluate("(code) => window.__IRONMEMO_MOCK__.raise(code)", code)
    banner = f'[data-testid="warning-{code}"]'
    page.wait_for_selector(banner, timeout=3000)
    return banner


def clear_warning(page: Page, code: str) -> None:
    page.evaluate("(code) => window.__IRONMEMO_MOCK__.clear(code)", code)
    page.wait_for_selector(f'[data-testid="warning-{code}"]', state="detached", timeout=3000)


def walk_privacy(page: Page) -> None:
    print("the Windows microphone privacy page from the banners and the sound check")
    page.goto(f"{BASE}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    for code in ("microphoneLost", "microphoneSilent"):
        banner = raise_warning(page, code)
        ct.check(buttons(page, banner) == [PRIVACY_RU, "Как исправить", "Скрыть"], f"{code} buttons: {buttons(page, banner)}")
        start = log_len(page)
        page.locator(banner).get_by_role("button", name=PRIVACY_RU).click()
        ct.check(
            commands_after(page, start) == [("open_link", {"target": {"kind": "microphonePrivacySettings"}})],
            f"{code}: the button opens only the Windows privacy page",
        )
        ct.check(page.locator(banner).count() == 1, f"{code}: the banner stays")
        shot(page, f"privacy-{code.lower()}")
        clear_warning(page, code)

    page.goto(f"{BASE}/index.html?scenario=first-run&remote=1")
    page.wait_for_selector("#onbLocal", timeout=15000)
    control(page, "failMicTest", True)
    page.click("#onbLocal")
    page.wait_for_selector("#onbMic", timeout=3000)
    ct.check(page.locator("#onbMicPrivacy").count() == 0, "no privacy button before the test")
    page.click("#onbMic")
    page.wait_for_selector("#onbMicPrivacy", timeout=6000)
    expect(page, "#onbStatus", "Микрофон не слышно. Проверьте, что он включён и выбран в Windows.", "the sound check hears nothing")
    expect(page, "#onbMicPrivacy", PRIVACY_RU, "the privacy button of the sound check")
    expect(page, "#onbRemoteHint", REMOTE_RU, "the remote-session hint of the sound check")
    start = log_len(page)
    page.click("#onbMicPrivacy")
    ct.check(
        commands_after(page, start) == [("open_link", {"target": {"kind": "microphonePrivacySettings"}})],
        "sound check: the button opens only the Windows privacy page",
    )
    shot(page, "privacy-sound-check")


def walk_settings_notes(page: Page) -> None:
    print("the shared recordings folder and the ducking help")
    open_settings(page, "shared=1")
    page.wait_for_selector("#folderShared", timeout=3000)
    expect(page, "#folderShared", SHARED_RU, "shared-folder warning next to the folder")
    expect(page, ".path", "C:\\Users\\Public\\IronMemo", "the shared folder")
    shot(page, "shared-folder")
    page.get_by_role("button", name="Изменить", exact=True).click()
    folder = 'input[aria-label="Папка записей"]'
    page.fill(folder, "D:\\IronMemo")
    page.press(folder, "Enter")
    page.wait_for_selector("#folderShared", state="detached", timeout=3000)
    expect(page, ".path", "D:\\IronMemo", "a private folder")

    ct.check(not page.locator("#duckingHelp p").is_visible(), "the ducking help is folded")
    page.click("#duckingHelp summary")
    page.wait_for_selector("#duckingHelp p", state="visible", timeout=2000)
    expect(page, "#duckingHelp summary", "Другие звуки стихают во время звонка?", "ducking help title")
    expect(page, "#duckingHelp p", DUCKING_RU, "ducking help text")
    page.locator("#duckingHelp").scroll_into_view_if_needed()
    shot(page, "ducking-help")
    open_settings(page, "")
    ct.check(page.locator("#folderShared").count() == 0, "no warning for a private folder")
    ct.check(page.locator("#remoteHintSettings").count() == 0, "no remote-session hint outside a remote session")


# ---------------------------------------------------------------------------------------------------------------------
# 6. Warnings
# ---------------------------------------------------------------------------------------------------------------------


def walk_warnings(page: Page) -> None:
    print("warnings: silence on the whole PC and the four new ones")
    page.goto(f"{BASE}/index.html?scenario=recording")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    banner = raise_warning(page, "sourceSilentWhilePlaying")
    ct.check(text(page, f"{banner} > div:first-child").startswith("Zoom играет звук"), "a single app keeps naming the app")
    page.locator(banner).get_by_role("button", name="Весь звук ПК").click()
    page.wait_for_selector('#recStatus:has-text("Весь звук ПК")', timeout=3000)

    banner = raise_warning(page, "sourceSilentWhilePlaying")
    expect(page, f"{banner} > div:first-child", PC_SILENT_RU, "«Весь звук ПК» silent while sound plays")
    ct.check(
        buttons(page, banner) == ["Записывать Zoom", "Записывать Google Chrome", "Скрыть"],
        f"the banner offers the apps that play sound: {buttons(page, banner)}",
    )
    shot(page, "warning-whole-pc-silent")
    start = log_len(page)
    page.locator(banner).get_by_role("button", name="Записывать Zoom").click()
    page.wait_for_selector('#recStatus:has-text("Zoom")', timeout=3000)
    sent = commands_after(page, start)
    ct.check(
        len(sent) == 1 and sent[0][0] == "switch_source" and sent[0][1]["source"]["kind"] == "processTree" and sent[0][1]["source"]["exeName"] == "Zoom.exe",
        f"recording the app itself: {sent}",
    )
    page.wait_for_selector(banner, state="detached", timeout=3000)

    banner = raise_warning(page, "silenceFromSource")
    page.locator(banner).get_by_role("button", name="Весь звук ПК").click()
    page.wait_for_selector('#recStatus:has-text("Весь звук ПК")', timeout=3000)
    banner = raise_warning(page, "silenceFromSource")
    expect(page, f"{banner} > div:first-child", PC_SILENCE_RU, "«Весь звук ПК» hears nothing")
    clear_warning(page, "silenceFromSource")

    for code, (kind, russian, _english) in NEW_WARNINGS.items():
        banner = raise_warning(page, code)
        expect(page, f"{banner} > div:first-child", russian, f"{code} in Russian")
        ct.check(f"banner {kind}" in (page.get_attribute(banner, "class") or ""), f"{code} is a '{kind}' banner")
        shot(page, f"warning-{code.lower()}")
        clear_warning(page, code)

    page.goto(f"{BASE}/index.html?scenario=recording&lang=en")
    page.wait_for_selector("#stopBtn:enabled", timeout=15000)
    page.wait_for_timeout(500)
    for code, (_kind, _russian, english) in NEW_WARNINGS.items():
        banner = raise_warning(page, code)
        expect(page, f"{banner} > div:first-child", english, f"{code} in English")
        clear_warning(page, code)
    banner = raise_warning(page, "sourceSilentWhilePlaying")
    page.locator(banner).get_by_role("button", name="All PC audio").click()
    page.wait_for_selector('#recStatus:has-text("All PC audio")', timeout=3000)
    banner = raise_warning(page, "sourceSilentWhilePlaying")
    expect(page, f"{banner} > div:first-child", PC_SILENT_EN, "the whole PC silent, in English")
    ct.check(buttons(page, banner) == ["Record Zoom", "Record Google Chrome", "Hide"], f"English app choices: {buttons(page, banner)}")
    shot(page, "warning-whole-pc-silent-english")


WALKS = (
    ("signin-browser", walk_signin_browser),
    ("signin-email", walk_signin_email),
    ("signin-english", walk_signin_english),
    ("signin-methods", walk_signin_methods),
    ("onboarding-signin", walk_onboarding_signin),
    ("session-expired", walk_session_expired),
    ("session-expired-upload", walk_session_expired_upload),
    ("microphones", walk_microphones),
    ("privacy", walk_privacy),
    ("settings-notes", walk_settings_notes),
    ("warnings", walk_warnings),
)


def main() -> int:
    global BASE
    SHOTS.mkdir(parents=True, exist_ok=True)
    for old in SHOTS.glob("*.png"):
        if re.match(r"^(\d\d-[a-z0-9-]+|failure-[a-z-]+)\.png$", old.name):
            old.unlink()
    print("building the production bundle")
    ct.npm_build()
    ct.check(not ct.bundle_has_marker(ct.UI / "dist"), f"production ui/dist/assets/*.js must not contain {ct.MARKER}")
    print("building the mock bundle")
    ct.npm_build("--mode", "mock", "--outDir", str(OUT), "--emptyOutDir")
    ct.check(ct.bundle_has_marker(OUT), f"mock bundle must contain {ct.MARKER}")

    port = ct.free_port()
    server = subprocess.Popen([sys.executable, "-I", "-c", ct.SERVER, str(port), str(OUT), ct.CSP])
    try:
        ct.wait_for_port(port, server)
        BASE = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            try:
                context = browser.new_context(viewport={"width": 360, "height": 520}, device_scale_factor=2, locale="ru-RU")
                context.add_init_script("Object.freeze(Object.prototype)")
                for name, walk in WALKS:
                    page = context.new_page()
                    ct.watch(page, name)
                    try:
                        walk(page)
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

    print(f"walks={len(WALKS)} screenshots={len(shots)} dir={SHOTS}")
    for name in shots:
        print(f"  {name}")
    print(f"console_problems={len(ct.problems)}")
    for line in ct.problems:
        print(f"  {line}")
    print(f"external_requests={len(ct.external)}")
    for line in ct.external:
        print(f"  {line}")
    print(f"failed_checks={len(ct.failures)}")
    if ct.failures or ct.problems or ct.external:
        print("FOUNDER ANSWERS UI CHECK FAILED")
        return 1
    print("FOUNDER ANSWERS UI CHECK OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
