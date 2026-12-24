import '@astryxdesign/core/reset.css';
import '@astryxdesign/core/astryx.css';

import {StrictMode, useState} from 'react';
import {createRoot} from 'react-dom/client';
import {Theme} from '@astryxdesign/core/theme';
import {ToastViewport} from '@astryxdesign/core/Toast';
import {themes, defaultThemeSlug, themeModes} from '../astryx-themes.js';
import XgbotAstryxWorkbench from './pages/ai-chat';

type ThemeSlug = keyof typeof themes;

function RootApp() {
  const [slug, setSlug] = useState<ThemeSlug>(defaultThemeSlug as ThemeSlug);
  const mode = (themeModes as Record<string, 'light' | 'dark' | 'system'>)[slug] ?? 'light';

  return (
    <Theme theme={themes[slug]} mode={mode}>
      <ToastViewport />
      <XgbotAstryxWorkbench
        themeSlug={slug}
        onToggleTheme={() => setSlug(prev => (prev === 'neutral' ? 'gothic' : 'neutral'))}
      />
    </Theme>
  );
}

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <RootApp />
  </StrictMode>,
);
