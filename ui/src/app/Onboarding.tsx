// First run (docs/05 section 5): sign-in or local mode, sound check, consent.
import { useEffect, useRef, useState } from 'react';
import type { SelfTestKind } from '../contract/ipc';
import { VuMeters } from './components';
import { remoteSessionHint } from './displayRules';
import { call } from './ipc';
import { openMicrophonePrivacy } from './microphones';
import { useModel } from './model';
import { initialMic } from './RecordTab';
import { SignInFlow } from './SignIn';
import { canSignIn } from './signInRules';

type TestState = { phase: 'idle' } | { phase: 'running'; left: number } | { phase: 'ok' } | { phase: 'fail'; text: string };

function Steps({ step }: { step: number }) {
  const m = useModel();
  return (
    <div className="steps" role="progressbar" aria-valuemin={1} aria-valuemax={3} aria-valuenow={step} aria-label={m.t.onboarding.step(step)}>
      <i className="on" />
      <i className={step > 1 ? 'on' : ''} />
      <i className={step > 2 ? 'on' : ''} />
    </div>
  );
}

function StepLogin({ next }: { next: () => void }) {
  const m = useModel();
  const { t, account } = m;
  const signedIn = account?.signedIn === true;
  // A sign-in made in this step moves on by itself; one from before (the sound check re-run from Settings) waits for
  // "Next".
  const signedInBefore = useRef(signedIn).current;
  useEffect(() => {
    if (!signedIn || signedInBefore) return undefined;
    const id = setTimeout(next, 700);
    return () => clearTimeout(id);
  }, [signedIn, signedInBefore, next]);
  const local = async () => {
    if (await m.updateSettings({ localMode: true })) next();
  };
  return (
    <>
      <h2>{t.onboarding.step1Title}</h2>
      <p className="muted">{t.onboarding.step1Text}</p>
      {signedIn ? (
        <p className="check" id="onbSignedIn" role="status">
          ✓ {account?.email ? t.signIn.signedInAs(account.email) : t.onboarding.signedIn}
        </p>
      ) : canSignIn(account) ? (
        <SignInFlow />
      ) : account ? (
        <p className="muted">{t.onboarding.loginUnavailable}</p>
      ) : null}
      {signedIn ? (
        <button type="button" className="btn" id="onbNext1" onClick={next}>
          {t.common.next}
        </button>
      ) : (
        <button type="button" className="btn" id="onbLocal" onClick={() => void local()}>
          {t.onboarding.continueLocal}
        </button>
      )}
    </>
  );
}

