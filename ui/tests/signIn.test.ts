// Sign-in in the window (founder answer 13; research F.4-F.6): the methods offered, every error in both languages,
// attempts and waits, and how a sign-in state moves the steps.
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/signIn.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import type { Account, IpcError, LoginError, LoginMethod, LoginPhase, LoginState } from '../src/contract/ipc.ts';
import { commandErrorText } from '../src/app/displayRules.ts';
import {
  applyLoginState,
  canSignIn,
  clockText,
  codeReady,
  isOpenPhase,
  isPending,
  loginErrorText,
  secondFactorErrorText,
  sessionExpired,
  signInIssueText,
  signInMethods,
  START,
  waitText,
  type SignInFlow,
} from '../src/app/signInRules.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

const NBSP = '\u00a0';
const NOW = Date.UTC(2026, 11, 26, 12, 0, 0);

// The members of a string union of the frozen contract, read from its source: a code added there fails here until
// the window has words for it.
function contractUnion(name: string): string[] {
  const source = readFileSync(new URL('../src/contract/ipc.ts', import.meta.url), 'utf8');
  const found = new RegExp(String.raw`export type ${name} =([^;]*);`).exec(source);
  assert.ok(found, `${name} is declared in ipc.ts`);
  return [...found[1].matchAll(/'([A-Za-z]+)'/g)].map((m) => m[1]);
}

function state(method: LoginMethod, phase: LoginPhase, extra: Partial<LoginState> = {}): LoginState {
  return {
    method,
    phase,
    expiresAtMs: null,
    email: null,
    retryAfterMs: null,
    message: null,
    error: null,
    attemptsRemaining: null,
    codeLength: null,
    ...extra,
  };
}

function account(extra: Partial<Account> = {}): Account {
  return {
    signedIn: false,
    localMode: false,
    loginAvailable: true,
    loginMethods: ['browser', 'emailCode'],
    sessionExpired: false,
    email: null,
    plan: null,
    creditsBalance: null,
    freeCapSeconds: null,
    creditsPerMinute: null,
    checkedAtMs: null,
    ...extra,
  };
}

// Research F.6: the texts of the codes without a number or a time in them, word for word.
const F6: Record<string, [string, string]> = {
  invalidEmail: ['Enter a valid e-mail address.', 'Введите корректный адрес e-mail.'],
  codeExpired: ['The code has expired. Send a new one.', 'Срок действия кода истёк. Отправьте новый.'],
  declined: ['Sign-in was declined in the browser.', 'Вход отклонён в браузере.'],
  linkExpired: ['The sign-in request has expired. Start again.', 'Запрос на вход устарел. Начните заново.'],
  deviceMismatch: [
    'The browser confirmation did not reach this app. Try again or use an e-mail code.',
    'Подтверждение из браузера не дошло до приложения. Попробуйте снова или войдите по коду из письма.',
  ],
  guestAccount: [
    'Sign in to your IronMemo account in the browser (not as a guest), then try again.',
    'Войдите в браузере в свой аккаунт IronMemo (не как гость) и попробуйте снова.',
  ],
  accountDisabled: ['This account is disabled. Contact IronMemo support.', 'Этот аккаунт отключён. Обратитесь в поддержку IronMemo.'],
  registrationClosed: ['New accounts cannot be created right now.', 'Создать новый аккаунт сейчас нельзя.'],
  finishOnWeb: [
    'Finish setting up your account at app.ironmemo.com, then sign in here.',
    'Завершите настройку аккаунта на app.ironmemo.com и войдите здесь.',
  ],
  unavailable: ['This sign-in method is unavailable right now. Try the other one.', 'Этот способ входа сейчас недоступен. Попробуйте другой.'],
  network: ['No connection to IronMemo. Check the internet and try again.', 'Нет связи с IronMemo. Проверьте интернет и попробуйте снова.'],
  unexpected: ['Sign-in failed. Try again.', 'Не удалось войти. Попробуйте снова.'],
};

