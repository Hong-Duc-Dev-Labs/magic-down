import { normalizeHttpUrl, isStreamUrl } from '../bulk/classify';
import { MAX_BULK_ITEMS } from '../bulk/collect';
import {
  AddDownloadPayload,
  autoPairDaemon,
  BridgeConfig,
  DownloadTaskKind,
  ensurePairedConfig,
  MEDIA_SUBMIT_TIMEOUT_MS,
  submitDownload,
} from './api-client';
import { openBulkPickerForTab } from './bulk-picker';
import { extractCookiesHeader } from './interceptor';
import { BULK_STATUS_AWAITING, isAwaitingConfirmationAck } from '../bulk/results';

const BULK_CONCURRENCY = 5;
const COLLECT_TIMEOUT_MS = 8000;

interface BulkItemRequest {
  url: string;
  filenameHint?: string;
}

interface BulkItemResult {
  url: string;
  ok: boolean;
  status?: typeof BULK_STATUS_AWAITING;
  code?: string;
  message?: string;
}

type BulkDownloadResponse =
  | { ok: true; results: BulkItemResult[]; skipped: number }
  | { ok: false; code: string; message: string };

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || key;
  } catch {
    return key;
  }
}

function unreachableCollection(): { ok: false; code: string; message: string } {
  return {
    ok: false,
    code: 'page_unreachable',
    message: tr('bulkErrorPageUnreachable'),
  };
}

function requestPageCollection(tabId: number, mode: 'all' | 'selection'): Promise<unknown> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value: unknown) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(value);
    };
    const timer = setTimeout(() => finish(unreachableCollection()), COLLECT_TIMEOUT_MS);
    try {
      chrome.tabs.sendMessage(tabId, { type: 'COLLECT_PAGE_ITEMS', mode }, (response: unknown) => {
        const error = chrome.runtime.lastError;
        if (error || !response || typeof response !== 'object') {
          finish(unreachableCollection());
          return;
        }
        finish(response);
      });
    } catch {
      finish(unreachableCollection());
    }
  });
}

/** Only extension pages (bulk picker, popup, options) may drive bulk collection/submission. */
export function isExtensionPageSender(sender: chrome.runtime.MessageSender | undefined): boolean {
  if (!sender || sender.tab) return false;
  const runtimeId = chrome.runtime?.id;
  if (runtimeId && sender.id !== runtimeId) return false;
  const url = typeof sender.url === 'string' ? sender.url : '';
  if (!url) return false;
  const extensionBase = chrome.runtime?.getURL?.('') || '';
  if (extensionBase) return url.startsWith(extensionBase);
  return Boolean(runtimeId && sender.id === runtimeId);
}

function tabIncognito(tabId: unknown): Promise<boolean> {
  if (typeof tabId !== 'number' || !Number.isInteger(tabId) || tabId < 0) {
    return Promise.resolve(false);
  }
  return new Promise((resolve) => {
    try {
      chrome.tabs.get(tabId, (tab) => {
        const error = chrome.runtime.lastError;
        resolve(!error && Boolean(tab?.incognito));
      });
    } catch {
      resolve(false);
    }
  });
}

