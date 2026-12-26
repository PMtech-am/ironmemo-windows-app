// Sign-in in the window (founder answer 13; research F.4-F.6): which methods to offer, the words for every sign-in
// error, wait times, and how a sign-in state moves the steps. Plain TypeScript with type-only imports, so
// `node --test ui/tests/signIn.test.ts` runs it without a build.
import type { Account, IpcError, LoginMethod, LoginPhase, LoginState } from '../contract/ipc';
import type { Dict } from '../i18n';

const KNOWN_METHODS: readonly LoginMethod[] = ['browser', 'emailCode', 'oauth'];

/**
 * The methods to offer: the ones the account lists, in its order, each once. A method this build does not know is left
 * out, and nothing is added: OAuth appears only when the shell lists it (answer 13: it is the fallback).
 */
export function signInMethods(account: Pick<Account, 'loginMethods'> | null): LoginMethod[] {
  const out: LoginMethod[] = [];
  for (const method of account?.loginMethods ?? []) {
    if (KNOWN_METHODS.includes(method) && !out.includes(method)) out.push(method);
  }
  return out;
}

/** The person can sign in from this window: signed out, and the account offers at least one method. */
export function canSignIn(account: Pick<Account, 'signedIn' | 'loginMethods'> | null): boolean {
  return !!account && !account.signedIn && signInMethods(account).length > 0;
}

/** The stored sign-in expired and the person has not signed in again (founder answer 30 А). */
export function sessionExpired(account: Pick<Account, 'signedIn' | 'sessionExpired'> | null): boolean {
  return !!account && account.sessionExpired && !account.signedIn;
}

/** No-break space: a number never wraps apart from its unit in the narrow window. */
const NBSP = '\u00a0';

/**
 * A wait in words, for the "try again in {time}" texts: "4 мин 30 с", "45 s", "1 h 30 min". Rounded up to the second
 * (at least one); above an hour to the minute. A number never wraps apart from its unit.
 */
export function waitText(t: Dict, ms: number): string {
  const u = t.units;
  const total = Math.max(1, Math.ceil(ms / 1000));
  if (total >= 3600) {
    let hours = Math.floor(total / 3600);
    let minutes = Math.ceil((total % 3600) / 60);
    if (minutes === 60) {
      hours += 1;
      minutes = 0;
    }
    return minutes ? `${hours}${NBSP}${u.hours} ${minutes}${NBSP}${u.minutes}` : `${hours}${NBSP}${u.hours}`;
  }
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  if (!minutes) return `${seconds}${NBSP}${u.seconds}`;
  return seconds ? `${minutes}${NBSP}${u.minutes} ${seconds}${NBSP}${u.seconds}` : `${minutes}${NBSP}${u.minutes}`;
}

