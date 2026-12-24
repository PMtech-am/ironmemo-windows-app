// Skeleton entry at the contract freeze; the ui-and-tray leaf replaces it with the real app (ui/src/app).
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import './styles.css';
import { IPC_VERSION } from './contract/ipc';

const root = document.getElementById('root');
if (root) {
  createRoot(root).render(
    <StrictMode>
      <main className="p-4 text-sm">IronMemo Recorder · IPC v{IPC_VERSION}</main>
    </StrictMode>,
  );
}
