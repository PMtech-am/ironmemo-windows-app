// "История" tab (docs/05 3.4): recordings with status pills, row actions and bookmarks.
import { useEffect, useRef, useState } from 'react';
import type { RecordingInfo } from '../contract/ipc';
import { Banner, MoreIcon } from './components';
import { stoppedByError, uploadErrorText } from './displayRules';
import { stopError, stopErrorText } from './endOfRecording';
import { hms, when } from './format';
import { call, isEngineMissing } from './ipc';
import { useModel } from './model';
import { exportRecording, retryQueued, statusPill, uploadPercent, uploadRecording } from './RecordTab';
import { SessionExpiredBanner } from './SignIn';
import { canSignIn, sessionExpired } from './signInRules';

function HistoryItem({ r }: { r: RecordingInfo }) {
  const m = useModel();
  const { t } = m;
  const [menu, setMenu] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [cancelAsk, setCancelAsk] = useState(false);
  // While an export IPC is in flight the three export buttons are disabled: a second click would
  // otherwise race with the first and write two copies of the same recording (30.12 session: two
  // identical WAVs 3 s apart). The ref guards against double-clicks faster than a re-render.
  const [exporting, setExporting] = useState(false);
  const exportingRef = useRef(false);
  const pill = statusPill(t, r, uploadPercent(m, r.id));
  const running = r.state === 'recording' || r.state === 'paused';
  const doExport = async (format: 'mp3' | 'opus' | 'wav') => {
    if (exportingRef.current) return;
    exportingRef.current = true;
    setExporting(true);
    try {
      await exportRecording(m, r.id, format);
    } finally {
      exportingRef.current = false;
      setExporting(false);
    }
  };
  // A recording without audio (an engine error before anything was sealed) has nothing to upload or export (D103).
  const uploadable = r.durationMs > 0;
  const canSend = uploadable && (r.state === 'savedLocal' || r.state === 'interrupted' || r.state === 'queued');
  const canCancelUpload = r.state === 'uploading' || r.state === 'queued';
  // The cause of a failed upload (a sign-in change in the window's words, founder answer 30 А), or of the engine error
  // that stopped an `interrupted` recording (D103). A recording repaired after a crash carries the repair text
  // instead, which its pill already says (WP2a2).
  const stopped = stoppedByError(r) ? stopError(r) : null;
  const errorText = stopped ? stopErrorText(t, stopped) : r.state === 'failed' ? uploadErrorText(t, r.lastError) : null;

  const send = async () => {
    if (!m.account?.signedIn) {
      // Signed out: the sign-in sheet, where the build offers a way to sign in.
      if (canSignIn(m.account)) m.openSignIn();
      else m.notify(t.errors.authRequired, 4000);
      return;
    }
    if (r.state === 'failed') m.notify(t.history.retrying);
    if (await uploadRecording(m, r.id)) m.refreshRecordings();
  };
  const remove = async () => {
    try {
      await call('delete_local_recording', { id: r.id });
      m.notify(t.history.deleted);
      if (m.saved?.id === r.id) m.setSaved(null);
      m.refreshRecordings();
    } catch (err) {
      m.fail(err);
    } finally {
      setConfirm(false);
      setMenu(false);
    }
  };
  const cancelSend = async () => {
    try {
      await call('cancel_upload', { id: r.id });
      m.refreshRecordings();
    } catch (err) {
      m.fail(err);
    } finally {
      setCancelAsk(false);
    }
  };

  return (
    <li className="hitem" data-rec={r.id}>
      <div className="top">
        <span className="ttl">
          <b>{r.title}</b>
        </span>
        <span className={`pill ${pill.cls}`}>{pill.text}</span>
      </div>
      <span className="muted">
        {when(r.createdAtMs, t)} · {r.sourceLabel} · {hms(r.durationMs)}
      </span>
      {r.bookmarks.length > 0 && (
        <span className="muted">
          {t.history.bookmarks}: {r.bookmarks.map((b) => (b.label ? `${hms(b.atMs)} — ${b.label}` : hms(b.atMs))).join('; ')}
        </span>
      )}
      {errorText && (
        <span className="muted err-text" title={stopped && errorText !== stopped ? stopped : undefined}>
          {errorText}
        </span>
      )}
      {confirm ? (
        <Banner
          kind="warn"
          actions={[
            { label: t.common.delete, onClick: () => void remove() },
            { label: t.common.cancel, onClick: () => setConfirm(false) },
          ]}
        >
          {r.state === 'uploaded' ? t.history.deleteConfirmUploaded : t.history.deleteConfirm}
        </Banner>
      ) : cancelAsk ? (
        <Banner
          kind="warn"
          actions={[
            { label: t.history.cancelUploadConfirm, onClick: () => void cancelSend() },
            { label: t.history.cancelUploadKeep, onClick: () => setCancelAsk(false) },
          ]}
        >
          {t.history.cancelUploadAsk}
        </Banner>
      ) : (
        <div className="grid">
          {r.state === 'failed' && uploadable && (
            <button type="button" className="btn primary" data-retry={r.id} onClick={() => void send()}>
              {t.common.retry}
            </button>
          )}
          {canSend && (
            <button type="button" className="btn" data-send={r.id} onClick={() => void send()}>
              {t.history.send}
            </button>
          )}
          {canCancelUpload && (
            <button type="button" className="btn" data-cancel-upload={r.id} onClick={() => setCancelAsk(true)}>
              {t.history.cancelUpload}
            </button>
          )}
          {uploadable && (
            <button type="button" className="btn" data-exp={r.id} disabled={running || exporting} onClick={() => void doExport('mp3')}>
              {exporting ? t.saved.exporting : t.history.export}
            </button>
          )}
          <button
            type="button"
            className="btn icon"
            aria-label={t.history.menu(r.title)}
            aria-expanded={menu}
            title={t.common.more}
            onClick={() => setMenu((v) => !v)}
          >
            <MoreIcon />
          </button>
        </div>
      )}
      {menu && !confirm && !cancelAsk && (
        <div className="menu" role="menu">
          {uploadable && (
            <button type="button" role="menuitem" data-exp-opus={r.id} onClick={() => void doExport('opus')} disabled={running || exporting}>
              {exporting ? t.saved.exporting : t.saved.exportOpus}
            </button>
          )}
          {uploadable && (
            <button type="button" role="menuitem" onClick={() => void doExport('wav')} disabled={running || exporting}>
              {exporting ? t.saved.exporting : t.saved.exportWav}
            </button>
          )}
          <button type="button" role="menuitem" onClick={() => void call('open_recordings_folder', { id: r.id }).catch(m.fail)}>
            {t.saved.openFolder}
          </button>
          {r.remoteId && (
            <button
              type="button"
              role="menuitem"
              onClick={() => void call('open_link', { target: { kind: 'recording', remoteId: r.remoteId ?? '' } }).catch(m.fail)}
            >
              {t.saved.openInWeb}
            </button>
          )}
          <button type="button" role="menuitem" className="danger-text" disabled={running} onClick={() => setConfirm(true)}>
            {t.history.deleteLocal}
          </button>
        </div>
      )}
    </li>
  );
}

