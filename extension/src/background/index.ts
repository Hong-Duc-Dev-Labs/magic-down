import {
  autoPairDaemon,
  controlDownload,
  ensurePairedConfig,
  fetchDownloadsSnapshot,
  getBridgeConfig,
  MEDIA_SUBMIT_TIMEOUT_MS,
  probeMedia,
  ProbeMediaAuthOptions,
  ProbeMediaResponse,
  requestShowUi,
  saveBridgeConfig,
  submitDownload,
} from './api-client';
import { registerBulkFeatures } from './bulk';
import { registerCaptureNotifications } from './capture-notify';
import { extractCookiesHeader, recordModifierState, registerInterceptors } from './interceptor';
import { getObservedMedia, registerMediaObserver } from './media-observer';
import { getLastNmhStatus, pingNmh } from './nmh-client';
import { DaemonWsClient } from './ws-client';

const wsClient = new DaemonWsClient();
const uiPorts = new Set<chrome.runtime.Port>();
const PROBE_CACHE_TTL_MS = 3 * 60 * 1000;
const probeCache = new Map<string, { res: ProbeMediaResponse; at: number }>();
const inFlightProbes = new Map<string, Promise<ProbeMediaResponse>>();

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || key;
  } catch {
    return key;
  }
}
function mergeCookieHeaders(headers: Array<string | undefined>): string | undefined {
  const byName = new Map<string, string>();
  for (const h of headers) {
    if (!h) continue;
    for (const part of h.split(';')) {
      const idx = part.indexOf('=');
      if (idx <= 0) continue;
      const name = part.slice(0, idx).trim();
      const val = part.slice(idx + 1).trim();
      if (name && !byName.has(name)) {
        byName.set(name, `${name}=${val}`);
      }
    }
  }
  if (byName.size === 0) return undefined;
  return Array.from(byName.values()).join('; ');
}

async function extractMediaCookiesHeader(
  url: string,
  referrer?: string,
  incognito?: boolean,
): Promise<string | undefined> {
  const urlsToCheck = new Set<string>([url]);
  if (referrer && (referrer.startsWith('http://') || referrer.startsWith('https://'))) {
    urlsToCheck.add(referrer);
  }
  for (const candidate of Array.from(urlsToCheck)) {
    try {
      const host = new URL(candidate).hostname.toLowerCase();
      if (host === 'rednote.com' || host.endsWith('.rednote.com')) {
        urlsToCheck.add('https://www.xiaohongshu.com/');
      } else if (host === 'xiaohongshu.com' || host.endsWith('.xiaohongshu.com')) {
        urlsToCheck.add('https://www.rednote.com/');
      }
    } catch {
      // ignore invalid url
    }
  }
  const results = await Promise.all(
    Array.from(urlsToCheck).map((u) => extractCookiesHeader(u, incognito)),
  );
  return mergeCookieHeaders(results);
}

async function probeMediaCached(
  url: string,
  auth: ProbeMediaAuthOptions,
): Promise<ProbeMediaResponse> {
  const cacheKey = `${url}|auth:${Boolean(auth.cookies)}`;
  const now = Date.now();
  const cached = probeCache.get(cacheKey);
  if (cached && cached.res.ok && now - cached.at < PROBE_CACHE_TTL_MS) {
    return cached.res;
  }
  const existing = inFlightProbes.get(cacheKey);
  if (existing) return existing;

  const task = (async () => {
    const cfg = await getBridgeConfig();
    const res = await probeMedia(cfg, url, auth);
    if (res.ok) {
      if (probeCache.size >= 40) {
        const firstKey = probeCache.keys().next().value;
        if (firstKey) probeCache.delete(firstKey);
      }
      probeCache.set(cacheKey, { res, at: Date.now() });
    }
    return res;
  })().finally(() => {
    inFlightProbes.delete(cacheKey);
  });

  inFlightProbes.set(cacheKey, task);
  return task;
}

registerInterceptors();
registerBulkFeatures();
registerCaptureNotifications();
registerMediaObserver();
void wsClient.connect();

// MV3 registration must stay synchronous. Open popup/options ports gate state broadcasts.
chrome.runtime.onConnect.addListener((port) => {
  if (port.name !== 'magicdown-ui') return;
  uiPorts.add(port);
  wsClient.setUiConnected(true);
  port.onDisconnect.addListener(() => {
    uiPorts.delete(port);
    wsClient.setUiConnected(uiPorts.size > 0);
  });
});

