/**
 * Pure text builders for the capture popup (system notification + in-page toast).
 *
 * Deliberately free of `chrome.*`: the service worker passes `chrome.i18n.getMessage` as
 * `Translate`, and the same builders are exercised under Node by test/capture-notify.test.mjs.
 */

export type Translate = (key: string, substitutions?: string[]) => string;

export const NOTIFICATION_MESSAGE_MAX = 300;

export interface CaptureNotice {
  title: string;
  message: string;
  buttonTitle: string;
}

export interface CaptureToast {
  text: string;
  action: string;
}

const CONTROL_CHARS = /[\u0000-\u001f\u007f]/g;
const NOTIFICATION_TITLE = 'Magic Down';
const FALLBACK_OPEN = 'Open Magic Down';
const MAX_NAME = 140;
const MAX_REASON = 160;
const MAX_TOAST = 240;

function collapse(text: string): string {
  return text.replace(CONTROL_CHARS, ' ').replace(/\s+/g, ' ').trim();
}

/** Last path segment of a filesystem path or URL, percent-decoded and control-stripped. */
export function fileBasename(pathOrUrl: string): string {
  const trimmed = pathOrUrl.trim();
  const queryAt = trimmed.search(/[?#]/);
  const leaf = (queryAt >= 0 ? trimmed.slice(0, queryAt) : trimmed).split(/[\\/]/).pop() ?? '';
  let decoded = leaf;
  try {
    decoded = decodeURIComponent(leaf);
  } catch {
    // Not percent-encoded; keep the raw segment.
  }
  return collapse(decoded);
}

/**
 * Filename to show the user: the download's suggested-filename basename, else the URL's last
 * segment, else the host. Never empty, so a notification never reads "Captured: ".
 */
export function displayNameFor(filename: string | null | undefined, url: string): string {
  const fromFile = filename ? fileBasename(filename) : '';
  if (fromFile) return fromFile;
  const fromUrl = fileBasename(url);
  if (fromUrl) return fromUrl;
  try {
    return new URL(url).hostname || 'download';
  } catch {
    return 'download';
  }
}

export function clampNotificationMessage(text: string): string {
  const clean = collapse(text);
  if (clean.length <= NOTIFICATION_MESSAGE_MAX) return clean;
  return `${clean.slice(0, NOTIFICATION_MESSAGE_MAX - 1)}…`;
}

/**
 * Failure notice. Fail-open is the invariant: the browser download continues, so the message
 * must always say why Magic Down did not take it.
 */
export function buildCaptureFailureNotice(
  tr: Translate,
  reason?: string | null,
): CaptureNotice {
  const why =
    reason && reason.trim()
      ? collapse(reason).slice(0, MAX_REASON)
      : tr('notifReasonOffline') || 'Magic Down is not running';
  const message =
    tr('notifCaptureFailed', [why]) ||
    `Not captured — Chrome keeps downloading. Reason: ${why}`;
  return {
    title: NOTIFICATION_TITLE,
    message: clampNotificationMessage(message),
    buttonTitle: tr('btnOpenMagicDown') || FALLBACK_OPEN,
  };
}

/** Context-menu failure: there is no browser download to keep, only a failed handoff. */
export function buildContextMenuFailureNotice(
  tr: Translate,
  reason?: string | null,
): CaptureNotice {
  const why =
    reason && reason.trim()
      ? collapse(reason).slice(0, MAX_REASON)
      : tr('notifReasonOffline') || 'Magic Down is not running';
  const message = tr('notifMenuFailed', [why]) || `Could not send to Magic Down. Reason: ${why}`;
  return {
    title: NOTIFICATION_TITLE,
    message: clampNotificationMessage(message),
    buttonTitle: tr('btnOpenMagicDown') || FALLBACK_OPEN,
  };
}

export function buildContextMenuFailureToast(tr: Translate): CaptureToast {
  return {
    text: collapse(tr('toastMenuFailed') || 'Could not send to Magic Down').slice(0, MAX_TOAST),
    action: tr('btnOpenMagicDown') || FALLBACK_OPEN,
  };
}

export function buildCaptureToast(
  tr: Translate,
  ok: boolean,
  displayName = '',
): CaptureToast {
  const name = collapse(displayName).slice(0, MAX_NAME);
  const raw = ok
    ? tr('toastCaptured', [name || 'download']) || `Captured: ${name || 'download'}`
    : tr('toastCaptureFailed') || 'Not captured — Chrome keeps downloading';
  return {
    text: collapse(raw).slice(0, MAX_TOAST),
    action: tr('btnOpenMagicDown') || FALLBACK_OPEN,
  };
}
