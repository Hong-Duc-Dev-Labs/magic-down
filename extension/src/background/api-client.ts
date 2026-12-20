import { nmhRpc } from './nmh-client';

export interface BridgeConfig {
  port: number;
  token: string;
  interceptionEnabled: boolean;
  minSizeBytes: number;
  videoOverlayEnabled: boolean;
  disabledVideoHosts: string[];
  excludedDomains: string[];
  excludedExtensions: string[];
  bypassKeyEnabled: boolean;
}

export const DEFAULT_CONFIG: BridgeConfig = {
  port: 41920,
  token: '',
  interceptionEnabled: true,
  minSizeBytes: 1024 * 1024, // 1 MiB
  videoOverlayEnabled: true,
  disabledVideoHosts: [],
  excludedDomains: [],
  excludedExtensions: ['tmp', 'part', 'crdownload'],
  bypassKeyEnabled: true,
};

export type DownloadTaskKind =
  | { kind: 'http' }
  | {
      kind: 'media';
      format_id?: string | null;
      audio_format?: string | null;
      audio_bitrate?: string | null;
    };

/** Browser capture hints shown by the in-app confirmation dialog. */
export interface CaptureHintsPayload {
  total_bytes?: number;
  resumable?: boolean;
  mime?: string;
  source_host?: string;
  source_label?: string;
}

export interface AddDownloadPayload {
  url: string;
  filename_hint?: string;
  capture?: CaptureHintsPayload;
  headers: Record<string, string>;
  cookies?: string;
  referrer?: string;
  user_agent?: string;
  start_immediately: boolean;
  confirm_in_ui: boolean;
  /** Explicit user-confirmed bulk picker submission; skips daemon capture popup. */
  bulk_confirmed?: boolean;
  task_kind: DownloadTaskKind;
}

export interface MediaFormatOption {
  format_id: string;
  ext: string;
  resolution: string | null;
  filesize_approx: number | null;
  note: string | null;
  height?: number | null;
  fps?: number | null;
  has_video?: boolean;
  has_audio?: boolean;
}

export interface MediaProbeResult {
  title: string;
  uploader: string | null;
  duration_secs: number | null;
  thumbnail?: string | null;
  formats: MediaFormatOption[];
}

export type ProbeMediaResponse =
  | { ok: true; data: MediaProbeResult }
  | { ok: false; code: string; message: string };

export interface AddDownloadAck {
  type: 'add_download_ack';
  download_id?: string | null;
  queued: boolean;
  pending_add_id?: string | null;
}

export interface DownloadSnapshot {
  id: string;
  url: string;
  filename: string;
  category: string;
  status: string;
  total_bytes: number | null;
  downloaded_bytes: number;
  speed_bps: number;
  eta_secs: number | null;
  error: string | null;
}

export interface DaemonSnapshot {
  protocol_version: number;
  downloads: DownloadSnapshot[];
  settings?: {
    theme?: 'dark' | 'light' | 'system';
  };
  global_speed_bps: number;
  active_count: number;
}

