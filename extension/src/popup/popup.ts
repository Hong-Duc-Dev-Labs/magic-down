import {
  autoPairDaemon,
  checkDaemonHealth,
  DaemonSnapshot,
  DownloadSnapshot,
  getBridgeConfig,
} from '../background/api-client';
import { resolveTheme } from '../theme';
import { syncCards } from './sync-cards';

const statusPill = document.getElementById('status-pill')!;
const statusLabel = document.getElementById('status-label')!;
const globalSpeed = document.getElementById('global-speed')!;
const viewDownloads = document.getElementById('view-downloads')!;
const viewSettings = document.getElementById('view-settings')!;
const chkIntercept = document.getElementById('chk-intercept') as HTMLInputElement;
const chkVideoOverlay = document.getElementById('chk-video-overlay') as HTMLInputElement;
const inpPort = document.getElementById('inp-port') as HTMLInputElement;
const inpToken = document.getElementById('inp-token') as HTMLInputElement;
const pairingStatus = document.getElementById('pairing-status')!;

function msg(key: string, substitutions?: string[]): string {
  try { return chrome.i18n?.getMessage?.(key, substitutions) || ''; } catch { return ''; }
}
function applyI18n(): void {
  document.documentElement.lang = chrome.i18n?.getUILanguage?.() || 'en';
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n]'))) el.textContent = msg(el.dataset.i18n!);
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-title]'))) el.title = msg(el.dataset.i18nTitle!);
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-aria]'))) el.setAttribute('aria-label', msg(el.dataset.i18nAria!));
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-placeholder]'))) {
    (el as HTMLInputElement | HTMLTextAreaElement).placeholder = msg(el.dataset.i18nPlaceholder!);
  }
}
const STATUS_KEYS: Record<string, string> = {
  queued: 'popupStatusQueued',
  probing: 'popupStatusProbing',
  downloading: 'popupStatusDownloading',
  paused: 'popupStatusPaused',
  merging: 'popupStatusMerging',
  completed: 'popupStatusCompleted',
  failed: 'popupStatusFailed',
  cancelled: 'popupStatusCancelled',
};
function localizedStatus(status: string): string {
  const key = STATUS_KEYS[status];
  return key ? msg(key) : status;
}

let showingSettings = false;
const cardsById = new Map<string, HTMLElement>();

// Keep a port open while the popup is visible so the service worker only
// broadcasts live state to an actual UI context. If the service worker restarts
// the port disconnects; reconnect (throttled, visible-only) and refresh state.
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
    refreshState();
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
    refreshState();
  }
});

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 ** 2) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 ** 3) return `${(n / 1024 ** 2).toFixed(1)} MB`;
  return `${(n / 1024 ** 3).toFixed(2)} GB`;
}

function applyTheme(theme?: 'dark' | 'light' | 'system'): void {
  const prefersLight = window.matchMedia('(prefers-color-scheme: light)').matches;
  document.documentElement.dataset.theme = resolveTheme(theme, prefersLight, 'dark');
}