test('every sign-in error has a Russian and an English text', () => {
  const codes = contractUnion('LoginError');
  assert.equal(codes.length, 15, codes.join(' | '));
  for (const code of codes) {
    const error = code as LoginError;
    // The step-error phases of each code: codeSent for the e-mail code, failed for the rest (the text is the same).
    const s = state('emailCode', 'failed', { error, attemptsRemaining: 3, retryAfterMs: NOW + 90_000, message: 'server fallback' });
    const texts = [loginErrorText(ru, s, NOW), loginErrorText(en, s, NOW)];
    for (const text of texts) {
      assert.ok(text && text.length > 10, `${code}: ${text}`);
      assert.notEqual(text, 'server fallback', `${code} has its own words`);
      // A two-word code ("tooManyAttempts") would show up as itself; a one-word one may be a plain word of the text.
      if (/[A-Z]/.test(code)) assert.ok(!text.includes(code), `${code} is not shown as a code: ${text}`);
    }
    const [russian, english] = texts as [string, string];
    assert.notEqual(russian, english, code);
    assert.match(russian, /[а-яё]/i, `${code} reads in Russian: ${russian}`);
    assert.doesNotMatch(english, /[а-яё]/i, `${code} reads in English: ${english}`);
    if (F6[code]) {
      assert.equal(english, F6[code][0], `${code} (en) is the F.6 text`);
      assert.equal(russian, F6[code][1], `${code} (ru) is the F.6 text`);
    }
  }
  // Without a code: a failed step and an expired request or code have their words too.
  assert.equal(loginErrorText(ru, state('browser', 'failed'), NOW), F6.unexpected[1]);
  assert.equal(loginErrorText(en, state('browser', 'expired'), NOW), F6.linkExpired[0]);
  assert.equal(loginErrorText(ru, state('emailCode', 'expired'), NOW), F6.codeExpired[1]);
  assert.equal(loginErrorText(ru, state('browser', 'waitingForBrowser'), NOW), null);
  // A code added after this build: the English fallback, else the generic text; never the code itself.
  const future = 'serverMaintenance' as unknown as LoginError;
  assert.equal(loginErrorText(ru, state('emailCode', 'failed', { error: future, message: 'Paused for maintenance.' }), NOW), 'Paused for maintenance.');
  assert.equal(loginErrorText(ru, state('emailCode', 'failed', { error: future }), NOW), F6.unexpected[1]);
});

test('a wrong code says how many attempts are left', () => {
  const wrong = (n: number | null, phase: LoginPhase = 'codeSent') =>
    state('emailCode', phase, { error: 'invalidCode', attemptsRemaining: n, codeLength: 6 });
  assert.equal(loginErrorText(ru, wrong(4), NOW), 'Код не подходит. Проверьте последнее письмо. Осталось попыток: 4.');
  assert.equal(loginErrorText(en, wrong(4), NOW), 'That code is not right. Check the latest e-mail. 4 attempts left.');
  assert.equal(loginErrorText(en, wrong(1), NOW), 'That code is not right. Check the latest e-mail. 1 attempt left.');
  assert.equal(loginErrorText(ru, wrong(null), NOW), 'Код не подходит. Проверьте последнее письмо.');
  // In the second-factor step the code comes from the authenticator app, not from the e-mail.
  assert.equal(
    loginErrorText(ru, wrong(2, 'twoFactorRequired'), NOW),
    'Код не подходит. Проверьте код в приложении-аутентификаторе или введите резервный код. Осталось попыток: 2.',
  );
  assert.ok(!loginErrorText(en, wrong(2, 'twoFactorRequired'), NOW)?.includes('e-mail'));
});

