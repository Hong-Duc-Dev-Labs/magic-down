import {
  BridgeConfig,
  ensurePairedConfig,
  FAST_HANDOFF_TIMEOUT_MS,
  getBridgeConfig,
  submitDownload,
} from './api-client';
import { notifyCaptureFailure, notifyCaptureSuccess, notifyContextMenuFailure } from './capture-notify';
import { openBulkPickerForTab } from './bulk-picker';
import { displayNameFor } from './notify-text';

declare const __BROWSER_TARGET__: 'chrome' | 'firefox';

const INTERCEPT_EXTENSIONS = new Set([
  'zip', '7z', 'rar', 'tar', 'gz', 'xz', 'bz2', 'iso', 'img',
  'exe', 'msi', 'msix', 'dmg', 'deb', 'rpm', 'apk',
  'mp4', 'mkv', 'webm', 'avi', 'mov', 'mp3', 'flac', 'wav',
  'pdf', 'docx', 'xlsx', 'pptx', 'epub', 'bin', 'pkg',
]);

const SKIP_MIME_PREFIXES = ['text/html', 'application/xhtml+xml'];
const MODIFIER_TTL_MS = 1500;

interface ModifierState {
  altKey: boolean;
  ctrlKey: boolean;
  at: number;
}

const inFlightIds = new Set<number>();
const modifierByTab = new Map<number, ModifierState>();
let lastGlobalModifier: ModifierState | null = null;

export function recordModifierState(
  tabId: number | undefined,
  altKey: boolean,
  ctrlKey: boolean,
): void {
  if (!altKey && !ctrlKey) {
    lastGlobalModifier = null;
    if (typeof tabId === 'number' && tabId >= 0) {
      modifierByTab.delete(tabId);
    }
    return;
  }
  const state: ModifierState = { altKey, ctrlKey, at: Date.now() };
  lastGlobalModifier = state;
  if (typeof tabId === 'number' && tabId >= 0) {
    modifierByTab.set(tabId, state);
  }
}

function consumeModifierState(tabId: number | undefined): { altKey: boolean; ctrlKey: boolean } {
  const now = Date.now();
  if (typeof tabId === 'number' && tabId >= 0) {
    const tabState = modifierByTab.get(tabId);
    if (tabState && now - tabState.at <= MODIFIER_TTL_MS) {
      modifierByTab.delete(tabId);
      return { altKey: tabState.altKey, ctrlKey: tabState.ctrlKey };
    }
  }
  if (lastGlobalModifier && now - lastGlobalModifier.at <= MODIFIER_TTL_MS) {
    const copy = { altKey: lastGlobalModifier.altKey, ctrlKey: lastGlobalModifier.ctrlKey };
    lastGlobalModifier = null;
    return copy;
  }
  return { altKey: false, ctrlKey: false };
}

function hostMatchesRule(hostname: string, rule: string): boolean {
  const host = hostname.trim().toLowerCase();
  const cleanRule = rule.trim().toLowerCase().replace(/^\*\./, '');
  if (!cleanRule || !host) return false;
  return host === cleanRule || host.endsWith(`.${cleanRule}`);
}

function isDomainExcluded(
  url: string,
  referrer: string | undefined,
  excludedDomains: string[],
): boolean {
  if (!excludedDomains.length) return false;
  const hosts: string[] = [];
  for (const candidate of [url, referrer]) {
    if (!candidate) continue;
    try {
      hosts.push(new URL(candidate).hostname);
    } catch {
      // ignore invalid URL
    }
  }
  return hosts.some((h) => excludedDomains.some((rule) => hostMatchesRule(h, rule)));
}

function isHttpUrl(url: string): boolean {
  return url.startsWith('http://') || url.startsWith('https://');
}

function hostOfUrl(url: string | undefined): string | undefined {
  if (!url) return undefined;
  try {
    return new URL(url).hostname || undefined;
  } catch {
    return undefined;
  }
}

function extensionFromName(name: string): string {
  const leaf = name.split(/[\\/]/).pop() ?? '';
  const dot = leaf.lastIndexOf('.');
  return dot > 0 ? leaf.slice(dot + 1).toLowerCase() : '';
}

function shouldInterceptItem(
  item: chrome.downloads.DownloadItem,
  cfg: BridgeConfig,
  forceCtrl: boolean,
): boolean {
  const url = item.finalUrl || item.url;
  if (!isHttpUrl(url)) return false;

  if (forceCtrl) {
    return true;
  }

  if (isDomainExcluded(url, item.referrer || undefined, cfg.excludedDomains)) {
    return false;
  }

  const ext = extensionFromName(item.filename || url.split('?')[0]);
  if (ext && cfg.excludedExtensions.some((e) => e.trim().toLowerCase().replace(/^\./, '') === ext)) {
    return false;
  }

  const mime = (item.mime || '').toLowerCase();
  if (SKIP_MIME_PREFIXES.some((p) => mime.startsWith(p))) {
    return false;
  }

  if (typeof item.totalBytes === 'number' && item.totalBytes >= 0) {
    return item.totalBytes >= cfg.minSizeBytes;
  }

  // Unknown totalBytes (-1): decide via filename extension or binary MIME allowlist
  if (INTERCEPT_EXTENSIONS.has(ext)) return true;
  if (
    mime === 'application/octet-stream' ||
    mime.startsWith('video/') ||
    mime.startsWith('audio/') ||
    mime.includes('zip') ||
    mime.includes('compressed')
  ) {
    return true;
  }
  return false;
}