function StepSound({ next }: { next: () => void }) {
  const m = useModel();
  const { t } = m;
  const [mic, setMic] = useState<TestState>({ phase: 'idle' });
  const [clip, setClip] = useState<TestState>({ phase: 'idle' });
  const timer = useRef<ReturnType<typeof setInterval> | undefined>(undefined);
  useEffect(() => () => clearInterval(timer.current), []);
  const busy = mic.phase === 'running' || clip.phase === 'running';

  const runMic = async () => {
    setMic({ phase: 'running', left: 5 });
    clearInterval(timer.current);
    timer.current = setInterval(() => setMic((s) => (s.phase === 'running' && s.left > 1 ? { phase: 'running', left: s.left - 1 } : s)), 1000);
    try {
      const deviceId = m.selectedMic ?? initialMic(m.settings, m.microphones);
      const result = await call('run_self_test', { kind: 'microphone', deviceId: deviceId === '' ? null : deviceId });
      setMic(result.ok ? { phase: 'ok' } : { phase: 'fail', text: t.onboarding.micFail });
    } catch (err) {
      setMic({ phase: 'fail', text: m.errorText(err) });
    } finally {
      clearInterval(timer.current);
    }
  };
  // Below build 19041 there is no single-app capture: the clip checks "All PC audio" and says so.
  const pcOnly = m.caps?.processCapture === 'unavailable';
  const remote = remoteSessionHint(t, m.caps);
  const runClip = async () => {
    setClip({ phase: 'running', left: 0 });
    const kind: SelfTestKind = pcOnly ? 'systemLoopback' : 'processLoopback';
    try {
      const result = await call('run_self_test', { kind, deviceId: null });
      setClip(result.ok ? { phase: 'ok' } : { phase: 'fail', text: pcOnly ? t.onboarding.clipFailPc : t.onboarding.clipFail });
      // On experimental builds the shell stores the outcome (it unlocks single-app capture).
      m.reloadSettings();
    } catch (err) {
      setClip({ phase: 'fail', text: m.errorText(err) });
    }
  };

  const micLine =
    mic.phase === 'running' ? t.onboarding.speakNow(mic.left) : mic.phase === 'ok' ? t.onboarding.micOk : mic.phase === 'fail' ? mic.text : t.onboarding.micUntested;
  const clipLine =
    clip.phase === 'running'
      ? t.onboarding.clipPlaying
      : clip.phase === 'ok'
        ? pcOnly
          ? t.onboarding.clipOkPc
          : t.onboarding.clipOk
        : clip.phase === 'fail'
          ? clip.text
          : pcOnly
            ? t.onboarding.clipUntestedPc
            : t.onboarding.clipUntested;
  return (
    <>
      <h2>{t.onboarding.step2Title}</h2>
      <p className="muted">{t.onboarding.step2Text}</p>
      <VuMeters />
      <p id="onbStatus" className={mic.phase === 'ok' ? 'check' : mic.phase === 'fail' ? 'err-text' : 'muted'} role="status">
        {micLine}
      </p>
      {mic.phase === 'fail' && (
        <>
          {remote && (
            <p className="muted" id="onbRemoteHint">
              {remote}
            </p>
          )}
          {/* Windows may keep the microphone from desktop apps (founder answer 10): its privacy page, nothing else. */}
          <button type="button" className="btn" id="onbMicPrivacy" onClick={() => void openMicrophonePrivacy(call).catch(m.fail)}>
            {t.mic.privacySettings}
          </button>
        </>
      )}
      <p id="onbStatus2" className={clip.phase === 'ok' ? 'check' : clip.phase === 'fail' ? 'err-text' : 'muted'} role="status">
        {clipLine}
      </p>
      <button type="button" className="btn primary" id="onbMic" disabled={busy} onClick={() => void runMic()}>
        {mic.phase === 'fail' ? t.onboarding.tryAgain : t.onboarding.micTest}
      </button>
      <button type="button" className="btn" id="onbClip" disabled={busy} onClick={() => void runClip()}>
        {clip.phase === 'fail' ? t.onboarding.tryAgain : pcOnly ? t.onboarding.clipTestPc : t.onboarding.clipTest}
      </button>
      <button type="button" className="btn" id="onbNext2" disabled={busy} onClick={next}>
        {t.common.next}
      </button>
    </>
  );
}

function StepConsent() {
  const m = useModel();
  const { t } = m;
  const [ok, setOk] = useState(false);
  const done = async () => {
    if (await m.updateSettings({ onboardingCompleted: true })) {
      m.finishOnboarding();
      m.notify(t.onboarding.doneToast);
    }
  };
  return (
    <>
      <h2>{t.onboarding.step3Title}</h2>
      <p className="muted">{t.onboarding.step3Text}</p>
      <label className="checkline">
        <input type="checkbox" id="onbOk" checked={ok} onChange={(e) => setOk(e.target.checked)} /> {t.onboarding.understood}
      </label>
      <button type="button" className="btn primary" id="onbDone" disabled={!ok} onClick={() => void done()}>
        {t.onboarding.done}
      </button>
    </>
  );
}

export function Onboarding() {
  const m = useModel();
  const [step, setStep] = useState(1);
  const next = useRef(() => setStep((s) => Math.min(3, s + 1))).current;
  return (
    <div className="modal" role="dialog" aria-modal="true" aria-label={m.t.onboarding.dialog} id="onb">
      <div className="sheet" data-step={step}>
        <Steps step={step} />
        {step === 1 && <StepLogin next={next} />}
        {step === 2 && <StepSound next={next} />}
        {step === 3 && <StepConsent />}
      </div>
    </div>
  );
}