test('wait times read as minutes and seconds', () => {
  assert.equal(waitText(ru, 270_000), `4${NBSP}мин 30${NBSP}с`);
  assert.equal(waitText(en, 270_000), `4${NBSP}min 30${NBSP}s`);
  assert.equal(waitText(en, 45_000), `45${NBSP}s`);
  assert.equal(waitText(ru, 120_000), `2${NBSP}мин`);
  assert.equal(waitText(en, 5_400_000), `1${NBSP}h 30${NBSP}min`);
  // Rounded up: never "0 s", never a minute too short.
  assert.equal(waitText(ru, 1), `1${NBSP}с`);
  assert.equal(waitText(ru, 59_001), `1${NBSP}мин`);
  assert.equal(waitText(en, 3_599_500), `1${NBSP}h`);
  assert.equal(waitText(en, 3_600_001), `1${NBSP}h 1${NBSP}min`);
  assert.equal(waitText(en, 7_199_000), `2${NBSP}h`);
  // In the texts: counted down to retryAfterMs (Unix ms), and "now" once the wait is over.
  const limited = state('emailCode', 'failed', { error: 'rateLimited', retryAfterMs: NOW + 270_000 });
  assert.equal(loginErrorText(ru, limited, NOW), `Слишком много запросов кода. Повторите через 4${NBSP}мин 30${NBSP}с.`);
  assert.equal(loginErrorText(en, limited, NOW + 225_000), `Too many codes requested. Try again in 45${NBSP}s.`);
  assert.equal(loginErrorText(ru, limited, NOW + 270_000), 'Слишком много запросов кода. Теперь можно запросить новый.');
  const locked = state('emailCode', 'codeSent', { error: 'tooManyAttempts', retryAfterMs: NOW + 300_000 });
  assert.equal(loginErrorText(en, locked, NOW), `Too many attempts. Try again in 5${NBSP}min.`);
  assert.equal(loginErrorText(ru, locked, NOW + 301_000), 'Слишком много попыток. Теперь можно повторить.');
  assert.equal(loginErrorText(ru, { ...locked, retryAfterMs: null }, NOW), 'Слишком много попыток. Повторите позже.');
});

test('the countdown reads as a clock', () => {
  assert.equal(clockText(299_001), '5:00');
  assert.equal(clockText(4_000), '0:04');
  assert.equal(clockText(65_500), '1:06');
  assert.equal(clockText(0), '0:00');
  assert.equal(clockText(-5_000), '0:00');
  assert.equal(clockText(3_600_000), '1:00:00');
  assert.equal(ru.signIn.expiresIn(clockText(299_001)), 'Запрос действует ещё 5:00');
});

test('the sign-in choice offers only the methods the account lists', () => {
  assert.deepEqual(signInMethods(account()), ['browser', 'emailCode']);
  assert.deepEqual(signInMethods(account({ loginMethods: ['emailCode', 'browser'] })), ['emailCode', 'browser'], 'in the account order');
  assert.ok(!signInMethods(account()).includes('oauth'), 'OAuth only when listed');
  assert.deepEqual(signInMethods(account({ loginMethods: ['browser', 'emailCode', 'oauth'] })), ['browser', 'emailCode', 'oauth']);
  assert.deepEqual(signInMethods(account({ loginMethods: ['oauth'] })), ['oauth']);
  const odd = ['browser', 'qr', 'browser', 'emailCode'] as unknown as LoginMethod[];
  assert.deepEqual(signInMethods(account({ loginMethods: odd })), ['browser', 'emailCode'], 'once each, known methods only');
  assert.deepEqual(signInMethods(account({ loginMethods: [], loginAvailable: false })), []);
  assert.deepEqual(signInMethods(null), []);
  assert.equal(canSignIn(account()), true);
  assert.equal(canSignIn(account({ signedIn: true })), false, 'signed in');
  assert.equal(canSignIn(account({ loginMethods: [], loginAvailable: false })), false, 'no method');
  assert.equal(canSignIn(null), false);
  // The two methods side by side, in plain words.
  assert.equal(ru.signIn.methods.browser, 'Подтвердить в браузере');
  assert.equal(ru.signIn.methods.emailCode, 'Войти по коду из письма');
  assert.equal(en.signIn.methods.browser, 'Confirm in the browser');
  assert.equal(en.signIn.methods.emailCode, 'Sign in with an e-mail code');
});

