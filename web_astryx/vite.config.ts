import {defineConfig} from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  server: {
    port: 5173,
    proxy: {
      '/health': 'http://127.0.0.1:3000',
      '/tools': 'http://127.0.0.1:3000',
      '/sessions': 'http://127.0.0.1:3000',
      '/transcripts': 'http://127.0.0.1:3000',
      '/memories': 'http://127.0.0.1:3000',
      '/audit': 'http://127.0.0.1:3000',
      '/files': 'http://127.0.0.1:3000',
    },
  },
  build: {
    target: 'es2022',
    sourcemap: false,
    cssCodeSplit: false,
  },
});
