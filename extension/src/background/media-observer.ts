export type ObservedMediaKind = 'hls' | 'dash' | 'video' | 'audio';

export interface ObservedMediaEntry {
  url: string;
  kind: ObservedMediaKind;
  mime: string;
  size: number | null;
  filename: string | null;
  tabId: number;
  pageUrl?: string;
  firstSeen: number;
  lastSeen: number;
}

export interface MediaHeader {
  name: string;
  value?: string;
}

export type MediaHeadersInput = MediaHeader[] | Record<string, string | string[] | undefined> | undefined;

export interface MediaResponseDetails {
  url: string;
  statusCode?: number;
  type?: string;
  responseHeaders?: MediaHeadersInput;
  documentUrl?: string;
  originUrl?: string;
  initiator?: string;
}

export interface ClassifiedMedia {
  url: string;
  kind: ObservedMediaKind;
  mime: string;
  size: number | null;
  filename: string | null;
  pageUrl?: string;
}

export interface MediaObservation extends ClassifiedMedia {
  tabId: number;
}

export const MEDIA_CACHE_MAX_PER_TAB = 50;
export const MEDIA_OBSERVED_NOTIFY_THROTTLE_MS = 300;

const OBSERVED_RESOURCE_TYPES: Record<string, true> = {
  media: true,
  xmlhttprequest: true,
  other: true,
  object: true,
};
const SEGMENT_EXTENSIONS: Record<string, true> = {
  ts: true,
  m4s: true,
  m4f: true,
  cmfv: true,
  cmfa: true,
  key: true,
};
const MEDIA_KIND_BY_EXT: Record<string, ObservedMediaKind> = {
  m3u8: 'hls',
  mpd: 'dash',
  mp4: 'video',
  webm: 'video',
  mkv: 'video',
  mov: 'video',
  m4v: 'video',
  m4a: 'audio',
  mp3: 'audio',
  flac: 'audio',
  ogg: 'audio',
  wav: 'audio',
};
const REJECT_MIME_EXACT: Record<string, true> = {
  'text/css': true,
  'text/html': true,
  'application/xhtml+xml': true,
  'text/javascript': true,
  'application/javascript': true,
  'application/x-javascript': true,
  'application/ecmascript': true,
  'application/json': true,
};
const REJECT_MIME_PREFIXES = ['image/', 'font/'];
const KIND_PRIORITY: Record<ObservedMediaKind, number> = {
  audio: 1,
  video: 1,
  dash: 2,
  hls: 2,
};

export function isObservedResourceType(type: string | undefined): boolean {
  return typeof type === 'string' && Boolean(OBSERVED_RESOURCE_TYPES[type.toLowerCase()]);
}

export function isSuccessStatus(statusCode: number): boolean {
  return Number.isFinite(statusCode) && statusCode >= 200 && statusCode <= 299;
}

function parseUrl(url: string): URL | null {
  try {
    return new URL(url);
  } catch {
    return null;
  }
}

function urlExtension(u: URL): string {
  const base = u.pathname.split('/').pop() || '';
  const dot = base.lastIndexOf('.');
  if (dot <= 0 || dot === base.length - 1) return '';
  return base.slice(dot + 1).toLowerCase();
}

/**
 * Transport-stream/DASH segment URLs and numeric-only segment names are noise:
 * an HLS/DASH manifest alone is what the downloader needs.
 */
export function isSegmentNoiseUrl(url: string): boolean {
  const u = parseUrl(url);
  if (!u) return true;
  const base = (u.pathname.split('/').pop() || '').toLowerCase();
  if (!base) return true;
  const dot = base.lastIndexOf('.');
  const ext = dot > 0 ? base.slice(dot + 1) : '';
  if (SEGMENT_EXTENSIONS[ext]) return true;
  const stem = dot > 0 ? base.slice(0, dot) : base;
  if (/^\d+$/.test(stem)) return true;
  return false;
}

/**
 * Media-looking segment URLs (e.g. seg-1.mp4, seg_00012.aac, chunk_3.m4s).
 * Unlike isSegmentNoiseUrl these are only suppressed once the tab has a manifest,
 * so a standalone file named like a segment can still be offered.
 */