// Every string a dictionary can show, functions called with sample arguments.
function allTexts(value: unknown, out: string[] = []): string[] {
  if (typeof value === 'string') out.push(value);
  else if (typeof value === 'function') {
    for (const args of [[2], ['communications'], ['X', 'Y'], [null]]) {
      try {
        allTexts((value as (...a: unknown[]) => unknown)(...args), out);
      } catch {
        // A sample argument of the wrong kind: another one covers the text.
      }
    }
  } else if (value && typeof value === 'object') for (const v of Object.values(value)) allTexts(v, out);
  return out;
}

test('what the person reads names no protocol', () => {
  for (const [lang, t] of [['ru', ru], ['en', en]] as const) {
    for (const text of allTexts(t)) {
      assert.doesNotMatch(text, /\bOAuth\b|\bTOTP\b|\bQR\b|\bPKCE\b|\bOTP\b/i, `${lang}: ${text}`);
    }
  }
  assert.equal(en.signIn.secondFactor, 'Enter the code from your authenticator app, or a backup code');
  assert.equal(ru.signIn.secondFactor, 'Введите код из приложения-аутентификатора или резервный код');
  assert.equal(en.signIn.newAccount, 'No account yet? One will be created for this e-mail.');
  assert.equal(ru.signIn.newAccount, 'Нет аккаунта? Он будет создан для этого e-mail.');
});

test('the second-factor step names the authenticator app and an expired challenge starts again', () => {
  const expired = state('emailCode', 'expired', { error: 'codeExpired' });
  assert.equal(secondFactorErrorText(ru, expired, NOW), F6.linkExpired[1]);
  assert.equal(secondFactorErrorText(en, expired, NOW), F6.linkExpired[0]);
  const wrong = state('emailCode', 'twoFactorRequired', { error: 'invalidCode', attemptsRemaining: 4 });
  assert.equal(secondFactorErrorText(en, wrong, NOW), loginErrorText(en, wrong, NOW));
  const exhausted = state('emailCode', 'failed', { error: 'tooManyAttempts', retryAfterMs: NOW + 60_000 });
  assert.equal(secondFactorErrorText(ru, exhausted, NOW), `Слишком много попыток. Повторите через 1${NBSP}мин.`);
  assert.equal(secondFactorErrorText(ru, state('emailCode', 'twoFactorRequired'), NOW), null);
});

test('a code is sent only at the width the server expects', () => {
  assert.equal(codeReady('123456', 6), true);
  assert.equal(codeReady('12345', 6), false);
  assert.equal(codeReady('1234567', 6), false);
  assert.equal(codeReady('12345a', 6), false);
  assert.equal(codeReady('', 6), false);
  // Width unknown: 4 to 8 digits (research F.5).
  assert.equal(codeReady('1234', null), true);
  assert.equal(codeReady('12345678', null), true);
  assert.equal(codeReady('123', null), false);
  assert.equal(codeReady('123456789', null), false);
});

test('a refused sign-in command gets the window\'s words', () => {
  const refused = (code: IpcError['code'], message: string): IpcError => ({ code, message });
  const text = (e: IpcError) => commandErrorText(ru, e);
  assert.equal(signInIssueText(ru, refused('invalidState', 'no sign-in code was requested'), text), ru.signIn.noAttempt);
  assert.equal(signInIssueText(en, refused('unsupported', 'sign-in with an e-mail code is not available in this build'), text), F6.unavailable[0]);
  assert.equal(signInIssueText(ru, refused('invalidArgument', 'email is empty'), text), 'Неверное значение.');
  assert.equal(signInIssueText(ru, refused('internal', 'the sign-in worker stopped'), text), ru.errors.internal);
});