let cachedBridgeConfig: BridgeConfig | null = null;
let bridgeConfigLoad: Promise<BridgeConfig> | null = null;
// Set when storage changes while no cache/load has captured the post-change value yet.
let bridgeConfigDirty = false;
function parseBridgeConfig(stored: Record<string, unknown>): BridgeConfig {
  return {
    port: typeof stored.port === 'number' ? stored.port : DEFAULT_CONFIG.port,
    token: typeof stored.token === 'string' ? stored.token : DEFAULT_CONFIG.token,
    interceptionEnabled: typeof stored.interceptionEnabled === 'boolean' ? stored.interceptionEnabled : DEFAULT_CONFIG.interceptionEnabled,
    minSizeBytes: typeof stored.minSizeBytes === 'number' ? stored.minSizeBytes : DEFAULT_CONFIG.minSizeBytes,
    videoOverlayEnabled: typeof stored.videoOverlayEnabled === 'boolean' ? stored.videoOverlayEnabled : DEFAULT_CONFIG.videoOverlayEnabled,
    disabledVideoHosts: Array.isArray(stored.disabledVideoHosts) ? stored.disabledVideoHosts.filter((h): h is string => typeof h === 'string') : DEFAULT_CONFIG.disabledVideoHosts,
    excludedDomains: Array.isArray(stored.excludedDomains) ? stored.excludedDomains.filter((d): d is string => typeof d === 'string') : DEFAULT_CONFIG.excludedDomains,
    excludedExtensions: Array.isArray(stored.excludedExtensions) ? stored.excludedExtensions.filter((e): e is string => typeof e === 'string') : DEFAULT_CONFIG.excludedExtensions,
    bypassKeyEnabled: typeof stored.bypassKeyEnabled === 'boolean' ? stored.bypassKeyEnabled : DEFAULT_CONFIG.bypassKeyEnabled,
  };
}
export async function getBridgeConfig(): Promise<BridgeConfig> {
  if (cachedBridgeConfig && !bridgeConfigDirty) return cachedBridgeConfig;
  if (!bridgeConfigLoad) {
    bridgeConfigLoad = (async () => {
      while (true) {
        bridgeConfigDirty = false;
        const stored = await chrome.storage.local.get(Object.keys(DEFAULT_CONFIG));
        // A storage change landed while this read was in flight: discard the stale value.
        if (bridgeConfigDirty) continue;
        cachedBridgeConfig = parseBridgeConfig(stored as Record<string, unknown>);
        return cachedBridgeConfig;
      }
    })().finally(() => { bridgeConfigLoad = null; });
  }
  return bridgeConfigLoad;
}
export async function saveBridgeConfig(partial: Partial<BridgeConfig>): Promise<BridgeConfig> {
  const next = { ...(await getBridgeConfig()), ...partial };
  await chrome.storage.local.set(next);
  cachedBridgeConfig = next;
  return next;
}
if (typeof chrome !== 'undefined' && chrome.storage?.onChanged) chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== 'local') return;
  if (!cachedBridgeConfig || bridgeConfigLoad) bridgeConfigDirty = true;
  if (!cachedBridgeConfig) return;
  const next = { ...cachedBridgeConfig } as unknown as Record<string, unknown>;
  for (const [key, change] of Object.entries(changes)) next[key] = change.newValue;
  cachedBridgeConfig = parseBridgeConfig(next);
});

const BRIDGE_PORT_START = 41920;
const BRIDGE_PORT_END = 41930;

let inFlightPair: Promise<BridgeConfig | null> | null = null;

/**
 * Automatically discovers and pairs with the local Magic Down daemon:
 * 1. Primary: Native Messaging (`get_bridge_info`, zero-copy token + auto-wake).
 * 2. Fallback: HTTP `GET /pair` on loopback ports 41920..41930.
 */
export async function autoPairDaemon(preferredPort?: number): Promise<BridgeConfig | null> {
  if (inFlightPair) return inFlightPair;
  inFlightPair = (async () => {
    const nmhRes = await nmhRpc({ command: 'get_bridge_info' }, 3500);
    if (nmhRes.ok && nmhRes.result.type === 'bridge_info') {
      const port = nmhRes.result.port;
      const token = nmhRes.result.token;
      if (typeof token === 'string' && token.length >= 32) {
        return await saveBridgeConfig({
          port: typeof port === 'number' ? port : DEFAULT_CONFIG.port,
          token,
        });
      }
    }

    const ports: number[] = [];
    if (preferredPort && preferredPort >= BRIDGE_PORT_START && preferredPort <= BRIDGE_PORT_END) {
      ports.push(preferredPort);
    }
    for (let p = BRIDGE_PORT_START; p <= BRIDGE_PORT_END; p++) {
      if (!ports.includes(p)) ports.push(p);
    }

    for (const port of ports) {
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 700);
      try {
        const res = await fetch(`http://127.0.0.1:${port}/pair`, {
          method: 'GET',
          signal: ctrl.signal,
        });
        if (res.ok) {
          const data = (await res.json()) as { port?: number; token?: string };
          if (typeof data.token === 'string' && data.token.length >= 32) {
            return await saveBridgeConfig({
              port: typeof data.port === 'number' ? data.port : port,
              token: data.token,
            });
          }
        }
      } catch {
        // Port not listening; try next
      } finally {
        clearTimeout(timer);
      }
    }
    return null;
  })().finally(() => {
    inFlightPair = null;
  });
  return inFlightPair;
}

