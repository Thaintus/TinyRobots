export type ThemeMode = 'dark' | 'light';

const STORAGE_KEY = 'tinyrobots_theme';

function detectInitialTheme(): ThemeMode {
  if (typeof document !== 'undefined') {
    const attr = document.documentElement.dataset.theme;
    if (attr === 'light' || attr === 'dark') return attr;
  }
  if (typeof window !== 'undefined') {
    try {
      const saved = window.localStorage.getItem(STORAGE_KEY);
      if (saved === 'light' || saved === 'dark') return saved;
    } catch {
      // ignore storage errors
    }
    if (window.matchMedia?.('(prefers-color-scheme: light)').matches) {
      return 'light';
    }
  }
  return 'dark';
}

function applyThemeToDom(mode: ThemeMode) {
  if (typeof document === 'undefined') return;
  document.documentElement.dataset.theme = mode;
  document.documentElement.style.colorScheme = mode;
  const meta = document.querySelector('meta[name="theme-color"]');
  if (meta) {
    meta.setAttribute('content', mode === 'light' ? '#f4f6f9' : '#080d18');
  }
}

class ThemeStore {
  mode = $state<ThemeMode>(detectInitialTheme());

  constructor() {
    applyThemeToDom(this.mode);
  }

  set(next: ThemeMode) {
    if (this.mode === next) return;
    this.mode = next;
    applyThemeToDom(next);
    try {
      window.localStorage.setItem(STORAGE_KEY, next);
    } catch {
      // ignore storage errors
    }
  }

  toggle() {
    this.set(this.mode === 'dark' ? 'light' : 'dark');
  }
}

export const theme = new ThemeStore();
