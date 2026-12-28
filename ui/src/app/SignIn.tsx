// Sign-in in the window (founder answer 13; research F.4-F.6): the methods the account offers, side by side; the
// browser confirmation with its countdown; the e-mail code with resend, attempts and the second-factor step; every
// error in the window's words. The shell drives the steps: the answers of start_login, request_login_code and
// submit_login_code, and AppEvent::Login (model.login). Also the "session expired" banner (founder answer 30 А).
import { useEffect, useRef, useState } from 'react';
import type { LinkTarget, LoginMethod, LoginState } from '../contract/ipc';
import { Banner, useClock } from './components';
import { call, toIpcError } from './ipc';
import { useModel } from './model';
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
  type SignInFlow as Flow,
} from './signInRules';

function ErrorLine({ text }: { text: string | null }) {
  return text ? (
    <p className="err-text" role="alert" id="siError">
      {text}
    </p>
  ) : null;
}

/** The sign-in steps. `onSignedIn` runs a moment after the sign-in succeeded (the sheet closes itself with it). */
export function SignInFlow({ onSignedIn }: { onSignedIn?: () => void }) {
  const m = useModel();
  const { t } = m;
  const s = t.signIn;
  const methods = signInMethods(m.account);
  const [flow, setFlow] = useState<Flow>(START);
  const [busy, setBusy] = useState(false);
  const [issue, setIssue] = useState<string | null>(null);
  const [email, setEmail] = useState('');
  const [code, setCode] = useState('');
  const now = useClock(flow.view !== 'choose' && flow.view !== 'done');

  // AppEvent::Login: only the states that arrive after this flow appeared (an older one belongs to an earlier sign-in).
  const seen = useRef(m.login);
  useEffect(() => {
    const next = m.login;
    if (!next || next === seen.current) return;
    seen.current = next;
    setFlow((f) => applyLoginState(f, next));
  }, [m.login]);

  // A sign-in finished another way (an OAuth return arrives only as an Account event) ends the flow as well.
  const signedIn = m.account?.signedIn === true;
  const wasSignedIn = useRef(signedIn);
  useEffect(() => {
    if (signedIn && !wasSignedIn.current) setFlow((f) => (f.view === 'done' ? f : { ...f, view: 'done' }));
    wasSignedIn.current = signedIn;
  }, [signedIn]);

  useEffect(() => {
    if (flow.view !== 'done' || !onSignedIn) return undefined;
    const id = setTimeout(onSignedIn, 900);
    return () => clearTimeout(id);
  }, [flow.view, onSignedIn]);

  // Every command and every move away starts a new turn: an answer from an earlier turn is late. A late answer that
  // opened an attempt after the person left the step is cancelled; one overtaken by a newer command is dropped.
  const turn = useRef(0);
  const leftAt = useRef(-1);
  const leave = () => {
    turn.current += 1;
    leftAt.current = turn.current;
  };

  // Leaving the steps (the sheet closes, the first-run dialog moves on) stops what the shell still holds open; not
  // after a sign-in that went through (its Account event may arrive before the Login one).
  const pending = useRef(false);
  pending.current = isPending(flow) && !signedIn;
  useEffect(
    () => () => {
      turn.current += 1;
      leftAt.current = turn.current;
      // Best effort: the window part is gone.
      if (pending.current) void call('cancel_login').catch(() => undefined);
    },
    [],
  );

  const run = async (work: () => Promise<LoginState>) => {
    turn.current += 1;
    const mine = turn.current;
    setBusy(true);
    setIssue(null);
    try {
      const state = await work();
      if (turn.current === mine || state.phase === 'succeeded') setFlow((f) => applyLoginState(f, state));
      else if (leftAt.current === turn.current && isOpenPhase(state.phase)) void call('cancel_login').catch(() => undefined);
    } catch (err) {
      if (turn.current === mine) setIssue(signInIssueText(t, toIpcError(err), m.errorText));
    } finally {
      if (turn.current === mine) setBusy(false);
    }
  };
  /** Go to another step; an attempt this view holds open is cancelled. */
  const moveTo = (next: Flow) => {
    if (isPending(flow)) void call('cancel_login').catch(m.fail);
    leave();
    setBusy(false);
    setIssue(null);
    setCode('');
    setFlow(next);
  };
  // No cancel before a start: a new attempt replaces the old one in the shell, and a cancel racing the start could
  // stop the new one.
  const startBrowser = (method: LoginMethod) => {
    setIssue(null);
    setCode('');
    setFlow({ ...START, view: 'browser', method });
    void run(() => call('start_login', { method }));
  };
  const toEmail = () => moveTo({ ...START, view: 'email', method: 'emailCode' });
  const back = () => moveTo(START);
  const sendCode = (address: string) => {
    setCode('');
    setFlow((f) => ({ ...f, email: address }));
    void run(() => call('request_login_code', { email: address }));
  };
  const submitCode = (value: string) => {
    setCode('');
    void run(() => call('submit_login_code', { code: value }));
  };
  const openLink = (target: LinkTarget) => void call('open_link', { target }).catch(m.fail);
  const cancelButton = (
    <button type="button" className="btn" id="siCancel" onClick={back}>
      {s.cancel}
    </button>
  );

  if (flow.view === 'choose') {
    return (
      <div className="si" data-view="choose">
        <div className="si-methods" role="group" aria-label={s.choose}>
          {methods.map((method) => (
            <button
              key={method}
              type="button"
              className="btn si-method"
              data-method={method}
              disabled={busy}
              onClick={() => (method === 'emailCode' ? toEmail() : startBrowser(method))}
            >
              {s.methods[method]}
            </button>
          ))}
        </div>
        <ErrorLine text={issue} />
      </div>
    );
  }

  if (flow.view === 'browser') {
    const method = flow.method ?? 'browser';
    const st = flow.state;
    const emailToo = methods.includes('emailCode');
    const useEmail = (primary: boolean) =>
      emailToo ? (
        <button type="button" className={`btn${primary ? ' primary' : ''}`} id="siUseEmail" onClick={toEmail}>
          {s.useEmail}
        </button>
      ) : null;
    const tryAgain = (primary: boolean) => (
      <button type="button" className={`btn${primary ? ' primary' : ''}`} id="siTryAgain" disabled={busy} onClick={() => startBrowser(method)}>
        {s.tryAgain}
      </button>
    );
    const backButton = (
      <button type="button" className="btn" id="siBack" onClick={back}>
        {s.back}
      </button>
    );
    if (issue) {
      return (
        <div className="si" data-view="browser-issue">
          <ErrorLine text={issue} />
          <div className="acts">
            {tryAgain(true)}
            {useEmail(false)}
            {backButton}
          </div>
        </div>
      );
    }
    if (!st) {
      return (
        <div className="si" data-view="browser-starting">
          <p className="muted" role="status" id="siStarting">
            {s.starting}
          </p>
          <div className="acts">{cancelButton}</div>
        </div>
      );
    }
    const left = st.phase === 'waitingForBrowser' && st.expiresAtMs !== null ? st.expiresAtMs - now : null;
    // The shell ends a request at its deadline; until that answer arrives the window already says so.
    const result: LoginState | null =
      st.phase === 'failed' || st.phase === 'expired'
        ? st
        : left !== null && left <= 0
          ? { ...st, phase: 'expired', error: 'linkExpired' }
          : null;
    if (result) {
      // The confirmation did not reach this app: the e-mail code is the way out (F.4).
      const mismatch = result.error === 'deviceMismatch' && emailToo;
      return (
        <div className="si" data-view="browser-result">
          <ErrorLine text={loginErrorText(t, result, now)} />
          <div className="acts">
            {mismatch ? useEmail(true) : tryAgain(true)}
            {mismatch ? tryAgain(false) : useEmail(false)}
            {backButton}
          </div>
        </div>
      );
    }
    const oauth = method === 'oauth';
    return (
      <div className="si" data-view="browser-waiting" id="siWaiting">
        <h3>{oauth ? s.oauthTitle : s.browserTitle}</h3>
        <p className="muted">{oauth ? s.oauthHint : s.browserHint}</p>
        {left !== null && (
          <p className="si-countdown" id="siCountdown" aria-live="off">
            {s.expiresIn(clockText(left))}
          </p>
        )}
        {st.error === 'network' ? (
          // Polling goes on until the deadline (F.4): a quiet note, not an error.
          <p className="muted" id="siNetwork">
            {s.connectionLost}
          </p>
        ) : (
          <ErrorLine text={loginErrorText(t, st, now)} />
        )}
        <div className="acts">
          <button type="button" className="btn primary" id="siOpenAgain" disabled={busy} onClick={() => startBrowser(method)}>
            {s.openAgain}
          </button>
          {useEmail(false)}
          {cancelButton}
        </div>
        {!oauth && <p className="muted">{s.browserStuck}</p>}
      </div>
    );
  }

  if (flow.view === 'email') {
    // Too many codes requested for this address: sending waits until the server allows it (another address may not).
    const st = flow.state;
    const waitLeft = st?.error === 'rateLimited' && st.retryAfterMs !== null ? st.retryAfterMs - now : 0;
    const canSend = email.trim() !== '' && !busy && waitLeft <= 0;
    const failed = st ? loginErrorText(t, st, now) : null;
    return (
      <form
        className="si"
        data-view="email"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          if (canSend) sendCode(email.trim());
        }}
      >
        <label className="field">
          <span className="muted">{s.emailLabel}</span>
          <input
            id="siEmail"
            className="input"
            type="email"
            autoComplete="email"
            inputMode="email"
            spellCheck={false}
            maxLength={254}
            autoFocus
            value={email}
            onChange={(e) => {
              setEmail(e.target.value);
              // A refused address: its error goes away while the person corrects it.
              if (flow.state || issue) {
                setIssue(null);
                setFlow((f) => ({ ...f, state: null }));
              }
            }}
          />
        </label>
        <p className="muted" id="siNewAccount">
          {s.newAccount}{' '}
          {s.agreeLead}
          <button type="button" className="link" id="siTerms" onClick={() => openLink({ kind: 'terms' })}>
            {s.terms}
          </button>
          {s.agreeJoin}
          <button type="button" className="link" id="siPrivacy" onClick={() => openLink({ kind: 'privacy' })}>
            {s.privacy}
          </button>
          {s.agreeTail}
        </p>
        <ErrorLine text={issue ?? failed} />
        <div className="acts">
          <button type="submit" className="btn primary" id="siSend" disabled={!canSend}>
            {s.sendCode}
          </button>
          {methods.length > 1 && (
            <button type="button" className="btn" id="siBack" onClick={back}>
              {s.back}
            </button>
          )}
        </div>
      </form>
    );
  }

  if (flow.view === 'code' && flow.state) {
    const st = flow.state;
    const length = st.codeLength;
    const waitLeft = st.retryAfterMs === null ? 0 : st.retryAfterMs - now;
    const locked = st.error === 'tooManyAttempts' && waitLeft > 0;
    // An expired code cannot be typed any more: only a new one helps (F.5: the step stays and offers the resend).
    const expired = st.phase === 'expired' || st.error === 'codeExpired';
    const entering = st.phase === 'codeSent' && !expired;
    const canSubmit = entering && !busy && !locked && codeReady(code, length);
    const resendLabel = waitLeft > 0 ? s.resendIn(clockText(waitLeft)) : expired ? s.sendNew : s.resend;
    return (
      <div className="si" data-view="code">
        <p className="si-sent" id="siCodeSent">
          {s.codeSentTo(st.email ?? flow.email)}
        </p>
        {entering && (
          <form
            className="si"
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              if (canSubmit) submitCode(code);
            }}
          >
            <label className="field">
              <span className="muted" id="siCodeLabel">
                {s.codeLabel(length)}
              </span>
              <input
                id="siCode"
                className="input code"
                inputMode="numeric"
                autoComplete="one-time-code"
                // Room for a pasted "123 456": the browser cuts at maxLength before the digits are picked out.
                maxLength={32}
                autoFocus
                value={code}
                onChange={(e) => setCode(e.target.value.replace(/\D/g, '').slice(0, length ?? 8))}
              />
            </label>
            <button type="submit" className="btn primary" id="siSubmit" disabled={!canSubmit}>
              {s.submit}
            </button>
          </form>
        )}
        <ErrorLine text={issue ?? loginErrorText(t, st, now)} />
        {st.phase === 'failed' ? (
          <div className="acts">
            <button type="button" className="btn primary" id="siRestart" onClick={toEmail}>
              {s.startAgain}
            </button>
            {st.error === 'finishOnWeb' && (
              <button type="button" className="btn" id="siOpenWeb" onClick={() => openLink({ kind: 'webApp' })}>
                {s.openWebApp}
              </button>
            )}
          </div>
        ) : (
          <div className="acts">
            <button
              type="button"
              className={`btn${expired ? ' primary' : ''}`}
              id="siResend"
              disabled={busy || waitLeft > 0}
              onClick={() => sendCode(flow.email)}
            >
              {resendLabel}
            </button>
            <button type="button" className="btn" id="siChange" onClick={toEmail}>
              {s.changeEmail}
            </button>
          </div>
        )}
        <p className="muted">{s.noEmail}</p>
      </div>
    );
  }

  if (flow.view === 'secondFactor' && flow.state) {
    const st = flow.state;
    const lockLeft = st.error === 'tooManyAttempts' && st.retryAfterMs !== null ? st.retryAfterMs - now : 0;
    const entering = st.phase === 'twoFactorRequired';
    const value = code.trim();
    const canSubmit = entering && !busy && lockLeft <= 0 && value !== '';
    return (
      <div className="si" data-view="second-factor">
        {entering && (
          <form
            className="si"
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              if (canSubmit) submitCode(value);
            }}
          >
            <label className="field">
              <span id="siSecondLabel">{s.secondFactor}</span>
              <input
                id="siSecond"
                className="input code"
                autoComplete="one-time-code"
                autoCapitalize="characters"
                spellCheck={false}
                maxLength={64}
                autoFocus
                value={code}
                onChange={(e) => setCode(e.target.value.replace(/\s+/g, ''))}
              />
            </label>
            <div className="acts">
              <button type="submit" className="btn primary" id="siSubmit" disabled={!canSubmit}>
                {s.submit}
              </button>
              {cancelButton}
            </div>
          </form>
        )}
        <ErrorLine text={issue ?? secondFactorErrorText(t, st, now)} />
        {!entering && (
          <div className="acts">
            <button type="button" className="btn primary" id="siRestart" onClick={toEmail}>
              {s.startAgain}
            </button>
          </div>
        )}
      </div>
    );
  }

  // done
  const who = flow.state?.phase === 'succeeded' && flow.state.email ? flow.state.email : (m.account?.email ?? null);
  return (
    <p className="check" role="status" id="siDone">
      ✓ {who ? s.signedInAs(who) : s.signedIn}
    </p>
  );
}