export function isLikelySegmentUrl(url: string): boolean {
  const u = parseUrl(url);
  if (!u) return true;
  let base = u.pathname.split('/').pop() || '';
  try {
    base = decodeURIComponent(base);
  } catch {
    // keep raw path segment
  }
  base = base.toLowerCase();
  if (!base) return true;
  const dot = base.lastIndexOf('.');
  const ext = dot > 0 ? base.slice(dot + 1) : '';
  if (SEGMENT_EXTENSIONS[ext]) return true;
  const stem = dot > 0 ? base.slice(0, dot) : base;
  if (/^\d+$/.test(stem)) return true;
  return /^(?:seg|segment|chunk|frag|fragment|part|piece|slice|init|media)(?:[-_.]?\d+)?$/i.test(stem)
    || /(?:^|[-_.])(?:seg|segment|chunk|frag|fragment|part|piece|slice|init)[-_.]?\d+$/i.test(stem);
}

function isManifestKind(kind: ObservedMediaKind): boolean {
  return kind === 'hls' || kind === 'dash';
}

function isSegmentMedia(observation: Pick<ObservedMediaEntry, 'url' | 'kind'>): boolean {
  return (
    (observation.kind === 'video' || observation.kind === 'audio') &&
    isLikelySegmentUrl(observation.url)
  );
}

export function getHeader(headers: MediaHeadersInput, name: string): string | null {
  if (!headers) return null;
  const target = name.toLowerCase();
  if (Array.isArray(headers)) {
    for (const header of headers) {
      if (
        header &&
        typeof header.name === 'string' &&
        header.name.toLowerCase() === target &&
        typeof header.value === 'string'
      ) {
        return header.value;
      }
    }
    return null;
  }
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() !== target || value == null) continue;
    return Array.isArray(value) ? (value[0] ?? null) : String(value);
  }
  return null;
}

export function parseContentLength(raw: string | number | null | undefined): number | null {
  if (raw == null) return null;
  const text = String(raw).trim();
  if (!/^\d+$/.test(text)) return null;
  const value = Number(text);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

/** Total entity length from a 206 `Content-Range: bytes start-end/total` header. */
export function parseContentRangeTotal(raw: string | null | undefined): number | null {
  if (typeof raw !== 'string') return null;
  const match = /^\s*bytes\s+\d+-\d+\/(\d+)\s*$/i.exec(raw);
  if (!match) return null;
  const value = Number(match[1]);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

function safeDecode(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

export function parseContentDispositionFilename(header: string | null | undefined): string | null {
  if (!header || typeof header !== 'string') return null;
  let raw: string | null = null;

  const extMatch = /filename\*\s*=\s*([^;]+)/i.exec(header);
  if (extMatch) {
    let value = extMatch[1].trim();
    if (value.startsWith('"') && value.endsWith('"')) value = value.slice(1, -1);
    const parts = value.split("'");
    const encoded = parts.length >= 3 ? parts.slice(2).join("'") : value;
    raw = safeDecode(encoded);
  }
  if (!raw) {
    const quoted = /(?:^|;)\s*filename\s*=\s*"((?:\\.|[^"\\])*)"/i.exec(header);
    if (quoted) raw = quoted[1].replace(/\\(.)/g, '$1');
  }
  if (!raw) {
    const bare = /(?:^|;)\s*filename\s*=\s*([^;]+)/i.exec(header);
    if (bare) raw = safeDecode(bare[1].trim().replace(/^"|"$/g, ''));
  }
  if (!raw) return null;

  let name = raw.split(/[\\/]/).pop() || '';
  name = name.replace(/[\u0000-\u001f\u007f]/g, '').trim();
  if (!name || name === '.' || name === '..') return null;
  return name.slice(0, 255);
}

export function classifyMedia(url: string, contentType?: string | null): ObservedMediaKind | null {
  const u = parseUrl(url);
  if (!u || (u.protocol !== 'http:' && u.protocol !== 'https:')) return null;
  if (isSegmentNoiseUrl(url)) return null;

  const mime = (contentType || '').split(';')[0].trim().toLowerCase();
  if (mime) {
    if (REJECT_MIME_EXACT[mime] || REJECT_MIME_PREFIXES.some((p) => mime.startsWith(p))) {
      return null;
    }
    if (mime.includes('mpegurl') || mime.includes('m3u8')) return 'hls';
    if (mime.includes('dash+xml')) return 'dash';
    if (mime === 'video/mp2t') return null;
    if (mime.startsWith('video/')) return 'video';
    if (mime.startsWith('audio/')) return 'audio';
  }

  const ext = urlExtension(u);
  const byExt = ext ? MEDIA_KIND_BY_EXT[ext] : undefined;
  return byExt ?? null;
}