function renderState(connected: boolean, snapshot: DaemonSnapshot | null): void {
  if (snapshot?.settings?.theme) {
    applyTheme(snapshot.settings.theme);
  }
  statusPill.classList.toggle('online', connected);
  statusLabel.textContent = connected ? msg('popupConnected') : msg('popupOffline');
  globalSpeed.textContent = `${formatBytes(snapshot?.global_speed_bps ?? 0)}/s`;

  if (!connected) {
    cardsById.clear();
    viewDownloads.replaceChildren();
    const empty = document.createElement('div');
    empty.className = 'empty';
    const offlineMsg = document.createElement('div');
    offlineMsg.textContent = msg('popupOfflineHelp');
    const retryBtn = document.createElement('button');
    retryBtn.className = 'btn primary';
    retryBtn.textContent = msg('popupRetry');
    retryBtn.onclick = async () => {
      retryBtn.disabled = true;
      retryBtn.textContent = msg('popupConnecting');
      await chrome.runtime.sendMessage({ type: 'RECONNECT' });
      setTimeout(refreshState, 400);
    };
    empty.append(offlineMsg, retryBtn);
    viewDownloads.appendChild(empty);
    return;
  }

  const list = snapshot?.downloads ?? [];
  if (list.length === 0) {
    cardsById.clear();
    const empty = document.createElement('div'); empty.className = 'empty'; empty.textContent = msg('popupNoDownloads'); viewDownloads.replaceChildren(empty);
    return;
  }

  // Drop the offline/empty placeholders before mounting reconciled cards.
  for (const child of Array.from(viewDownloads.children)) {
    if (!child.classList.contains('card')) child.remove();
  }
  syncCards(cardsById, list, 12, {
    create: () => {
      const card = document.createElement('div');
      card.className = 'card';
      return card;
    },
    update: (card, dl) => {
      card.replaceChildren(...Array.from(renderCard(dl).childNodes));
    },
    mount: (card) => {
      // appendChild moves existing cards into snapshot order.
      viewDownloads.appendChild(card);
    },
    unmount: (card) => {
      card.remove();
    },
  });
}

function renderCard(dl: DownloadSnapshot): HTMLElement {
  const card = document.createElement('div');
  card.className = 'card';

  const pct =
    dl.total_bytes && dl.total_bytes > 0
      ? Math.min(100, Math.round((dl.downloaded_bytes / dl.total_bytes) * 100))
      : dl.status === 'completed'
        ? 100
        : 0;

  const top = document.createElement('div');
  top.className = 'card-top';
  const name = document.createElement('span');
  name.className = 'filename';
  name.textContent = dl.filename;
  name.title = dl.filename;
  const status = document.createElement('span');
  status.className = 'dl-status';
  status.textContent = localizedStatus(dl.status);
  top.append(name, status);

  const bar = document.createElement('div');
  bar.className = 'bar';
  const fill = document.createElement('div');
  fill.className = 'bar-fill';
  fill.style.width = `${pct}%`;
  bar.appendChild(fill);

  const meta = document.createElement('div');
  meta.className = 'meta';
  const sizeText = dl.total_bytes
    ? `${formatBytes(dl.downloaded_bytes)} / ${formatBytes(dl.total_bytes)} (${pct}%)`
    : formatBytes(dl.downloaded_bytes);
  const speedText = dl.status === 'downloading' ? `${formatBytes(dl.speed_bps)}/s` : '';
  const leftMeta = document.createElement('span');
  leftMeta.textContent = sizeText;
  const rightMeta = document.createElement('span');
  rightMeta.textContent = speedText;
  meta.append(leftMeta, rightMeta);

  card.append(top, bar, meta);

  if (dl.status === 'downloading' || dl.status === 'paused' || dl.status === 'failed') {
    const controls = document.createElement('div');
    controls.className = 'controls';
    const toggleBtn = document.createElement('button');
    toggleBtn.className = 'btn';
    toggleBtn.textContent = dl.status === 'downloading' ? msg('popupPause') : msg('popupResume');
    toggleBtn.onclick = () => {
      void chrome.runtime.sendMessage({
        type: 'CONTROL_DOWNLOAD',
        id: dl.id,
        action: dl.status === 'downloading' ? 'pause' : 'resume',
      });
    };

    const cancelBtn = document.createElement('button');
    cancelBtn.className = 'btn';
    cancelBtn.textContent = msg('popupCancel');
    cancelBtn.onclick = () => {
      void chrome.runtime.sendMessage({
        type: 'CONTROL_DOWNLOAD',
        id: dl.id,
        action: 'cancel',
      });
    };
    controls.append(toggleBtn, cancelBtn);
    card.appendChild(controls);
  }

  return card;
}

function refreshState(): void {
  chrome.runtime.sendMessage({ type: 'GET_STATE' }, (resp) => {
    if (resp) {
      renderState(Boolean(resp.connected), resp.snapshot ?? null);
    }
  });
}

