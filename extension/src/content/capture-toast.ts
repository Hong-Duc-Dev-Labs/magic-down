import { buildCaptureToast, buildContextMenuFailureToast, Translate } from '../background/notify-text';

/**
 * In-page capture toast. The palette mirrors the media overlay in content/video-detector.ts
 * (`OVERLAY_CSS`) so a capture looks like the same product: obsidian glass, indigo accent.
 * It lives in its own shadow root and never touches the overlay tree.
 */
const TOAST_HOST_ID = 'magicdown-capture-toast-root';
const TOAST_TTL_MS = 7000;

const TOAST_CSS = `
:host {
  all: initial;
  position: fixed;
  right: 18px;
  bottom: 18px;
  z-index: 2147483647;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
}
.toast {
  display: flex;
  align-items: center;
  gap: 8px;
  max-width: min(420px, calc(100vw - 36px));
  padding: 9px 10px 9px 12px;
  border-radius: 12px;
  border: 1px solid rgba(129, 140, 248, 0.45);
  background: rgba(11, 12, 18, 0.94);
  backdrop-filter: blur(12px);
  color: #f1f5f9;
  font-size: 12.5px;
  font-weight: 600;
  box-shadow: 0 12px 32px rgba(2, 6, 23, 0.62);
  animation: magicdown-capture-in 160ms ease-out;
}
.toast.err { border-color: rgba(251, 113, 133, 0.55); }
.icon {
  flex: none;
  width: 16px;
  height: 16px;
  color: #818cf8;
}
.toast.err .icon { color: #fb7185; }
.label {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  line-height: 1.35;
}
.action {
  flex: none;
  border: 1px solid rgba(129, 140, 248, 0.5);
  background: rgba(99, 102, 241, 0.18);
  color: #e0e7ff;
  font: inherit;
  font-size: 11.5px;
  font-weight: 600;
  padding: 4px 9px;
  border-radius: 999px;
  cursor: pointer;
}
.action:hover { background: #6366f1; border-color: #818cf8; color: #ffffff; }
@keyframes magicdown-capture-in {
  from { opacity: 0; transform: translateY(6px); }
  to { opacity: 1; transform: translateY(0); }
}
`;

const ARROW_ICON =
  '<svg class="icon" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M8 1a1 1 0 0 1 1 1v6.586l2.293-2.293a1 1 0 1 1 1.414 1.414l-4 4a1 1 0 0 1-1.414 0l-4-4a1 1 0 0 1 1.414-1.414L7 8.586V2a1 1 0 0 1 1-1Zm-5 12a1 1 0 1 0 0 2h10a1 1 0 1 0 0-2H3Z"/></svg>';

interface ToastView {
  host: HTMLDivElement;
  toast: HTMLDivElement;
  label: HTMLDivElement;
  action: HTMLButtonElement;
  timer: number;
}

let view: ToastView | null = null;

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) ?? '';
  } catch {
    return '';
  }
}

function mount(notice: { text: string; action: string }, ok: boolean): ToastView {
  const host = document.createElement('div');
  host.id = TOAST_HOST_ID;
  const shadow = host.attachShadow({ mode: 'open' });

  const style = document.createElement('style');
  style.textContent = TOAST_CSS;

  const toast = document.createElement('div');
  toast.className = ok ? 'toast' : 'toast err';
  toast.setAttribute('role', 'status');

  const icon = document.createElement('span');
  icon.className = 'icon';
  icon.innerHTML = ARROW_ICON;

  const label = document.createElement('div');
  label.className = 'label';
  label.textContent = notice.text;

  const action = document.createElement('button');
  action.type = 'button';
  action.className = 'action';
  action.textContent = notice.action;
  action.addEventListener('click', (ev) => {
    ev.stopPropagation();
    try {
      chrome.runtime.sendMessage({ type: 'SHOW_UI' }, () => void chrome.runtime.lastError);
    } catch {
      // Extension context invalidated after an update; nothing to open.
    }
    dismiss(host);
  });

  toast.append(icon, label, action);
  shadow.append(style, toast);
  document.documentElement.appendChild(host);
  return { host, toast, label, action, timer: 0 };
}

function dismiss(host: HTMLDivElement): void {
  if (view && view.host === host) {
    window.clearTimeout(view.timer);
    view = null;
  }
  host.remove();
}

function showToast(text: string, actionTitle: string, ok: boolean): void {
  if (!document.documentElement) return;
  const notice = { text, action: actionTitle };
  if (!view || !document.documentElement.contains(view.host)) {
    view = mount(notice, ok);
  } else {
    view.label.textContent = notice.text;
    view.action.textContent = notice.action;
    view.toast.className = ok ? 'toast' : 'toast err';
  }
  const shown = view;
  window.clearTimeout(shown.timer);
  shown.timer = window.setTimeout(() => dismiss(shown.host), TOAST_TTL_MS);
}

chrome.runtime.onMessage.addListener((msg: unknown) => {
  if (!msg || typeof msg !== 'object' || !('type' in msg) || msg.type !== 'CAPTURE_TOAST') {
    return false;
  }
  const ok = 'ok' in msg && msg.ok === true;
  const filename = 'filename' in msg && typeof msg.filename === 'string' ? msg.filename : '';
  const kind = 'kind' in msg && msg.kind === 'menu' ? 'menu' : 'capture';
  const notice =
    kind === 'menu'
      ? buildContextMenuFailureToast(tr as Translate)
      : buildCaptureToast(tr as Translate, ok, filename);
  showToast(notice.text, notice.action, ok);
  return false;
});