function pickPageUrl(details: MediaResponseDetails): string | undefined {
  for (const candidate of [details.documentUrl, details.originUrl, details.initiator]) {
    if (typeof candidate !== 'string' || !candidate) continue;
    const u = parseUrl(candidate);
    if (u && (u.protocol === 'http:' || u.protocol === 'https:')) return candidate;
  }
  return undefined;
}

export function classifyMediaResponse(details: MediaResponseDetails): ClassifiedMedia | null {
  if (!details || typeof details.url !== 'string' || !details.url) return null;
  if (details.type && !isObservedResourceType(details.type)) return null;
  if (typeof details.statusCode === 'number' && !isSuccessStatus(details.statusCode)) return null;

  const headers = details.responseHeaders;
  const contentType = getHeader(headers, 'content-type') ?? '';
  const kind = classifyMedia(details.url, contentType);
  if (!kind) return null;

  const mime = contentType.split(';')[0].trim().toLowerCase().slice(0, 120);
  const filename = parseContentDispositionFilename(getHeader(headers, 'content-disposition'));
  const rangeTotal =
    details.statusCode === 206 ? parseContentRangeTotal(getHeader(headers, 'content-range')) : null;
  const size = rangeTotal ?? parseContentLength(getHeader(headers, 'content-length'));
  const pageUrl = pickPageUrl(details);

  const result: ClassifiedMedia = {
    url: details.url,
    kind,
    mime,
    size,
    filename,
  };
  if (pageUrl) result.pageUrl = pageUrl;
  return result;
}

export interface MediaObserverStoreOptions {
  maxEntries?: number;
  now?: () => number;
}

export interface MediaObserverStore {
  recordMediaResponse(observation: MediaObservation, now?: number): ObservedMediaEntry | null;
  getObservedMedia(tabId: number, now?: number): ObservedMediaEntry[];
  clearTab(tabId: number): void;
}

export function createMediaObserverStore(options: MediaObserverStoreOptions = {}): MediaObserverStore {
  const maxEntries = Math.max(1, options.maxEntries ?? MEDIA_CACHE_MAX_PER_TAB);
  const clock = options.now ?? (() => Date.now());
  const byTab = new Map<number, ObservedMediaEntry[]>();

  const record = (observation: MediaObservation, nowInput?: number): ObservedMediaEntry | null => {
    const now = typeof nowInput === 'number' ? nowInput : clock();
    if (!observation || typeof observation.url !== 'string' || !observation.url) return null;
    if (typeof observation.tabId !== 'number' || observation.tabId < 0) return null;

    let list = byTab.get(observation.tabId) ?? [];
    const existing = list.find((entry) => entry.url === observation.url);
    if (existing) {
      existing.lastSeen = now;
      if (!existing.mime && observation.mime) existing.mime = observation.mime;
      if (existing.size == null && observation.size != null) existing.size = observation.size;
      if (!existing.filename && observation.filename) existing.filename = observation.filename;
      if (!existing.pageUrl && observation.pageUrl) existing.pageUrl = observation.pageUrl;
      if (KIND_PRIORITY[observation.kind] > KIND_PRIORITY[existing.kind]) {
        existing.kind = observation.kind;
      }
      byTab.set(observation.tabId, list);
      return { ...existing };
    }

    const candidateIsManifest = isManifestKind(observation.kind);
    if (isSegmentMedia(observation) && list.some((entry) => isManifestKind(entry.kind))) {
      return null;
    }
    if (candidateIsManifest) {
      // A manifest makes previously recorded segments redundant noise.
      list = list.filter((entry) => !isSegmentMedia(entry));
    }

    if (list.length >= maxEntries) {
      let victimIdx = -1;
      for (let i = 0; i < list.length; i += 1) {
        if (isManifestKind(list[i].kind)) continue;
        if (victimIdx < 0 || list[i].lastSeen < list[victimIdx].lastSeen) victimIdx = i;
      }
      if (victimIdx < 0) {
        if (!candidateIsManifest) return null;
        victimIdx = 0;
        for (let i = 1; i < list.length; i += 1) {
          if (list[i].lastSeen < list[victimIdx].lastSeen) victimIdx = i;
        }
      }
      list.splice(victimIdx, 1);
    }

    const entry: ObservedMediaEntry = {
      url: observation.url,
      kind: observation.kind,
      mime: observation.mime || '',
      size: observation.size ?? null,
      filename: observation.filename ?? null,
      tabId: observation.tabId,
      ...(observation.pageUrl ? { pageUrl: observation.pageUrl } : {}),
      firstSeen: now,
      lastSeen: now,
    };
    list.push(entry);
    byTab.set(observation.tabId, list);
    return { ...entry };
  };

  const get = (tabId: number): ObservedMediaEntry[] => {
    if (typeof tabId !== 'number' || tabId < 0) return [];
    const list = byTab.get(tabId);
    return list ? list.map((entry) => ({ ...entry })) : [];
  };

  return {
    recordMediaResponse: record,
    getObservedMedia: get,
    clearTab: (tabId: number) => {
      byTab.delete(tabId);
    },
  };
}