chrome.runtime.onStartup.addListener(() => {
  void wsClient.connect();
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (!msg || typeof msg !== 'object') return false;

  if (msg.type === 'MODIFIER_STATE') {
    recordModifierState(_sender.tab?.id, Boolean(msg.altKey), Boolean(msg.ctrlKey));
    return false;
  }

  if (msg.type === 'GET_NMH_STATUS') {
    sendResponse(getLastNmhStatus());
    return false;
  }

  if (msg.type === 'PING_NMH') {
    void pingNmh().then((status) => {
      if (status.daemonAwake) {
        void wsClient.connect();
      }
      sendResponse(status);
    });
    return true;
  }

  if (msg.type === 'GET_STATE') {
    void (async () => {
      const state = wsClient.getState();
      if (!state.connected || !state.snapshot) {
        const cfg = await ensurePairedConfig();
        const snap = await fetchDownloadsSnapshot(cfg);
        if (snap && !state.connected) {
          void wsClient.connect();
        }
        sendResponse({ connected: state.connected || snap !== null, snapshot: snap ?? state.snapshot });
      } else {
        sendResponse(state);
      }
    })();
    return true;
  }

  if (msg.type === 'RECONNECT') {
    void wsClient.connect(true).then(() => sendResponse({ ok: true }));
    return true;
  }

  if (msg.type === 'SAVE_CONFIG') {
    void saveBridgeConfig(msg.config).then(async (cfg) => {
      await wsClient.connect();
      sendResponse({ ok: true, config: cfg });
    });
    return true;
  }

  if (msg.type === 'CONTROL_DOWNLOAD') {
    void getBridgeConfig()
      .then((cfg) => controlDownload(cfg, msg.id, msg.action))
      .then((ok) => sendResponse({ ok }));
    return true;
  }

  if (msg.type === 'SHOW_UI') {
    void getBridgeConfig()
      .then((cfg) => requestShowUi(cfg))
      .then((ok) => sendResponse({ ok }));
    return true;
  }

  if (msg.type === 'GET_OBSERVED_MEDIA') {
    const tabId = typeof _sender.tab?.id === 'number' ? _sender.tab.id : msg.tabId;
    sendResponse({
      items: typeof tabId === 'number' && tabId >= 0 ? getObservedMedia(tabId) : [],
    });
    return false;
  }

  if (msg.type === 'GET_OVERLAY_CONFIG') {
    void getBridgeConfig().then((cfg) =>
      sendResponse({
        enabled: cfg.videoOverlayEnabled,
        disabledHosts: cfg.disabledVideoHosts,
        paired: Boolean(cfg.token || getLastNmhStatus().available),
      }),
    );
    return true;
  }

  if (msg.type === 'DISABLE_VIDEO_HOST' && typeof msg.host === 'string') {
    void (async () => {
      const cfg = await getBridgeConfig();
      const nextHosts = Array.from(new Set([...cfg.disabledVideoHosts, msg.host.toLowerCase()]));
      await saveBridgeConfig({ disabledVideoHosts: nextHosts });
      sendResponse({ ok: true });
    })();
    return true;
  }

  if (msg.type === 'PROBE_MEDIA' && typeof msg.url === 'string') {
    void (async () => {
      const referrer =
        typeof msg.referrer === 'string' && msg.referrer ? msg.referrer : _sender.tab?.url;
      const cookies = await extractMediaCookiesHeader(msg.url, referrer, _sender.tab?.incognito);
      const headers: Record<string, string> = {};
      if (referrer) {
        headers.Referer = referrer;
        try {
          headers.Origin = new URL(referrer).origin;
        } catch {
          // ignore
        }
      }
      const res = await probeMediaCached(msg.url, {
        headers,
        cookies,
        referrer,
        user_agent: navigator.userAgent,
      });
      sendResponse(res);
    })();
    return true;
  }

  if (msg.type === 'DOWNLOAD_MEDIA' && typeof msg.url === 'string') {
    void (async () => {
      let cfg = await ensurePairedConfig();

      const mode = msg.mode as 'video' | 'mp3' | 'thumbnail' | 'direct_video';
      const referrer =
        typeof msg.referrer === 'string' && msg.referrer ? msg.referrer : _sender.tab?.url;
      const cookies = await extractMediaCookiesHeader(msg.url, referrer, _sender.tab?.incognito);

      const taskKind =
        mode === 'mp3'
          ? ({
              kind: 'media',
              format_id: null,
              audio_format: 'mp3',
              audio_bitrate: typeof msg.audioBitrate === 'string' ? msg.audioBitrate : null,
            } as const)
          : mode === 'video'
            ? ({
                kind: 'media',
                format_id: typeof msg.formatId === 'string' ? msg.formatId : null,
                audio_format: null,
                audio_bitrate: null,
              } as const)
            : ({ kind: 'http' } as const);

      const safeHeaders: Record<string, string> = {};
      if (msg.headers && typeof msg.headers === 'object') {
        for (const [k, v] of Object.entries(msg.headers as Record<string, unknown>)) {
          if ((k === 'Referer' || k === 'Origin') && typeof v === 'string' && v.length < 2048) {
            safeHeaders[k] = v;
          }
        }
      }

      const payload = {
        url: msg.url,
        filename_hint: typeof msg.filenameHint === 'string' ? msg.filenameHint : undefined,
        headers: safeHeaders,
        cookies,
        referrer: typeof msg.referrer === 'string' ? msg.referrer : _sender.tab?.url,
        user_agent: navigator.userAgent,
        start_immediately: true,
        confirm_in_ui: false,
        task_kind: taskKind,
      };

      let outcome = await submitDownload(cfg, payload, MEDIA_SUBMIT_TIMEOUT_MS);
      if (!outcome.ok && outcome.transportError) {
        const refreshed = await autoPairDaemon(cfg.port);
        if (refreshed) {
          cfg = refreshed;
          outcome = await submitDownload(cfg, payload, MEDIA_SUBMIT_TIMEOUT_MS);
        }
      }

      if (outcome.ok) {
        sendResponse({ ok: true, downloadId: outcome.ack.download_id ?? null });
      } else if (outcome.transportError) {
        sendResponse({
          ok: false,
          code: 'daemon_offline',
          message: tr('bgDownloadSubmitFailed'),
        });
      } else {
        // Surface the daemon's real reason (missing yt-dlp/ffmpeg, blocked URL, bad format, ...).
        sendResponse({ ok: false, code: outcome.code, message: outcome.message });
      }
    })();
    return true;
  }

  return false;
});