export async function ensurePairedConfig(): Promise<BridgeConfig> {
  const cfg = await getBridgeConfig();
  if (cfg.token) return cfg;
  return (await autoPairDaemon(cfg.port)) ?? cfg;
}

/**
 * Performs an authenticated daemon request and transparently re-pairs once on HTTP 401.
 */
async function fetchWithAutoPair(
  cfg: BridgeConfig,
  path: string,
  buildInit: (token: string) => RequestInit,
  timeoutMs?: number,
): Promise<Response | null> {
  let activeCfg = cfg.token ? cfg : (await autoPairDaemon(cfg.port)) ?? cfg;
  if (!activeCfg.token) return null;

  const doFetch = async (c: BridgeConfig) => {
    const ctrl = timeoutMs !== undefined ? new AbortController() : null;
    const timer = ctrl ? setTimeout(() => ctrl.abort(), timeoutMs) : null;
    try {
      const init = buildInit(c.token);
      return await fetch(`http://127.0.0.1:${c.port}${path}`, {
        ...init,
        headers: {
          ...init.headers,
          Authorization: `Bearer ${c.token}`,
        },
        signal: ctrl?.signal ?? init.signal,
      });
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  };

  let res = await doFetch(activeCfg);
  if (res.status === 401) {
    const refreshed = await autoPairDaemon(activeCfg.port);
    if (refreshed) {
      activeCfg = refreshed;
      res = await doFetch(activeCfg);
    }
  }
  return res;
}

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || '';
  } catch {
    return '';
  }
}

export async function checkDaemonHealth(
  port: number,
  token: string,
): Promise<{ ok: boolean; error?: string }> {
  if (!token) return { ok: false, error: tr('daemonErrorMissingToken') };
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 2500);
  try {
    const res = await fetch(`http://127.0.0.1:${port}/health`, {
      method: 'GET',
      headers: { Authorization: `Bearer ${token}` },
      signal: ctrl.signal,
    });
    if (res.ok) return { ok: true };
    if (res.status === 401) return { ok: false, error: tr('daemonErrorInvalidToken') };
    if (res.status === 403) return { ok: false, error: tr('daemonErrorOriginRejected') };
    return { ok: false, error: tr('daemonErrorHttp', [String(res.status)]) };
  } catch {
    return { ok: false, error: tr('daemonErrorUnreachable', [String(port)]) };
  } finally {
    clearTimeout(timer);
  }
}

export const FAST_HANDOFF_TIMEOUT_MS = 300;
export const MEDIA_SUBMIT_TIMEOUT_MS = 6000;
export const NMH_SUBMIT_TIMEOUT_FLOOR_MS = 5000;

export type SubmitStrategy = 'http-first' | 'wake-and-fail-open' | 'nmh-first';

/**
 * Chooses the interactive submission path without touching the network.
 * The fast path must never spend its 300 ms browser-pause budget on a cold NMH host.
 */
export function resolveSubmitStrategy(
  fastFailOpen: boolean,
  hasToken: boolean,
): SubmitStrategy {
  if (fastFailOpen) return hasToken ? 'http-first' : 'wake-and-fail-open';
  return 'nmh-first';
}

/** NMH may cold-start the daemon (`DAEMON_WAKE_TIMEOUT` = 3.5 s), so never undercut it. */
export function nmhTimeoutFor(timeoutMs: number): number {
  return Math.max(timeoutMs, NMH_SUBMIT_TIMEOUT_FLOOR_MS);
}

export type SubmitDownloadOutcome =
  | { ok: true; ack: AddDownloadAck }
  | { ok: false; transportError: boolean; code?: string; message: string };

function ackFromResult(result: Record<string, unknown>): AddDownloadAck {
  return {
    type: 'add_download_ack',
    download_id: (result.download_id as string | null | undefined) ?? null,
    queued: Boolean(result.queued),
    pending_add_id: (result.pending_add_id as string | null | undefined) ?? null,
  };
}

async function ackFromHttp(res: Response): Promise<SubmitDownloadOutcome> {
  if (res.ok) {
    const data = (await res.json().catch(() => null)) as AddDownloadAck | null;
    if (data && data.type === 'add_download_ack') return { ok: true, ack: data };
    return { ok: false, transportError: false, message: tr('daemonErrorMalformedResponse') };
  }
  const body = (await res.json().catch(() => null)) as {
    code?: string;
    message?: string;
  } | null;
  return {
    ok: false,
    transportError: res.status === 401 || res.status === 403,
    code: body?.code,
    message: body?.message ?? tr('daemonErrorHttp', [String(res.status)]),
  };
}