async function handleBulkDownload(
  msg: Record<string, unknown>,
): Promise<BulkDownloadResponse> {
  const rawItems = Array.isArray(msg.items) ? msg.items : [];
  const items: BulkItemRequest[] = [];
  for (const entry of rawItems) {
    if (!entry || typeof entry !== 'object') continue;
    const record = entry as { url?: unknown; filenameHint?: unknown };
    if (typeof record.url !== 'string') continue;
    const url = normalizeHttpUrl(record.url);
    if (!url) continue;
    const filenameHint =
      typeof record.filenameHint === 'string'
        ? record.filenameHint.trim().slice(0, 200) || undefined
        : undefined;
    items.push({ url, filenameHint });
    if (items.length >= MAX_BULK_ITEMS) break;
  }
  if (!items.length) {
    return { ok: false, code: 'empty', message: tr('bulkErrorNoItems') };
  }

  const referrer =
    typeof msg.referrer === 'string' ? normalizeHttpUrl(msg.referrer) ?? undefined : undefined;
  const incognito = await tabIncognito(msg.tabId);

  let cfg: BridgeConfig;
  try {
    cfg = await ensurePairedConfig();
  } catch {
    return { ok: false, code: 'daemon_offline', message: tr('bgDownloadSubmitFailed') };
  }

  const cookieCache = new Map<string, Promise<string | undefined>>();
  const cookiesFor = (url: string): Promise<string | undefined> => {
    // Cookie matching is path-scoped, so query with the item's real URL path.
    const key = `${incognito ? '1' : '0'}|${url}`;
    let pending = cookieCache.get(key);
    if (!pending) {
      pending = extractCookiesHeader(url, incognito).catch(() => undefined);
      cookieCache.set(key, pending);
    }
    return pending;
  };

  const results: Array<BulkItemResult | undefined> = new Array(items.length);

  const submitOne = async (item: BulkItemRequest): Promise<BulkItemResult> => {
    // Re-pairing is per item: a concurrent worker that failed before pairing completed
    // still gets its own retry instead of being reported as offline.
    let pairRetried = false;
    try {
      const cookies = await cookiesFor(item.url);
      const taskKind: DownloadTaskKind = isStreamUrl(item.url)
        ? { kind: 'media', format_id: null, audio_format: null, audio_bitrate: null }
        : { kind: 'http' };
      const payload: AddDownloadPayload = {
        url: item.url,
        filename_hint: item.filenameHint,
        headers: {},
        cookies,
        referrer,
        user_agent: navigator.userAgent,
        start_immediately: true,
        confirm_in_ui: false,
        bulk_confirmed: true,
        task_kind: taskKind,
      };
      let outcome = await submitDownload(cfg, payload, MEDIA_SUBMIT_TIMEOUT_MS);
      if (!outcome.ok && outcome.transportError && !pairRetried) {
        pairRetried = true;
        const refreshed = await autoPairDaemon(cfg.port);
        if (refreshed) {
          cfg = refreshed;
          outcome = await submitDownload(cfg, payload, MEDIA_SUBMIT_TIMEOUT_MS);
        }
      }
      if (outcome.ok) {
        // A legacy daemon may still stage the item as pending_add instead of queueing it.
        // Never report that as success; the picker surfaces it as awaiting confirmation.
        if (isAwaitingConfirmationAck(outcome.ack)) {
          return {
            url: item.url,
            ok: false,
            status: BULK_STATUS_AWAITING,
            code: BULK_STATUS_AWAITING,
            message: tr('bulkAwaitingConfirmation'),
          };
        }
        return { url: item.url, ok: true };
      }
      if (outcome.transportError) {
        return {
          url: item.url,
          ok: false,
          code: 'daemon_offline',
          message: outcome.message || tr('bgDownloadSubmitFailed'),
        };
      }
      return {
        url: item.url,
        ok: false,
        code: outcome.code,
        message: outcome.message,
      };
    } catch {
      return {
        url: item.url,
        ok: false,
        code: 'error',
        message: tr('bgDownloadSubmitFailed'),
      };
    }
  };

  let nextIndex = 0;
  const workerCount = Math.min(BULK_CONCURRENCY, items.length);
  const workers = Array.from({ length: workerCount }, async () => {
    while (nextIndex < items.length) {
      const index = nextIndex;
      nextIndex += 1;
      results[index] = await submitOne(items[index]);
    }
  });
  await Promise.all(workers);

  return {
    ok: true,
    results: results.map((result, index) => result ?? {
      url: items[index].url,
      ok: false,
      code: 'error',
      message: tr('bgDownloadSubmitFailed'),
    }),
    skipped: Math.max(0, rawItems.length - items.length),
  };
}

function openActiveTabBulkPicker(): void {
  try {
    chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
      const error = chrome.runtime.lastError;
      const tabId = !error ? tabs?.[0]?.id : undefined;
      if (typeof tabId === 'number') openBulkPickerForTab(tabId, 'all');
    });
  } catch {
    // Extension context invalidated.
  }
}

export function registerBulkFeatures(): void {
  try {
    chrome.commands?.onCommand?.addListener((command, tab) => {
      if (command !== 'open-bulk') return;
      if (typeof tab?.id === 'number' && tab.id >= 0) {
        openBulkPickerForTab(tab.id, 'all');
      } else {
        openActiveTabBulkPicker();
      }
    });
  } catch {
    // commands API unavailable in this target.
  }

  chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
    if (!msg || typeof msg !== 'object') return false;

    if (msg.type === 'COLLECT_PAGE_ITEMS') {
      if (!isExtensionPageSender(sender)) {
        sendResponse({ ok: false, code: 'forbidden', message: tr('bulkErrorForbidden') });
        return false;
      }
      const tabId = msg.tabId;
      if (typeof tabId !== 'number' || !Number.isInteger(tabId) || tabId < 0) {
        sendResponse(unreachableCollection());
        return false;
      }
      const mode = msg.mode === 'selection' ? 'selection' : 'all';
      void requestPageCollection(tabId, mode).then((response) => sendResponse(response));
      return true;
    }

    if (msg.type === 'BULK_DOWNLOAD') {
      if (!isExtensionPageSender(sender)) {
        sendResponse({ ok: false, code: 'forbidden', message: tr('bulkErrorForbidden') });
        return false;
      }
      void handleBulkDownload(msg as Record<string, unknown>)
        .then((response) => sendResponse(response))
        .catch(() => sendResponse({
          ok: false,
          code: 'daemon_offline',
          message: tr('bgDownloadSubmitFailed'),
        }));
      return true;
    }

    return false;
  });
}
