import { getBridgeConfig, saveBridgeConfig } from '../background/api-client';
import type { NmhStatus } from '../background/nmh-client';
import { isThemeSetting, resolveTheme, ThemeSetting } from '../theme';

function msg(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || '';
  } catch {
    return '';
  }
}

const nmhPill = document.getElementById('nmh-pill')!;
const nmhStatusText = document.getElementById('nmh-status-text')!;
const nmhDetail = document.getElementById('nmh-detail')!;
const btnTestNmh = document.getElementById('btn-test-nmh') as HTMLButtonElement;

const chkIntercept = document.getElementById('chk-intercept') as HTMLInputElement;
const chkVideoOverlay = document.getElementById('chk-video-overlay') as HTMLInputElement;
const chkBypassKeys = document.getElementById('chk-bypass-keys') as HTMLInputElement;
const inpMinSizeKb = document.getElementById('inp-min-size-kb') as HTMLInputElement;
const inpExcludedDomains = document.getElementById('inp-excluded-domains') as HTMLTextAreaElement;
const inpExcludedExtensions = document.getElementById('inp-excluded-extensions') as HTMLInputElement;

const btnSave = document.getElementById('btn-save') as HTMLButtonElement;
const saveStatus = document.getElementById('save-status')!;

const mediaQuery = window.matchMedia('(prefers-color-scheme: light)');
let currentTheme: ThemeSetting = 'system';

function applyTheme(theme?: unknown): void {
  if (isThemeSetting(theme)) currentTheme = theme;
  document.documentElement.dataset.theme = resolveTheme(currentTheme, mediaQuery.matches, 'system');
}

function applyI18n(): void {
  applyTheme(undefined);
  document.documentElement.lang = chrome.i18n?.getUILanguage?.() || 'en';
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n]'))) el.textContent = msg(el.dataset.i18n!);
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-title]'))) el.title = msg(el.dataset.i18nTitle!);
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-aria]'))) el.setAttribute('aria-label', msg(el.dataset.i18nAria!));
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-placeholder]'))) {
    (el as HTMLInputElement | HTMLTextAreaElement).placeholder = msg(el.dataset.i18nPlaceholder!);
  }
}

function renderNmhStatus(status: NmhStatus): void {
  nmhPill.classList.toggle('online', status.available && status.daemonAwake);
  nmhPill.classList.toggle('offline', !(status.available && status.daemonAwake));
  if (status.available && status.daemonAwake) {
    nmhStatusText.textContent = msg('nmhStatusConnected');
    nmhDetail.textContent = msg('nmhDetailConnected');
  } else {
    nmhStatusText.textContent = msg('nmhStatusOffline');
    nmhDetail.textContent =
      status.lastError || msg('nmhDetailOffline');
  }
}

async function checkNmh(): Promise<void> {
  btnTestNmh.disabled = true;
  nmhStatusText.textContent = msg('nmhStatusChecking');
  const status = (await chrome.runtime.sendMessage({ type: 'PING_NMH' })) as NmhStatus;
  renderNmhStatus(status);
  btnTestNmh.disabled = false;
}

function parseList(raw: string): string[] {
  return raw
    .split(/[\n,]+/)
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
}

mediaQuery.addEventListener('change', () => applyTheme(undefined));

function requestState(): void {
  try {
    chrome.runtime.sendMessage({ type: 'GET_STATE' }, (resp) => {
      if (chrome.runtime.lastError) return;
      if (resp?.snapshot?.settings?.theme) applyTheme(resp.snapshot.settings.theme);
    });
  } catch {
    // Service worker not reachable yet; MAGICDOWN_STATE updates live later.
  }
}

chrome.runtime.onMessage.addListener((message) => {
  if (message?.type === 'MAGICDOWN_STATE') applyTheme(message.snapshot?.settings?.theme);
});

// Keep a port open so the service worker knows an extension UI is connected and
// pushes app theme changes live. Reconnect if the worker restarts while open.
const UI_RECONNECT_DELAY_MS = 500;
let uiPort: chrome.runtime.Port | null = null;
let uiReconnectTimer: number | null = null;

function connectUiPort(): void {
  if (uiReconnectTimer !== null) {
    clearTimeout(uiReconnectTimer);
    uiReconnectTimer = null;
  }
  try {
    const port = chrome.runtime.connect({ name: 'magicdown-ui' });
    uiPort = port;
    port.onDisconnect?.addListener(() => {
      if (uiPort === port) uiPort = null;
      scheduleUiReconnect();
    });
  } catch {
    uiPort = null;
    scheduleUiReconnect();
  }
}

function scheduleUiReconnect(): void {
  if (document.visibilityState === 'hidden') return;
  if (uiReconnectTimer !== null) return;
  uiReconnectTimer = window.setTimeout(() => {
    uiReconnectTimer = null;
    connectUiPort();
    requestState();
  }, UI_RECONNECT_DELAY_MS);
}

connectUiPort();
window.addEventListener('pagehide', () => {
  if (uiReconnectTimer !== null) {
    clearTimeout(uiReconnectTimer);
    uiReconnectTimer = null;
  }
  try {
    uiPort?.disconnect();
  } catch {
    // Extension context invalidated.
  }
  uiPort = null;
});
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible' && !uiPort) {
    connectUiPort();
    requestState();
  }
});

btnTestNmh.addEventListener('click', () => {
  void checkNmh();
});

btnSave.addEventListener('click', async () => {
  const minKb = Math.max(0, Number(inpMinSizeKb.value) || 0);
  const next = await saveBridgeConfig({
    interceptionEnabled: chkIntercept.checked,
    videoOverlayEnabled: chkVideoOverlay.checked,
    bypassKeyEnabled: chkBypassKeys.checked,
    minSizeBytes: Math.round(minKb * 1024),
    excludedDomains: parseList(inpExcludedDomains.value),
    excludedExtensions: parseList(inpExcludedExtensions.value).map((e) => e.replace(/^\./, '')),
  });
  await chrome.runtime.sendMessage({ type: 'SAVE_CONFIG', config: next });
  saveStatus.textContent = msg('savedNotice');
  setTimeout(() => {
    saveStatus.textContent = '';
  }, 2500);
});

void (async () => {
  applyI18n();
  requestState();
  const cfg = await getBridgeConfig();
  chkIntercept.checked = cfg.interceptionEnabled;
  chkVideoOverlay.checked = cfg.videoOverlayEnabled;
  chkBypassKeys.checked = cfg.bypassKeyEnabled;
  inpMinSizeKb.value = String(Math.round(cfg.minSizeBytes / 1024));
  inpExcludedDomains.value = cfg.excludedDomains.join('\n');
  inpExcludedExtensions.value = cfg.excludedExtensions.join(', ');
  await checkNmh();
})();