const defaultStore = createMediaObserverStore();

export function recordMediaResponse(
  observation: MediaObservation,
  now?: number,
): ObservedMediaEntry | null {
  return defaultStore.recordMediaResponse(observation, now);
}

export function getObservedMedia(tabId: number): ObservedMediaEntry[] {
  return defaultStore.getObservedMedia(tabId);
}

export function clearTab(tabId: number): void {
  defaultStore.clearTab(tabId);
}

function sendObservedMedia(tabId: number): void {
  const items = getObservedMedia(tabId);
  if (items.length === 0) return;
  try {
    chrome.tabs.sendMessage(tabId, { type: 'MEDIA_OBSERVED', items }, () => {
      // No content script on this tab (or page still loading) — drop silently.
      void chrome.runtime.lastError;
    });
  } catch {
    // Tab closed or messaging unavailable.
  }
}

export function registerMediaObserver(): void {
  if (typeof chrome === 'undefined') return;
  const webRequest = chrome.webRequest;
  const tabs = chrome.tabs;
  if (!webRequest?.onHeadersReceived?.addListener) return;

  const pendingNotify = new Map<number, number>();
  const scheduleNotify = (tabId: number): void => {
    if (pendingNotify.has(tabId)) return;
    const timer: number = globalThis.setTimeout(() => {
      pendingNotify.delete(tabId);
      sendObservedMedia(tabId);
    }, MEDIA_OBSERVED_NOTIFY_THROTTLE_MS);
    pendingNotify.set(tabId, timer);
  };

  try {
    // Non-blocking listener: observes response headers only, never alters requests.
    webRequest.onHeadersReceived.addListener(
      (details) => {
        if (!details || typeof details.tabId !== 'number' || details.tabId < 0) return;
        // Chrome/Firefox expose documentUrl/originUrl on webRequest details; @types/chrome omits them.
        const extra = details as chrome.webRequest.WebResponseHeadersDetails & {
          documentUrl?: string;
          originUrl?: string;
        };
        const classified = classifyMediaResponse({
          url: details.url,
          statusCode: details.statusCode,
          type: details.type,
          responseHeaders: details.responseHeaders as MediaHeadersInput,
          documentUrl: extra.documentUrl,
          originUrl: extra.originUrl,
          initiator: details.initiator,
        });
        if (!classified) return;
        const entry = recordMediaResponse({ ...classified, tabId: details.tabId });
        if (entry) scheduleNotify(details.tabId);
      },
      { urls: ['http://*/*', 'https://*/*'] },
      ['responseHeaders'],
    );
  } catch {
    return;
  }

  const clearForTab = (tabId: number): void => {
    if (typeof tabId !== 'number' || tabId < 0) return;
    const timer = pendingNotify.get(tabId);
    if (timer !== undefined) {
      globalThis.clearTimeout(timer);
      pendingNotify.delete(tabId);
    }
    clearTab(tabId);
  };

  try {
    tabs?.onRemoved?.addListener((tabId) => clearForTab(tabId));
  } catch {
    // tabs API event unavailable.
  }

  // Observed media belongs to the current document only: clear it on every main-frame
  // navigation/reload so the next page cannot receive the previous page's URLs.
  try {
    chrome.webNavigation?.onCommitted?.addListener((details) => {
      if (details && details.frameId === 0) clearForTab(details.tabId);
    });
  } catch {
    // webNavigation API event unavailable.
  }

  try {
    tabs?.onUpdated?.addListener((tabId, changeInfo) => {
      if (changeInfo && typeof changeInfo.url === 'string') clearForTab(tabId);
    });
  } catch {
    // tabs API event unavailable.
  }
}