/** A countdown as a clock, rounded up to the second: "4:59", "0:07", "1:00:00"; never below "0:00". */
export function clockText(ms: number): string {
  const total = Math.max(0, Math.ceil(ms / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = String(total % 60).padStart(2, '0');
  return hours ? `${hours}:${String(minutes).padStart(2, '0')}:${seconds}` : `${minutes}:${seconds}`;
}

type ErrorState = Pick<LoginState, 'method' | 'phase' | 'error' | 'attemptsRemaining' | 'retryAfterMs' | 'message'>;

/**
 * The words for why a sign-in step did not go through (F.6), or null when it did. `now` is Unix ms: the waits of
 * `tooManyAttempts` and `rateLimited` count down to `retryAfterMs`. The server's own text never reaches the person: the
 * shell sends only the code, and `message` (an English fallback) is used only for a code this build does not know.
 */
export function loginErrorText(t: Dict, state: ErrorState, now: number): string | null {
  const e = t.signIn.errors;
  const error = state.error;
  if (!error) {
    if (state.phase === 'failed') return e.unexpected;
    if (state.phase === 'expired') return state.method === 'emailCode' ? e.codeExpired : e.linkExpired;
    return null;
  }
  const left = state.retryAfterMs === null ? null : state.retryAfterMs - now;
  switch (error) {
    case 'invalidCode': {
      // In the second-factor step the code comes from the authenticator app, not from the e-mail.
      const base = state.phase === 'twoFactorRequired' ? e.invalidSecondFactor : e.invalidCode;
      return state.attemptsRemaining === null ? base : `${base} ${e.attemptsLeft(state.attemptsRemaining)}`;
    }
    case 'tooManyAttempts':
      return left === null ? e.tooManyAttemptsLater : left > 0 ? e.tooManyAttempts(waitText(t, left)) : e.tooManyAttemptsNow;
    case 'rateLimited':
      return left === null ? e.rateLimitedLater : left > 0 ? e.rateLimited(waitText(t, left)) : e.rateLimitedNow;
    case 'invalidEmail':
      return e.invalidEmail;
    case 'codeExpired':
      return e.codeExpired;
    case 'declined':
      return e.declined;
    case 'linkExpired':
      return e.linkExpired;
    case 'deviceMismatch':
      return e.deviceMismatch;
    case 'guestAccount':
      return e.guestAccount;
    case 'accountDisabled':
      return e.accountDisabled;
    case 'registrationClosed':
      return e.registrationClosed;
    case 'finishOnWeb':
      return e.finishOnWeb;
    case 'unavailable':
      return e.unavailable;
    case 'network':
      return e.network;
    case 'unexpected':
      return e.unexpected;
  }
  // A code added to the contract after this build: its English fallback, else the generic text.
  return state.message ?? e.unexpected;
}

/**
 * The words in the second-factor step. An expired challenge (`expired` or `codeExpired`) means the whole sign-in starts
 * again (research F.5 point 4), so it reads as an expired request instead of "send a new code"; a wrong code names the
 * authenticator app (see loginErrorText).
 */
export function secondFactorErrorText(t: Dict, state: ErrorState, now: number): string | null {
  if (state.phase === 'expired' || state.error === 'codeExpired') return t.signIn.errors.linkExpired;
  return loginErrorText(t, state, now);
}

/** A phase in which the shell holds an attempt open (the window cancels it when it leaves). */
export function isOpenPhase(phase: LoginPhase): boolean {
  return phase === 'waitingForBrowser' || phase === 'codeSent' || phase === 'twoFactorRequired';
}

/**
 * The words for a sign-in command the shell refused (IpcError: no sign-in in progress, a method this build does not
 * offer, an empty value, an internal error). `errorText` gives any other refusal the text of its code.
 */
export function signInIssueText(t: Dict, e: IpcError, errorText: (e: IpcError) => string): string {
  switch (e.code) {
    case 'invalidState':
      return t.signIn.noAttempt;
    case 'unsupported':
      return t.signIn.errors.unavailable;
    case 'network':
      return t.signIn.errors.network;
    default:
      return errorText(e);
  }
}

/** A typed code may be sent: digits only, exactly the expected width, or 4 to 8 digits when the width is unknown. */
export function codeReady(code: string, length: number | null): boolean {
  if (!/^\d+$/.test(code)) return false;
  return length === null ? code.length >= 4 && code.length <= 8 : code.length === length;
}

// ---------------------------------------------------------------------------------------------
// Steps of the sign-in flow
// ---------------------------------------------------------------------------------------------

export type SignInView = 'choose' | 'browser' | 'email' | 'code' | 'secondFactor' | 'done';

export interface SignInFlow {
  view: SignInView;
  /** The attempt the view follows: browser or OAuth in 'browser', the e-mail code in 'email', 'code', 'secondFactor'. */
  method: LoginMethod | null;
  /** The latest state of that attempt (null before its first answer). */
  state: LoginState | null;
  /** The address the person typed; a resend uses it (the server answers with a masked one, which is only shown). */
  email: string;
}

export const START: SignInFlow = { view: 'choose', method: null, state: null, email: '' };

/**
 * Where a sign-in state moves the steps: the answer of start_login, request_login_code or submit_login_code, or an
 * AppEvent::Login. Only states of the attempt the view follows count. A sign-in that succeeded ends the flow whatever
 * the method (the shell may finish one started elsewhere). `cancelled` never moves the steps: the window cancels its
 * own attempts and has moved on before that event arrives, so a late one must not undo the step the person is on.
 */
export function applyLoginState(flow: SignInFlow, s: LoginState): SignInFlow {
  if (s.phase === 'succeeded') return { ...flow, view: 'done', method: s.method, state: s };
  if (s.phase === 'cancelled') return flow;
  switch (flow.view) {
    case 'browser':
      return s.method === flow.method ? { ...flow, state: s } : flow;
    case 'email':
    case 'code':
    case 'secondFactor':
      if (s.method !== 'emailCode') return flow;
      if (s.phase === 'codeSent') return { ...flow, view: 'code', state: s };
      if (s.phase === 'twoFactorRequired') return { ...flow, view: 'secondFactor', state: s };
      // failed or expired: the step stays and says why.
      return { ...flow, state: s };
    case 'choose':
    case 'done':
      return flow;
  }
}

/** The view waits for something the shell still holds open (the window cancels it when it closes or moves away). */
export function isPending(flow: SignInFlow): boolean {
  const phase = flow.state?.phase;
  return (
    (flow.view === 'browser' && phase === 'waitingForBrowser') ||
    (flow.view === 'code' && phase === 'codeSent') ||
    (flow.view === 'secondFactor' && phase === 'twoFactorRequired')
  );
}