/** Direct loopback POST with no port scan / re-pairing (safe inside a 300ms fail-open budget). */
async function postDownloadHttp(
  cfg: BridgeConfig,
  payload: AddDownloadPayload,
  timeoutMs: number,
  externalSignal?: AbortSignal,
): Promise<SubmitDownloadOutcome> {
  const ctrl = new AbortController();
  const abortFromCaller = () => ctrl.abort();
  if (externalSignal) {
    if (externalSignal.aborted) ctrl.abort();
    else externalSignal.addEventListener('abort', abortFromCaller, { once: true });
  }
  const timer = setTimeout(() => ctrl.abort(), Math.max(35, timeoutMs));
  try {
    const res = await fetch(`http://127.0.0.1:${cfg.port}/downloads`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${cfg.token}`,
      },
      body: JSON.stringify(payload),
      signal: ctrl.signal,
    });
    // The fail-open timer may have fired while a mock/slow stack still resolved; never
    // report acceptance after the shared budget is gone.
    if (externalSignal?.aborted) {
      return { ok: false, transportError: true, message: tr('daemonErrorTimeout') };
    }
    return await ackFromHttp(res);
  } catch (err) {
    const aborted = (err instanceof DOMException && err.name === 'AbortError') || externalSignal?.aborted === true;
    return {
      ok: false,
      transportError: true,
      message: aborted ? tr('daemonErrorTimeout') : tr('daemonErrorOffline'),
    };
  } finally {
    clearTimeout(timer);
    externalSignal?.removeEventListener('abort', abortFromCaller);
  }
}

/**
 * Submits a download via Native Messaging primary (auto-wakes the daemon) and falls back to
 * HTTP `POST /downloads`.
 *
 * `fastFailOpen` is the interactive browser-interception hot path: a 300 ms budget that must be
 * honoured by the *total* handoff, because the browser download stays paused only that long.
 * It therefore talks to an already-running, paired daemon directly over loopback and never
 * waits for a cold `magicdown-nmh.exe` process (which needs up to 3.5 s to wake the daemon);
 * an unpaired/offline daemon fails open immediately and is woken in the background.
 */
export async function submitDownload(
  cfg: BridgeConfig,
  payload: AddDownloadPayload,
  timeoutMs = FAST_HANDOFF_TIMEOUT_MS,
  fastFailOpen = false,
  signal?: AbortSignal,
): Promise<SubmitDownloadOutcome> {
  const strategy = resolveSubmitStrategy(fastFailOpen, Boolean(cfg.token));
  if (strategy !== 'nmh-first') {
    if (strategy === 'http-first') {
      if (signal?.aborted) {
        return { ok: false, transportError: true, message: tr('daemonErrorTimeout') };
      }
      const outcome = await postDownloadHttp(cfg, payload, timeoutMs, signal);
      if (outcome.ok) return outcome;
      if (!outcome.transportError) return outcome;
    }
    // Wake/pair the daemon for the next interception without blocking this handoff. This is
    // also the unpaired case: `autoPairDaemon` keeps the `get_bridge_info` token it obtains.
    void autoPairDaemon(cfg.port).catch(() => undefined);
    return {
      ok: false,
      transportError: true,
      message: cfg.token ? tr('daemonErrorUnavailable') : tr('daemonErrorNotPaired'),
    };
  }

  // Non-interactive path: NMH may cold-start the daemon; give it at least the host wake timeout.
  const nmhTimeout = nmhTimeoutFor(timeoutMs);
  const nmhRes = await nmhRpc(
    {
      command: 'add_download',
      ...payload,
    },
    nmhTimeout,
  );
  if (nmhRes.ok) {
    if (nmhRes.result.type === 'add_download_ack') {
      return { ok: true, ack: ackFromResult(nmhRes.result) };
    }
    return {
      ok: false,
      transportError: false,
      message: tr('daemonErrorUnexpectedResponse'),
    };
  }
  if (!nmhRes.transportError) {
    // Preserve the daemon-side reason (tool missing, SSRF block, invalid format, ...).
    return {
      ok: false,
      transportError: false,
      code: nmhRes.code,
      message: nmhRes.message,
    };
  }

  try {
    const res = await fetchWithAutoPair(
      cfg,
      '/downloads',
      () => ({
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      }),
      Math.max(timeoutMs, 3000),
    );
    if (!res) {
      return { ok: false, transportError: true, message: tr('daemonErrorOffline') };
    }
    return await ackFromHttp(res);
  } catch {
    return { ok: false, transportError: true, message: tr('daemonErrorUnreachableShort') };
  }
}

export async function fetchDownloadsSnapshot(cfg: BridgeConfig): Promise<DaemonSnapshot | null> {
  const nmhRes = await nmhRpc({ command: 'get_snapshot' }, 3000);
  if (nmhRes.ok && nmhRes.result.type === 'snapshot') {
    return nmhRes.result as unknown as DaemonSnapshot;
  }
  try {
    const res = await fetchWithAutoPair(cfg, '/downloads', () => ({ method: 'GET' }));
    if (!res || !res.ok) return null;
    return (await res.json()) as DaemonSnapshot;
  } catch {
    return null;
  }
}

export async function controlDownload(
  cfg: BridgeConfig,
  id: string,
  action: 'pause' | 'resume' | 'cancel',
): Promise<boolean> {
  const nmhRes = await nmhRpc({ command: action, id }, 2500);
  if (nmhRes.ok) return true;
  if (!nmhRes.transportError) return false;
  try {
    const res = await fetchWithAutoPair(
      cfg,
      `/downloads/${encodeURIComponent(id)}/${action}`,
      () => ({ method: 'POST' }),
    );
    return Boolean(res?.ok);
  } catch {
    return false;
  }
}

export async function requestShowUi(cfg: BridgeConfig): Promise<boolean> {
  const nmhRes = await nmhRpc({ command: 'show_ui' }, 3500);
  if (nmhRes.ok) return true;
  if (!nmhRes.transportError) return false;
  try {
    const res = await fetchWithAutoPair(cfg, '/show-ui', () => ({ method: 'POST' }));
    return Boolean(res?.ok);
  } catch {
    return false;
  }
}

export interface ProbeMediaAuthOptions {
  headers?: Record<string, string>;
  cookies?: string;
  referrer?: string;
  user_agent?: string;
}

export async function probeMedia(
  cfg: BridgeConfig,
  url: string,
  auth?: ProbeMediaAuthOptions,
  timeoutMs = 25_000,
): Promise<ProbeMediaResponse> {
  const nmhRes = await nmhRpc(
    {
      command: 'probe_media',
      url,
      headers: auth?.headers ?? {},
      cookies: auth?.cookies ?? null,
      referrer: auth?.referrer ?? null,
      user_agent: auth?.user_agent ?? null,
    },
    timeoutMs,
  );
  if (nmhRes.ok && nmhRes.result.type === 'probe_media_result') {
    const data = nmhRes.result as unknown as MediaProbeResult;
    return { ok: true, data };
  }
  if (!nmhRes.ok && !nmhRes.transportError) {
    return {
      ok: false,
      code: nmhRes.code ?? 'probe_error',
      message: nmhRes.message,
    };
  }

  try {
    const res = await fetchWithAutoPair(
      cfg,
      '/media/probe',
      () => ({
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          url,
          headers: auth?.headers ?? {},
          cookies: auth?.cookies,
          referrer: auth?.referrer,
          user_agent: auth?.user_agent,
        }),
      }),
      timeoutMs,
    );
    if (!res) {
      return {
        ok: false,
        code: 'offline',
        message: tr('probeErrorOffline'),
      };
    }
    if (res.ok) {
      const data = (await res.json()) as MediaProbeResult;
      return { ok: true, data };
    }
    const errBody = (await res.json().catch(() => null)) as {
      code?: string;
      message?: string;
    } | null;
    return {
      ok: false,
      code: errBody?.code ?? `http_${res.status}`,
      message: errBody?.message ?? tr('daemonErrorHttp', [String(res.status)]),
    };
  } catch (err) {
    const aborted = err instanceof DOMException && err.name === 'AbortError';
    return {
      ok: false,
      code: aborted ? 'timeout' : 'offline',
      message: aborted ? tr('probeErrorTimeout') : tr('probeErrorUnreachable'),
    };
  }
}