export async function extractCookiesHeader(
  url: string,
  incognito?: boolean,
  firefoxStoreId?: string,
): Promise<string | undefined> {
  try {
    let storeId = firefoxStoreId;
    if (!storeId && chrome.cookies?.getAllCookieStores) {
      const stores = await chrome.cookies.getAllCookieStores();
      if (incognito) {
        // Pick incognito store if available (Chromium uses storeId "1" for incognito)
        const incStore = stores.find((s) => s.id !== '0');
        storeId = incStore?.id;
      } else {
        storeId = stores.find((s) => s.id === '0')?.id;
      }
    }
    const query: chrome.cookies.GetAllDetails = storeId ? { url, storeId } : { url };
    const cookies = await chrome.cookies.getAll(query);
    if (!cookies.length) return undefined;
    return cookies.map((c) => `${c.name}=${c.value}`).join('; ');
  } catch {
    return undefined;
  }
}

function timeoutFailureReason(): string {
  try {
    return chrome.i18n?.getMessage?.('daemonErrorTimeout') || 'Daemon request timed out';
  } catch {
    return 'Daemon request timed out';
  }
}

export function createReleaseGuard(suggest?: (suggestion?: chrome.downloads.DownloadFilenameSuggestion) => void): () => void {
  let released = false;
  return () => { if (released) return; released = true; try { suggest?.(); } catch { /* browser already settled */ } };
}

export async function handleIntercept(
  item: chrome.downloads.DownloadItem,
  suggest?: (suggestion?: chrome.downloads.DownloadFilenameSuggestion) => void,
): Promise<void> {
  const releaseBrowser = createReleaseGuard(suggest);
  // One 300ms budget starts at listener entry and covers config, pause, cookies and submit.
  // When it expires Chrome resumes immediately and any in-flight submit is aborted so a
  // late daemon accept cannot cancel/erase a download Chrome already resumed.
  const handoffController = new AbortController();
  let timedOut = false;
  const failOpenTimer = setTimeout(() => {
    timedOut = true;
    releaseBrowser();
    handoffController.abort();
  }, FAST_HANDOFF_TIMEOUT_MS);

  let addedToInFlight = false;
  let paused = false;
  let daemonAccepted = false;
  let failureReason: string | null = null;
  let displayName = '';
  let itemTabId: number | undefined;

  try {
    if (inFlightIds.has(item.id)) return;
    // Use instant local config read on the interactive hot path (never stall on port-scan auto-pair).
    const cfg = await getBridgeConfig();
    if (timedOut || handoffController.signal.aborted) return;
    itemTabId = (item as unknown as { tabId?: number }).tabId;
    const mod = cfg.bypassKeyEnabled
      ? consumeModifierState(itemTabId)
      : { altKey: false, ctrlKey: false };

    // Alt+Click bypasses Magic Down and lets the browser handle the download directly.
    if (mod.altKey) return;
    if (!cfg.interceptionEnabled && !mod.ctrlKey) return;
    if (!shouldInterceptItem(item, cfg, mod.ctrlKey)) return;

    inFlightIds.add(item.id);
    addedToInFlight = true;
    const url = item.finalUrl || item.url;

    // Pause-first fail-open handoff: if daemon doesn't ACK within 300ms, resume browser download cleanly!
    try {
      await chrome.downloads.pause(item.id);
      paused = true;
    } catch {
      return;
    }
    if (timedOut || handoffController.signal.aborted) {
      failureReason = timeoutFailureReason();
      return;
    }

    displayName = displayNameFor(item.filename, url);
    try {
      const firefoxStoreId = (item as unknown as { cookieStoreId?: string }).cookieStoreId;
      const cookies = await extractCookiesHeader(url, item.incognito, firefoxStoreId);
      if (timedOut || handoffController.signal.aborted) {
        failureReason = timeoutFailureReason();
        return;
      }
      const filenameHint = item.filename ? item.filename.split(/[\\/]/).pop() : undefined;

      const outcome = await submitDownload(
        cfg,
        {
          url,
          filename_hint: filenameHint,
          // Browser capture: the daemon opens the in-app confirmation dialog before downloading.
          capture: {
            total_bytes:
              typeof item.totalBytes === 'number' && item.totalBytes >= 0
                ? item.totalBytes
                : undefined,
            resumable: item.canResume,
            mime: item.mime || undefined,
            source_host: hostOfUrl(item.referrer) ?? hostOfUrl(url),
            source_label: __BROWSER_TARGET__ === 'chrome' ? 'Chrome' : 'Firefox',
          },
          headers: {},
          cookies,
          referrer: item.referrer || undefined,
          user_agent: navigator.userAgent,
          start_immediately: true,
          confirm_in_ui: true,
          task_kind: { kind: 'http' },
        },
        FAST_HANDOFF_TIMEOUT_MS,
        true,
        handoffController.signal,
      );

      if (outcome.ok && !timedOut && !handoffController.signal.aborted) {
        daemonAccepted = true;
        // Cancel before Chrome ever opens its native Save As dialog, then settle `suggest`
        // so Chrome's onDeterminingFilename pipeline never holds a dangling callback.
        try { await chrome.downloads.cancel(item.id); } catch { /* best-effort cleanup */ }
        releaseBrowser();
        try { await chrome.downloads.erase({ id: item.id }); } catch { /* best-effort cleanup */ }
      } else if (outcome.ok) {
        // Budget expired while the response was resolving; Chrome already resumed.
        failureReason = timeoutFailureReason();
      } else if (timedOut || handoffController.signal.aborted) {
        // Slow but possibly running daemon: do not claim it is offline/not running.
        failureReason = timeoutFailureReason();
      } else {
        // Fail open: the browser download continues, but never silently. An offline daemon
        // reports as such (`''`); a real rejection carries the daemon's reason (SSRF block, ...).
        failureReason = outcome.transportError ? '' : outcome.message;
      }
    } catch {
      failureReason = timedOut || handoffController.signal.aborted ? timeoutFailureReason() : '';
    }
  } finally {
    clearTimeout(failOpenTimer);
    if (!daemonAccepted) {
      // Fail-open safety: release onDeterminingFilename first so Chrome never stalls, then resume.
      releaseBrowser();
      if (paused) {
        try {
          await chrome.downloads.resume(item.id);
        } catch {
          // Ignore if already completed/cancelled by user
        }
      }
    }
    if (addedToInFlight) {
      inFlightIds.delete(item.id);
    }
  }

  // Only announce the outcome once the browser download is paused-cancelled or resumed again.
  if (daemonAccepted) {
    notifyCaptureSuccess(itemTabId, displayName);
  } else if (failureReason !== null) {
    notifyCaptureFailure(item.id, itemTabId, failureReason);
  }
}