export function HistoryTab() {
  const m = useModel();
  const { t, recordings, recordingsError } = m;
  const { refreshRecordings } = m;
  useEffect(() => {
    refreshRecordings();
  }, [refreshRecordings]);
  // While the sign-in has expired its own banner says why uploads stop (founder answer 30 А), not "upload failed".
  const expired = sessionExpired(m.account);
  const offline = m.warnings.find((w) => w.code === 'offline' || (w.code === 'uploadFailed' && !expired)) ?? null;
  return (
    <main className="content" id="view">
      <p className="sec-title">{t.history.title}</p>
      <SessionExpiredBanner />
      {offline && (
        <Banner kind={offline.code === 'offline' ? 'info' : 'err'} actions={[{ label: t.warnings.retryNow, onClick: () => void retryQueued(m) }]}>
          {offline.code === 'offline' ? t.warnings.offline : t.warnings.uploadFailed}
        </Banner>
      )}
      {recordingsError ? (
        <Banner kind="info">{isEngineMissing(recordingsError) ? t.engine.historyMissing : m.errorText(recordingsError)}</Banner>
      ) : recordings === null ? (
        <p className="muted">{t.common.loading}</p>
      ) : recordings.length === 0 ? (
        <p className="muted">{t.history.empty}</p>
      ) : (
        <ul className="hist">
          {recordings.map((r) => (
            <HistoryItem key={r.id} r={r} />
          ))}
        </ul>
      )}
    </main>
  );
}
