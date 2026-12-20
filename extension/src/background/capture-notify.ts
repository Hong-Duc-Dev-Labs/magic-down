import { getBridgeConfig, requestShowUi } from './api-client';
import {
  buildCaptureFailureNotice,
  buildContextMenuFailureNotice,
  Translate,
} from './notify-text';

declare const __BROWSER_TARGET__: 'chrome' | 'firefox';

const NOTIFICATION_PREFIX = 'magicdown-capture-';
const ICON_PATH = 'icons/icon-128.png';

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) ?? '';
  } catch {
    return '';
  }
}

type ToastKind = 'capture' | 'menu';

function sendToast(
  tabId: number | undefined,
  ok: boolean,
  displayName: string,
  kind: ToastKind = 'capture',
): void {
  if (typeof tabId !== 'number' || tabId < 0) return;
  try {
    chrome.tabs.sendMessage(
      tabId,
      { type: 'CAPTURE_TOAST', ok, filename: displayName, kind },
      () => void chrome.runtime.lastError,
    );
  } catch {
    // No content script in that tab (chrome://, PDF viewer, pre-reload extension).
  }
}

/**
 * Capture succeeded: the daemon opened the in-app confirmation dialog and Chrome's copy was
 * cancelled after the ACK, so the page only needs light feedback (the toast). The popup itself is
 * a GPUI window, not a browser notification.
 */
export function notifyCaptureSuccess(tabId: number | undefined, displayName: string): void {
  sendToast(tabId, true, displayName);
}

/**
 * Capture failed and Chrome continues the download. Never silent, never gated by a setting:
 * the user must learn that this file is a browser download, not a Magic Down task.
 */
export function notifyCaptureFailure(
  downloadId: number,
  tabId: number | undefined,
  reason?: string | null,
): void {
  const notice = buildCaptureFailureNotice(tr as Translate, reason);
  sendToast(tabId, false, '');
  if (!chrome.notifications?.create) return;
  // Firefox ignores `buttons` but still shows title/message; Chrome renders the action button.
  const options: chrome.notifications.NotificationOptions<true> = {
    type: 'basic',
    iconUrl: chrome.runtime.getURL(ICON_PATH),
    title: notice.title,
    message: notice.message,
    buttons: [{ title: notice.buttonTitle }],
    priority: 1,
  };
  const withButtons = __BROWSER_TARGET__ === 'chrome' ? options : { ...options, buttons: [] };
  try {
    void chrome.notifications.create(`${NOTIFICATION_PREFIX}${downloadId}`, withButtons);
  } catch {
    // Notification unavailable (permission/policy); the toast already reported the failure.
  }
}

/** Context-menu submission failed; report it even though no browser download was paused. */
export function notifyContextMenuFailure(tabId: number | undefined, reason?: string | null): void {
  const notice = buildContextMenuFailureNotice(tr as Translate, reason);
  sendToast(tabId, false, '', 'menu');
  if (!chrome.notifications?.create) return;
  const options: chrome.notifications.NotificationOptions<true> = {
    type: 'basic',
    iconUrl: chrome.runtime.getURL(ICON_PATH),
    title: notice.title,
    message: notice.message,
    buttons: [{ title: notice.buttonTitle }],
    priority: 1,
  };
  const withButtons = __BROWSER_TARGET__ === 'chrome' ? options : { ...options, buttons: [] };
  try {
    void chrome.notifications.create(`${NOTIFICATION_PREFIX}menu`, withButtons);
  } catch {
    // Notification unavailable (permission/policy); the toast already reported the failure.
  }
}

async function openUiAndDismiss(id: string): Promise<void> {
  try {
    chrome.notifications.clear(id);
  } catch {
    // Notification already gone.
  }
  const cfg = await getBridgeConfig();
  await requestShowUi(cfg);
}

/** Registered synchronously at service-worker top level so notification clicks wake the worker. */
export function registerCaptureNotifications(): void {
  if (!chrome.notifications) return;
  const handler = (id: string) => {
    if (!id.startsWith(NOTIFICATION_PREFIX)) return;
    void openUiAndDismiss(id);
  };
  chrome.notifications.onButtonClicked.addListener(handler);
  chrome.notifications.onClicked.addListener(handler);
}