document.getElementById('btn-open-ui')!.addEventListener('click', () => {
  void chrome.runtime.sendMessage({ type: 'SHOW_UI' });
});

document.getElementById('btn-update-ext')!.addEventListener('click', () => {
  const btn = document.getElementById('btn-update-ext') as HTMLButtonElement;
  btn.disabled = true;
  if (typeof chrome.runtime.requestUpdateCheck === 'function') {
    chrome.runtime.requestUpdateCheck(() => {
      chrome.runtime.reload();
    });
  } else {
    chrome.runtime.reload();
  }
});

document.getElementById('btn-settings')!.addEventListener('click', () => {
  showingSettings = !showingSettings;
  viewDownloads.classList.toggle('hidden', showingSettings);
  viewSettings.classList.toggle('hidden', !showingSettings);
});

document.getElementById('btn-open-bulk')!.addEventListener('click', () => {
  chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
    const tabId = tabs[0]?.id;
    if (typeof tabId !== 'number') return;
    chrome.tabs.create({
      url: chrome.runtime.getURL(`bulk/index.html?tab=${tabId}&mode=all`),
    });
    window.close();
  });
});

chkIntercept.addEventListener('change', () => {
  void chrome.runtime.sendMessage({
    type: 'SAVE_CONFIG',
    config: { interceptionEnabled: chkIntercept.checked },
  });
});

chkVideoOverlay.addEventListener('change', () => {
  void chrome.runtime.sendMessage({
    type: 'SAVE_CONFIG',
    config: { videoOverlayEnabled: chkVideoOverlay.checked },
  });
});

document.getElementById('btn-auto-pair')!.addEventListener('click', async () => {
  pairingStatus.textContent = msg('popupAutoConnecting');
  const paired = await autoPairDaemon(Number(inpPort.value) || 41920);
  if (paired) {
    inpPort.value = String(paired.port);
    inpToken.value = paired.token;
    await chrome.runtime.sendMessage({ type: 'RECONNECT' });
    pairingStatus.textContent = msg('popupConnectedMark');
    showingSettings = false;
    viewDownloads.classList.remove('hidden');
    viewSettings.classList.add('hidden');
    setTimeout(refreshState, 300);
  } else {
    pairingStatus.textContent = msg('popupOfflinePair');
  }
});

document.getElementById('btn-save-pairing')!.addEventListener('click', async () => {
  const port = Number(inpPort.value) || 41920;
  const token = inpToken.value.trim();
  pairingStatus.textContent = msg('popupChecking');
  const health = await checkDaemonHealth(port, token);
  if (health.ok) {
    await chrome.runtime.sendMessage({
      type: 'SAVE_CONFIG',
      config: { port, token },
    });
    pairingStatus.textContent = msg('popupConnectedMark');
    showingSettings = false;
    viewDownloads.classList.remove('hidden');
    viewSettings.classList.add('hidden');
    setTimeout(refreshState, 300);
  } else {
    pairingStatus.textContent = health.error || msg('popupPairFailed');
  }
});

document.getElementById('btn-open-options')!.addEventListener('click', () => {
  if (typeof chrome.runtime.openOptionsPage === 'function') {
    chrome.runtime.openOptionsPage();
  }
});

chrome.runtime.onMessage.addListener((msg) => {
  if (msg?.type === 'MAGICDOWN_STATE') {
    renderState(Boolean(msg.connected), msg.snapshot ?? null);
  }
});

void (async () => {
  applyI18n();
  globalSpeed.textContent = `${formatBytes(0)}/s`;
  const cfg = await getBridgeConfig();
  chkIntercept.checked = cfg.interceptionEnabled;
  chkVideoOverlay.checked = cfg.videoOverlayEnabled;
  inpPort.value = String(cfg.port);
  inpToken.value = cfg.token;
  refreshState();
})();
