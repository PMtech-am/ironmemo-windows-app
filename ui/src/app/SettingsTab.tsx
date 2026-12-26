// "Настройки" tab (docs/05 3.5). Every change goes through update_settings (only the changed field).
import { useState } from 'react';
import type { Language, LinkTarget, MicrophoneRole } from '../contract/ipc';
import { Switch } from './components';
import { remoteSessionHint, sharedFolderWarning } from './displayRules';
import { fileName } from './format';
import { call } from './ipc';
import { micOptions } from './microphones';
import { isActive, useModel } from './model';
import { canSignIn, sessionExpired } from './signInRules';

const MIC_ROLES: readonly MicrophoneRole[] = ['communications', 'console'];

const DURATION_HOURS = [1, 2, 3, 4, 6, 8];

export function SettingsTab() {
  const m = useModel();
  const { t, settings, account } = m;
  const [editingFolder, setEditingFolder] = useState(false);
  const [folder, setFolder] = useState('');
  const [busy, setBusy] = useState(false);
  if (!settings) {
    return (
      <main className="content" id="view">
        <p className="muted">{t.common.loading}</p>
      </main>
    );
  }
  const saveFolder = async () => {
    const next = folder.trim();
    if (next && next !== settings.recordingsDir) {
      if (!(await m.updateSettings({ recordingsDir: next }))) return;
      m.notify(t.settings.savedToast);
    }
    setEditingFolder(false);
  };
  const exportDiagnostics = async () => {
    setBusy(true);
    try {
      const result = await call('export_diagnostics');
      m.notify(t.settings.diagnosticsDone(fileName(result.path)), 5000);
    } catch (err) {
      m.fail(err);
    } finally {
      setBusy(false);
    }
  };
  const signOut = async () => {
    try {
      m.setAccount(await call('logout'));
      m.notify(t.settings.signedOut);
    } catch (err) {
      m.fail(err);
    }
  };
  const open = (target: LinkTarget) => void call('open_link', { target }).catch(m.fail);
  const hours = Math.round(settings.maxDurationMinutes / 60);
  const remote = remoteSessionHint(t, m.caps);
  const shared = sharedFolderWarning(t, settings);
  const expired = sessionExpired(account);
  const accountState = account?.signedIn
    ? t.settings.signedInAs(account.email ?? account.plan ?? t.header.signedIn)
    : expired
      ? t.session.expired
      : t.settings.notSignedIn;

  return (
    <main className="content" id="view">
      <p className="sec-title">{t.settings.title}</p>
      <div className="settings">
        <div className="set column">
          <label htmlFor="micSelSettings">{t.settings.microphone}</label>
          <select id="micSelSettings" value={settings.microphoneId} onChange={(e) => void m.updateSettings({ microphoneId: e.target.value })}>
            {micOptions(t, m.microphones, settings.defaultMicrophoneRole).map((option) => (
              <option key={option.value || 'default'} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
          {remote && (
            <small className="muted" id="remoteHintSettings">
              {remote}
            </small>
          )}
        </div>
        <label className="set">
          <span>
            {t.settings.micRole}
            <small className="muted block">{t.settings.micRoleHint}</small>
          </span>
          <select
            className="compact"
            id="micRoleSel"
            value={settings.defaultMicrophoneRole}
            onChange={(e) => void m.updateSettings({ defaultMicrophoneRole: e.target.value as MicrophoneRole })}
          >
            {MIC_ROLES.map((role) => (
              <option key={role} value={role}>
                {t.mic.roles[role]}
              </option>
            ))}
          </select>
        </label>
        <Switch
          label={t.settings.preferBuiltin}
          checked={settings.preferBuiltinMicrophone}
          onChange={(v) => void m.updateSettings({ preferBuiltinMicrophone: v })}
        />
        <Switch label={t.settings.vadCompaction} checked={settings.vadCompaction} onChange={(v) => void m.updateSettings({ vadCompaction: v })} />
        <div className="set column">
          <div className="set-line">
            <span>{t.settings.folder}</span>
            <span className="acts">
              <button type="button" className="btn small" onClick={() => void call('open_recordings_folder', { id: null }).catch(m.fail)}>
                {t.settings.folderOpen}
              </button>
              <button
                type="button"
                className="btn small"
                onClick={() => {
                  setFolder(settings.recordingsDir);
                  setEditingFolder((v) => !v);
                }}
              >
                {t.settings.folderChange}
              </button>
            </span>
          </div>
          {editingFolder ? (
            <input
              className="input"
              aria-label={t.settings.folder}
              title={t.settings.folderHint}
              value={folder}
              autoFocus
              onChange={(e) => setFolder(e.target.value)}
              onBlur={() => void saveFolder()}
              onKeyDown={(e) => {
                if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
                if (e.key === 'Escape') setEditingFolder(false);
              }}
            />
          ) : (
            <span className="muted path" title={settings.recordingsDir}>
              {settings.recordingsDir}
            </span>
          )}
          {shared && (
            <p className="warn-note" id="folderShared" role="note">
              {shared}
            </p>
          )}
        </div>
        <Switch label={t.settings.launchAtLogin} checked={settings.launchAtLogin} onChange={(v) => void m.updateSettings({ launchAtLogin: v })} />
        <Switch
          label={t.settings.autoUpload}
          checked={settings.autoUploadAfterStop}
          onChange={(v) => void m.updateSettings({ autoUploadAfterStop: v })}
        />
        <label className="set">
          <span>{t.settings.maxDuration}</span>
          <select
            className="compact"
            value={DURATION_HOURS.includes(hours) ? hours : 4}
            onChange={(e) => void m.updateSettings({ maxDurationMinutes: Number(e.target.value) * 60 })}
            aria-label={t.settings.maxDuration}
          >
            {DURATION_HOURS.map((h) => (
              <option key={h} value={h}>
                {t.settings.hours(h)}
              </option>
            ))}
          </select>
        </label>
        <label className="set">
          <span>{t.settings.language}</span>
          <select
            className="compact"
            id="langSel"
            value={settings.language}
            onChange={(e) => void m.updateSettings({ language: e.target.value as Language })}
            aria-label={t.settings.language}
          >
            <option value="auto">{t.settings.langAuto}</option>
            <option value="ru">{t.settings.langRu}</option>
            <option value="en">{t.settings.langEn}</option>
          </select>
        </label>
        <div className="set column">
          <span>{t.settings.hotkeys}</span>
          <span className="muted hk">
            {t.settings.hkStartStop}: <kbd>{settings.hotkeys.startStop}</kbd> · {t.settings.hkBookmark}: <kbd>{settings.hotkeys.bookmark}</kbd> ·{' '}
            {t.settings.hkPause}: <kbd>{settings.hotkeys.pauseResume}</kbd>
          </span>
        </div>
        <div className="set">
          <span>
            {t.settings.soundCheck}
            <small className="muted block">{t.settings.soundCheckHint}</small>
          </span>
          <button type="button" className="btn small" disabled={isActive(m.status.phase)} onClick={() => m.showOnboarding()}>
            {t.settings.soundCheckButton}
          </button>
        </div>
        <div className="set">
          <span>
            {t.settings.diagnostics}
            <small className="muted block">{t.settings.diagnosticsHint}</small>
          </span>
          <button type="button" className="btn small" id="diagBtn" disabled={busy} onClick={() => void exportDiagnostics()}>
            {t.settings.diagnosticsButton}
          </button>
        </div>
        <div className="set column">
          {/* Windows lowers other sounds for calls when a recording opens the microphone (founder answer 18). */}
          <details id="duckingHelp">
            <summary>{t.settings.duckingTitle}</summary>
            <p className="muted">{t.settings.duckingText}</p>
          </details>
        </div>
        <div className="set column">
          <span>{t.settings.account}</span>
          <span className={expired ? 'err-text' : 'muted'} id="accountState">
            {accountState}
          </span>
          {account?.signedIn ? (
            <button type="button" className="btn" id="logoutBtn" onClick={() => void signOut()}>
              {t.settings.signOut}
            </button>
          ) : canSignIn(account) ? (
            <button type="button" className="btn primary" id="loginBtn" onClick={m.openSignIn}>
              {t.settings.signIn}
            </button>
          ) : (
            <span className="muted">{t.settings.loginUnavailable}</span>
          )}
        </div>
      </div>
      <div className="foot">
        {m.appInfo && (
          <span className="muted">{t.settings.version(m.appInfo.appVersion, m.appInfo.osBuild, m.appInfo.distribution)}</span>
        )}
        <span className="links">
          <a role="button" tabIndex={0} onClick={() => open({ kind: 'privacy' })} onKeyDown={(e) => e.key === 'Enter' && open({ kind: 'privacy' })}>
            {t.settings.privacy}
          </a>
          <a role="button" tabIndex={0} onClick={() => open({ kind: 'terms' })} onKeyDown={(e) => e.key === 'Enter' && open({ kind: 'terms' })}>
            {t.settings.terms}
          </a>
          <a role="button" tabIndex={0} onClick={() => open({ kind: 'help' })} onKeyDown={(e) => e.key === 'Enter' && open({ kind: 'help' })}>
            {t.settings.help}
          </a>
        </span>
      </div>
    </main>
  );
}
