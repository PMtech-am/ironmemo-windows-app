// Entry of indicator.html (window label "indicator", capability "indicator").
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import './indicator.css';
import { Indicator } from './Indicator';

async function boot() {
  if (import.meta.env.MODE === 'mock') {
    const mock = await import('../../dev/mock');
    mock.install('indicator');
  }
  const root = document.getElementById('root');
  if (root) {
    createRoot(root).render(
      <StrictMode>
        <Indicator />
      </StrictMode>,
    );
  }
}

void boot();
