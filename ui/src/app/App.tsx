// Main window 360x520 (docs/05 section 3): header, the three tabs, toast, first-run dialog.
import type { Account } from '../contract/ipc';
import type { Dict } from '../i18n';
import { GearIcon } from './components';
import { HistoryTab } from './HistoryTab';
import { ModelProvider, useModel, type Tab } from './model';
import { Onboarding } from './Onboarding';
import { RecordTab } from './RecordTab';
import { SettingsTab } from './SettingsTab';
import { SignInSheet } from './SignIn';

function creditsPill(t: Dict, account: Account | null): { text: string; gray: boolean } {
  if (!account || !account.signedIn) return { text: t.header.local, gray: true };
  if (account.freeCapSeconds !== null) return { text: t.header.free(account.creditsBalance), gray: false };
  if (account.creditsBalance !== null) return { text: t.header.credits(account.creditsBalance), gray: false };
  return { text: account.plan ?? t.header.signedIn, gray: false };
}

function Header() {
  const m = useModel();
  const pill = creditsPill(m.t, m.account);
  return (
    <header className="hdr">
      <div className="glyph" aria-hidden="true">
        IM
      </div>
      <div className="title">{m.t.appName}</div>
      <span className={`pill${pill.gray ? ' gray' : ''}`} id="planPill">
        {pill.text}
      </span>
      <button type="button" className="gear" aria-label={m.t.header.settings} title={m.t.header.settings} onClick={() => m.setTab('settings')}>
        <GearIcon />
      </button>
    </header>
  );
}

function Tabs() {
  const m = useModel();
  const tabs: [Tab, string][] = [
    ['record', m.t.tabs.record],
    ['history', m.t.tabs.history],
    ['settings', m.t.tabs.settings],
  ];
  return (
    <nav className="tabs" role="tablist">
      {tabs.map(([id, label]) => (
        <button
          key={id}
          type="button"
          role="tab"
          data-tab={id}
          aria-selected={m.tab === id}
          className={m.tab === id ? 'on' : ''}
          onClick={() => m.setTab(id)}
        >
          {label}
        </button>
      ))}
    </nav>
  );
}

function Shell() {
  const m = useModel();
  return (
    <div className="app" id="app">
      <Header />
      {!m.ready ? (
        <main className="content">
          <p className="muted">{m.t.common.loading}</p>
        </main>
      ) : m.tab === 'record' ? (
        <RecordTab />
      ) : m.tab === 'history' ? (
        <HistoryTab />
      ) : (
        <SettingsTab />
      )}
      <Tabs />
      {m.toast && (
        <div className="toast" role="status" key={m.toast.id} id="toast">
          {m.toast.text}
        </div>
      )}
      {m.ready && m.onboarding && <Onboarding />}
      {m.ready && m.signInOpen && !m.onboarding && <SignInSheet />}
    </div>
  );
}

export function App() {
  return (
    <ModelProvider>
      <Shell />
    </ModelProvider>
  );
}
