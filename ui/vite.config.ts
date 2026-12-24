import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

// Tauri serves the built files from ui/dist; the dev server is used only by `tauri dev`.
// Two pages: the main window (index.html) and the floating recording indicator (indicator.html).
// `--mode mock` builds the click-through bundle with the IPC mock (src/dev/mock.ts); production never contains it.
export default defineConfig({
  plugins: [react(), tailwindcss()],
  clearScreen: false,
  server: { port: 5173, strictPort: true },
  build: {
    outDir: 'dist',
    target: 'es2022',
    sourcemap: false,
    rolldownOptions: {
      input: {
        main: fileURLToPath(new URL('./index.html', import.meta.url)),
        indicator: fileURLToPath(new URL('./indicator.html', import.meta.url)),
      },
    },
  },
});