/** The sign-in sheet over the window (Settings, the saved card and the session-expired banner open it). */
export function SignInSheet() {
  const m = useModel();
  const close = m.closeSignIn;
  const sheet = useRef<HTMLDivElement>(null);
  useEffect(() => {
    // Keyboard focus moves into the sheet; Escape closes it.
    sheet.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [close]);
  return (
    <div className="modal" role="dialog" aria-modal="true" aria-label={m.t.signIn.title} id="signin">
      <div className="sheet" ref={sheet} tabIndex={-1}>
        <div className="sheet-head">
          <h2>{m.t.signIn.title}</h2>
          <button type="button" className="gear" id="siClose" aria-label={m.t.signIn.close} title={m.t.signIn.close} onClick={close}>
            ×
          </button>
        </div>
        <SignInFlow onSignedIn={close} />
      </div>
    </div>
  );
}

/** "Session expired, sign in again" while the stored sign-in has expired (Account.sessionExpired). */
export function SessionExpiredBanner() {
  const m = useModel();
  const account = m.account;
  if (!sessionExpired(account)) return null;
  const actions = canSignIn(account) ? [{ label: m.t.session.signIn, onClick: m.openSignIn }] : [];
  return (
    <Banner kind="warn" testId="session-expired" actions={actions}>
      {m.t.session.expired}
    </Banner>
  );
}
