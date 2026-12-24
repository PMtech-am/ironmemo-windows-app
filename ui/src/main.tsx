// Entry of index.html (main window, label "main"). The dev mock is bundled only for `vite build --mode mock`.
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import './styles.css';
import { App } from './app/App';

async function boot() {
  if (import.meta.env.MODE === 'mock') {
    const mock = await import('./dev/mock');
    mock.install('main');
  }
  const root = document.getElementById('root');
  if (root) {
    createRoot(root).render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
  }
}

void boot();