const BROWSER: SignInFlow = { ...START, view: 'browser', method: 'browser' };
const EMAIL: SignInFlow = { ...START, view: 'email', method: 'emailCode', email: 'alex@example.com' };

test('a sign-in state moves only the step it belongs to', () => {
  const waiting = state('browser', 'waitingForBrowser', { expiresAtMs: NOW + 300_000 });
  assert.deepEqual(applyLoginState(BROWSER, waiting), { ...BROWSER, state: waiting });
  // An answer of another method (an OAuth attempt, an e-mail code) does not change the browser step, and back.
  assert.equal(applyLoginState(BROWSER, state('oauth', 'waitingForBrowser')), BROWSER);
  assert.equal(applyLoginState(BROWSER, state('emailCode', 'codeSent')), BROWSER);
  assert.equal(applyLoginState(EMAIL, waiting), EMAIL);
  // The e-mail steps: code sent, then the second factor; a refusal stays on its step and says why.
  const sent = state('emailCode', 'codeSent', { email: 'a***@example.com', codeLength: 6, attemptsRemaining: 5 });
  const code = applyLoginState(EMAIL, sent);
  assert.equal(code.view, 'code');
  assert.equal(code.email, 'alex@example.com', 'the typed address stays for a resend');
  const second = applyLoginState(code, state('emailCode', 'twoFactorRequired', { codeLength: 6 }));
  assert.equal(second.view, 'secondFactor');
  const refused = state('emailCode', 'failed', { error: 'invalidEmail' });
  assert.deepEqual(applyLoginState(EMAIL, refused), { ...EMAIL, state: refused });
  // Before a method is chosen nothing moves; a success ends any step, whatever the method.
  assert.equal(applyLoginState(START, sent), START);
  for (const flow of [START, BROWSER, EMAIL, code, second]) {
    assert.equal(applyLoginState(flow, state('oauth', 'succeeded', { email: 'alex@example.com' })).view, 'done');
  }
});

test('a late cancellation does not undo the step the person is on', () => {
  // "Use an e-mail code instead" cancels the browser attempt; its Cancelled event arrives on the e-mail step.
  assert.equal(applyLoginState(EMAIL, state('browser', 'cancelled')), EMAIL);
  const code: SignInFlow = { ...EMAIL, view: 'code', state: state('emailCode', 'codeSent') };
  assert.equal(applyLoginState(code, state('emailCode', 'cancelled')), code);
});

test('the window cancels only what the shell still holds open', () => {
  for (const phase of contractUnion('LoginPhase') as LoginPhase[]) {
    assert.equal(isOpenPhase(phase), ['waitingForBrowser', 'codeSent', 'twoFactorRequired'].includes(phase), phase);
  }
  assert.equal(isPending({ ...BROWSER, state: state('browser', 'waitingForBrowser') }), true);
  assert.equal(isPending({ ...BROWSER, state: state('browser', 'failed', { error: 'declined' }) }), false);
  assert.equal(isPending({ ...EMAIL, view: 'code', state: state('emailCode', 'codeSent') }), true);
  assert.equal(isPending({ ...EMAIL, view: 'secondFactor', state: state('emailCode', 'twoFactorRequired') }), true);
  assert.equal(isPending(EMAIL), false, 'the address step holds nothing open');
  assert.equal(isPending(START), false);
});

test('the session-expired banner shows only while the stored sign-in has expired', () => {
  assert.equal(sessionExpired(account({ sessionExpired: true })), true);
  assert.equal(sessionExpired(account({ sessionExpired: true, signedIn: true })), false, 'signed in again');
  assert.equal(sessionExpired(account()), false);
  assert.equal(sessionExpired(null), false);
  assert.equal(ru.session.expired, 'Сессия истекла. Войдите снова, чтобы отправлять записи.');
  assert.equal(en.session.expired, 'Your session has expired. Sign in again to upload.');
});