export function registerInterceptors(): void {
  if (__BROWSER_TARGET__ === 'chrome' && chrome.downloads.onDeterminingFilename) {
    chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
      // Hold filename determination asynchronously so Chrome does not pop up Windows Save As
      // before Magic Down accepts or declines the handoff (bounded by 300ms fail-open timeout).
      void handleIntercept(item, suggest);
      return true;
    });
  } else {
    chrome.downloads.onCreated.addListener((item) => {
      void handleIntercept(item);
    });
  }

  // Context menu: single link/image/video/audio + bulk picker entries for page/selection.
  chrome.runtime.onInstalled.addListener(() => {
    chrome.contextMenus.removeAll(() => {
      const title = chrome.i18n?.getMessage?.('contextMenuDownloadTitle') || 'Download with Magic Down';
      chrome.contextMenus.create({
        id: 'magicdown-download-target',
        title,
        contexts: ['link', 'image', 'video', 'audio'],
      });
      chrome.contextMenus.create({
        id: 'magicdown-bulk-page',
        title:
          chrome.i18n?.getMessage?.('contextMenuBulkPageTitle') ||
          'Download all links on page with Magic Down',
        contexts: ['page'],
      });
      chrome.contextMenus.create({
        id: 'magicdown-bulk-selection',
        title:
          chrome.i18n?.getMessage?.('contextMenuBulkSelectionTitle') ||
          'Download links in selection…',
        contexts: ['selection'],
      });
    });
  });

  chrome.contextMenus.onClicked.addListener(async (info, tab) => {
    if (info.menuItemId === 'magicdown-bulk-page') {
      if (typeof tab?.id === 'number') openBulkPickerForTab(tab.id, 'all');
      return;
    }
    if (info.menuItemId === 'magicdown-bulk-selection') {
      if (typeof tab?.id === 'number') openBulkPickerForTab(tab.id, 'selection');
      return;
    }
    if (info.menuItemId !== 'magicdown-download-target') return;
    const url = info.linkUrl || info.srcUrl;
    if (!url || !isHttpUrl(url)) return;

    let failureReason: string | null = null;
    try {
      const cfg = await ensurePairedConfig();
      const cookies = await extractCookiesHeader(url, tab?.incognito);
      const outcome = await submitDownload(
        cfg,
        {
          url,
          capture: {
            source_host: hostOfUrl(info.pageUrl || tab?.url),
            source_label: __BROWSER_TARGET__ === 'chrome' ? 'Chrome' : 'Firefox',
          },
          headers: {},
          cookies,
          referrer: info.pageUrl || tab?.url || undefined,
          user_agent: navigator.userAgent,
          start_immediately: true,
          confirm_in_ui: true,
          task_kind: { kind: 'http' },
        },
        1500,
      );
      if (outcome.ok) return;
      failureReason = outcome.transportError ? '' : outcome.message;
    } catch {
      failureReason = '';
    }
    notifyContextMenuFailure(tab?.id, failureReason);
  });
}
