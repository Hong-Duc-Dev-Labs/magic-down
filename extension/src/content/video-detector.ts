import type { MediaProbeResult, ProbeMediaResponse } from '../background/api-client';
import type { ObservedMediaEntry, ObservedMediaKind } from '../background/media-observer';
import {
  formatBytes,
  formatDuration,
  groupVideoResolutions,
  ResolutionOption,
  sanitizeFilenameStem,
} from './media-formats';
import {
  detectImageFormat,
  extractDomVideoThumbnail,
  extractXiaohongshuNoteId,
} from './platforms/thumbnail';
import {
  buildXDirectVariants,
  DirectVideoVariant,
  extractTweetIdFromVideoElement,
  isXHost,
  matchXEntryForVideo,
  RawXMediaEntry,
  upgradeXThumbnailUrl,
} from './platforms/x';
import {
  canonicalYouTubeUrl,
  extractYouTubeVideoId,
  isYouTubeHost,
  pickBestYouTubeThumbnail,
  resolveYouTubeAnchorRect,
  YtThumbCandidate,
} from './platforms/youtube';
import { isHiddenVideoStyle } from './video-visibility';

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) ?? '';
  } catch {
    return '';
  }
}

interface OverlayConfig {
  enabled: boolean;
  disabledHosts: string[];
  paired: boolean;
}

interface YtMainPayload {
  videoId: string;
  title: string;
  isLive: boolean;
  drmDetected: boolean;
  thumbnails: YtThumbCandidate[];
}

interface WeiboGroup {
  id: string;
  mediaId: string;
  variants: Array<{
    url: string;
    height: number;
    quality: string;
    size: number;
    format: string;
    isHls: boolean;
  }>;
  thumb: string | null;
}

interface OverlayDirectVariant extends DirectVideoVariant {
  formatSelector?: string;
}

interface XhsNoteRecord {
  noteId: string;
  title: string;
  url: string;
  videos?: Array<{
    url: string;
    height: number;
    bitrate: number;
    size: number;
    codec: string;
  }>;
}

interface BiliPlayPayload {
  pageUrl: string;
  title: string;
  videos: Array<{
    id: number;
    height: number;
    width: number;
    bandwidth: number;
    codecs: string;
    frameRate: string;
  }>;
  durl: Array<{
    url: string;
    size: number;
  }>;
}

interface DetectedVideoContext {
  pageUrl: string;
  targetUrl: string;
  probeUrl: string | null;
  isKnownVideoPage: boolean;
  directSrc: string | null;
  directVariants: OverlayDirectVariant[];
  posterUrl: string | null;
  title: string;
  videoEl: HTMLVideoElement | null;
  drmDetected: boolean;
  observedOnly: boolean;
}

const HOST_ID = 'magicdown-video-overlay-root';
const MP3_PRESETS = [
  { label: '320k', bitrate: '320k' },
  { label: '192k', bitrate: '192k' },
  { label: '128k', bitrate: '128k' },
] as const;

/**
 * The overlay tree is page-readable, so never render daemon stderr, file paths, or raw
 * transport text here. Only stable codes are mapped to fixed localized messages.
 */
function localizedProbeError(code?: string): string {
  switch (code) {
    case 'context_invalidated':
      return tr('overlayErrorContextInvalidated') || 'Extension was just updated — reload the page (F5) to reconnect.';
    case 'tool_not_found':
    case 'tool_unverified':
      return tr('overlayErrorToolMissing') || 'yt-dlp.exe / ffmpeg.exe not found. Open Magic Down → Settings → Video & streams to download them automatically.';
    case 'offline':
      return tr('overlayErrorOffline') || 'Magic Down is not running. Open the Magic Down app.';
    case 'timeout':
      return tr('overlayErrorTimeout') || 'Timed out analyzing the video. Please try again.';
    default:
      return tr('overlayErrorGenericProbe') || 'Could not analyze this video. Try downloading directly or open Magic Down for details.';
  }
}

function localizedDownloadError(code?: string): string {
  switch (code) {
    case 'extension_invalidated':
      return tr('overlayErrorDownloadContextInvalidated') || 'Extension was just updated — reload the page (F5) and try again.';
    case 'runtime_error':
      return tr('overlayErrorDownloadRuntime') || 'Could not send the download request. Reload the page and try again.';
    case 'daemon_offline':
      return tr('overlayErrorDaemonOffline') || 'Could not send the download task (check that Magic Down is running).';
    case 'tool_not_found':
    case 'tool_unverified':
      return tr('overlayErrorToolMissingDownload') || 'ffmpeg.exe / yt-dlp.exe is missing for this task. Open Magic Down → Settings → Video & streams to download them automatically.';
    case 'forbidden':
      return tr('overlayErrorForbidden') || 'Magic Down rejected this task. Check the URL and network access permissions in the app.';
    case 'add_failed':
      return tr('overlayErrorAddFailed') || 'Magic Down could not add the download task. Check the URL or open the app for details.';
    default:
      return tr('overlayErrorDownloadFailed') || 'Failed to send download. Open Magic Down for details.';
  }
}

const KNOWN_VIDEO_URL_PATTERNS: RegExp[] = [
  /^https?:\/\/(www\.|m\.|music\.)?youtube\.com\/(watch|shorts|live)/i,
  /^https?:\/\/youtu\.be\/.+/i,
  /^https?:\/\/(www\.|m\.)?tiktok\.com\/@[^/]+\/video\//i,
  /^https?:\/\/(www\.|m\.|web\.)?facebook\.com\/(watch|reel|[^/]+\/videos)/i,
  /^https?:\/\/fb\.watch\/.+/i,
  /^https?:\/\/(www\.)?vimeo\.com\/\d+/i,
  /^https?:\/\/(www\.|m\.)?bilibili\.com\/(video|bangumi\/play)\//i,
  /^https?:\/\/(www\.)?twitch\.tv\/(videos\/|[^/]+\/clip\/)/i,
  /^https?:\/\/(www\.|mobile\.)?(x|twitter)\.com\/[^/]+\/status\/\d+/i,
  /^https?:\/\/(www\.)?dailymotion\.com\/video\//i,
  /^https?:\/\/(www\.)?instagram\.com\/(reel|reels|p)\//i,
  /^https?:\/\/(www\.)?(xiaohongshu|rednote)\.com\/(explore|discovery\/item)\//i,
  /^https?:\/\/(www\.|m\.)?weibo\.(com|cn)\//i,
];

function isHttpUrl(url?: string | null): url is string {
  return Boolean(url && (url.startsWith('http://') || url.startsWith('https://')));
}

function isKnownVideoUrl(url: string): boolean {
  return KNOWN_VIDEO_URL_PATTERNS.some((re) => re.test(url));
}

function extractDirectVideoSrc(video: HTMLVideoElement): string | null {
  if (isHttpUrl(video.currentSrc)) return video.currentSrc;
  if (isHttpUrl(video.src)) return video.src;
  const sources = Array.from(video.querySelectorAll('source'));
  for (const s of sources) {
    if (isHttpUrl(s.src)) return s.src;
  }
  return null;
}

function normalizeObservedUrl(url: string): string {
  const hash = url.indexOf('#');
  return hash >= 0 ? url.slice(0, hash) : url;
}

function isObservedMediaKind(value: unknown): value is ObservedMediaKind {
  return value === 'hls' || value === 'dash' || value === 'video' || value === 'audio';
}

function parseObservedMediaEntry(raw: unknown): ObservedMediaEntry | null {
  if (!raw || typeof raw !== 'object') return null;
  if (!('url' in raw) || typeof raw.url !== 'string' || !isHttpUrl(raw.url)) return null;
  if (!('kind' in raw) || !isObservedMediaKind(raw.kind)) return null;
  const mime = 'mime' in raw && typeof raw.mime === 'string' ? raw.mime : '';
  const size =
    'size' in raw && typeof raw.size === 'number' && Number.isFinite(raw.size) ? raw.size : null;
  const filename =
    'filename' in raw && typeof raw.filename === 'string' && raw.filename ? raw.filename : null;
  const tabId = 'tabId' in raw && typeof raw.tabId === 'number' ? raw.tabId : -1;
  const pageUrl =
    'pageUrl' in raw && typeof raw.pageUrl === 'string' && isHttpUrl(raw.pageUrl)
      ? raw.pageUrl
      : undefined;
  const firstSeen = 'firstSeen' in raw && typeof raw.firstSeen === 'number' ? raw.firstSeen : Date.now();
  const lastSeen =
    'lastSeen' in raw && typeof raw.lastSeen === 'number' ? raw.lastSeen : firstSeen;
  return {
    url: raw.url,
    kind: raw.kind,
    mime,
    size,
    filename,
    tabId,
    ...(pageUrl ? { pageUrl } : {}),
    firstSeen,
    lastSeen,
  };
}

function observedKindLabel(kind: ObservedMediaKind): string {
  switch (kind) {
    case 'hls':
      return tr('overlayNetworkStreamHls') || 'Network stream (HLS)';
    case 'dash':
      return tr('overlayNetworkStreamDash') || 'Network stream (DASH)';
    case 'audio':
      return tr('overlayNetworkStreamAudio') || 'Network stream (audio)';
    default:
      return tr('overlayNetworkStreamVideo') || 'Network stream (video)';
  }
}

function observedKindBadge(item: ObservedMediaEntry): string {
  if (item.kind === 'hls') return 'HLS';
  if (item.kind === 'dash') return 'DASH';
  const path = item.url.split(/[?#]/)[0];
  const dot = path.lastIndexOf('.');
  if (dot > 0) return path.slice(dot + 1).toUpperCase().slice(0, 5);
  return item.kind === 'audio' ? 'AUDIO' : 'VIDEO';
}

function observedHost(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return '';
  }
}

function observedFilenameHint(item: ObservedMediaEntry): string | undefined {
  if (item.filename) return item.filename;
  try {
    const u = new URL(item.url);
    const base = u.pathname.split('/').pop() || '';
    let decoded = base;
    try {
      decoded = decodeURIComponent(base);
    } catch {
      // keep raw path segment
    }
    return decoded ? decoded.slice(0, 120) : undefined;
  } catch {
    return undefined;
  }
}

/** Page-readable label/title for an observed item: filename only, never the full URL. */
export function observedSafeLabel(item: ObservedMediaEntry): string {
  return item.filename || observedFilenameHint(item) || observedKindLabel(item.kind);
}

/**
 * Request context for an observed item. Embedded players may serve media from an iframe,
 * so the observer's recorded pageUrl (not the top-level window.location) is the Referer.
 */
export function observedRequestContext(
  item: Pick<ObservedMediaEntry, 'url' | 'pageUrl'>,
  fallbackPageUrl: string,
): { referer: string; headers: Record<string, string> } {
  const referer = isHttpUrl(item.pageUrl) ? item.pageUrl : fallbackPageUrl;
  const headers: Record<string, string> = { Referer: referer };
  try {
    const origin = new URL(referer).origin;
    if (origin && origin !== 'null') headers.Origin = origin;
  } catch {
    // Leave Origin out when the referer is not a parseable URL.
  }
  return { referer, headers };
}

const OVERLAY_CSS = `
:host {
  all: initial;
  position: fixed;
  z-index: 2147483646;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  color: #f8fafc;
  pointer-events: none;
}
.wrap {
  position: relative;
  display: flex;
  flex-direction: column;
  align-items: flex-end;
  pointer-events: none;
}
.pill {
  pointer-events: auto;
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding: 6px 12px;
  border-radius: 999px;
  border: 1px solid rgba(129, 140, 248, 0.45);
  background: rgba(11, 12, 18, 0.92);
  backdrop-filter: blur(12px);
  color: #f1f5f9;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  box-shadow: 0 8px 24px rgba(2, 6, 23, 0.55);
  transition: transform 0.14s ease, background 0.14s ease, border-color 0.14s ease;
}
.pill:hover {
  background: #6366f1;
  border-color: #818cf8;
  transform: translateY(-1px);
}
.pill-icon {
  width: 14px;
  height: 14px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}
.card {
  pointer-events: auto;
  margin-top: 8px;
  width: 326px;
  max-height: 460px;
  overflow-y: auto;
  border-radius: 12px;
  border: 1px solid rgba(196, 206, 238, 0.11);
  background: rgba(11, 12, 18, 0.96);
  backdrop-filter: blur(16px);
  box-shadow: 0 20px 48px rgba(2, 6, 23, 0.72);
  padding: 12px;
  box-sizing: border-box;
}
.card.hidden { display: none; }
.head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 10px;
}
.brand {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 12.5px;
  font-weight: 700;
  color: #818cf8;
}
.head-actions {
  display: flex;
  align-items: center;
  gap: 4px;
}
.icon-btn {
  border: none;
  background: transparent;
  color: #7c859e;
  font-size: 11px;
  padding: 3px 6px;
  border-radius: 6px;
  cursor: pointer;
}
.icon-btn:hover {
  background: rgba(196, 206, 238, 0.08);
  color: #f1f5f9;
}
.preview {
  display: flex;
  gap: 10px;
  margin-bottom: 10px;
  padding-bottom: 10px;
  border-bottom: 1px solid rgba(196, 206, 238, 0.07);
}
.thumb {
  width: 84px;
  height: 48px;
  border-radius: 7px;
  object-fit: cover;
  background: #151824;
  flex-shrink: 0;
}
.preview-info {
  min-width: 0;
  flex: 1;
}
.title {
  font-size: 12px;
  font-weight: 600;
  line-height: 1.35;
  color: #f1f5f9;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}
.sub {
  margin-top: 3px;
  font-size: 11px;
  color: #7c859e;
}
.mp3-row {
  display: grid;
  grid-template-columns: repeat(3, 1fr);
  gap: 6px;
  margin-bottom: 8px;
}
.thumb-btn-row {
  margin-bottom: 10px;
}
.action-btn {
  width: 100%;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 5px;
  padding: 6px 8px;
  border-radius: 8px;
  border: 1px solid rgba(196, 206, 238, 0.09);
  background: #151824;
  color: #f1f5f9;
  font-size: 11.5px;
  font-weight: 600;
  cursor: pointer;
  transition: background 0.12s ease, border-color 0.12s ease;
}
.action-btn:hover:not(:disabled) {
  background: rgba(99, 102, 241, 0.22);
  border-color: rgba(129, 140, 248, 0.65);
}
.action-btn:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}
.section-label {
  font-size: 10.5px;
  font-weight: 600;
  color: #7c859e;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  margin: 4px 0 6px;
}
.res-list {
  display: flex;
  flex-direction: column;
  gap: 5px;
}
.res-btn {
  width: 100%;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 7px 10px;
  border-radius: 8px;
  border: 1px solid rgba(196, 206, 238, 0.08);
  background: #151824;
  color: #f1f5f9;
  font-size: 12px;
  cursor: pointer;
  text-align: left;
  transition: background 0.12s ease, border-color 0.12s ease;
}
.res-btn:hover {
  background: rgba(99, 102, 241, 0.22);
  border-color: rgba(129, 140, 248, 0.65);
}
.res-left {
  display: flex;
  align-items: center;
  gap: 6px;
  font-weight: 600;
}
.badge {
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  padding: 1px 5px;
  border-radius: 4px;
  background: rgba(99, 102, 241, 0.18);
  color: #a5b4fc;
}
.res-meta {
  font-size: 11px;
  color: #7c859e;
  font-variant-numeric: tabular-nums;
}
.status {
  margin-top: 8px;
  font-size: 11px;
  line-height: 1.4;
  color: #7c859e;
}
.status.ok { color: #22c55e; }
.status.err { color: #fb7185; }
.drm-box {
  padding: 10px;
  border-radius: 8px;
  background: rgba(244, 63, 94, 0.14);
  border: 1px solid rgba(244, 63, 94, 0.32);
  color: #fda4af;
  font-size: 12px;
  line-height: 1.45;
}
.loading {
  padding: 14px 4px;
  text-align: center;
  font-size: 12px;
  color: #7c859e;
}
`;

export class VideoDetectorOverlay {
  private host: HTMLDivElement | null = null;
  private cardEl: HTMLDivElement | null = null;
  private bodyEl: HTMLDivElement | null = null;
  private statusEl: HTMLDivElement | null = null;

  private ctx: DetectedVideoContext | null = null;
  private hoveredVideo: HTMLVideoElement | null = null;
  private isOpen = false;
  private probedUrl: string | null = null;
  private probeRes: ProbeMediaResponse | null = null;
  private probing = false;
  private disabled = false;
  private rafScheduled = false;
  private scanTimer: ReturnType<typeof setTimeout> | null = null;
  private lastUrl = window.location.href;
  private rectCache = new WeakMap<HTMLVideoElement, DOMRect>();

  // MAIN-world sniffer caches
  private ytPayloads = new Map<string, YtMainPayload>();
  private biliCover: { pageUrl: string; title: string; cover: string } | null = null;
  private biliPlay: BiliPlayPayload | null = null;
  private xhsNotes = new Map<string, XhsNoteRecord>();
  private xEntries = new Map<string, RawXMediaEntry>();
  private weiboGroups = new Map<string, WeiboGroup>();
  private sniffedStreams = new Map<string, { kind: string; at: number }>();
  private pageDrmDetected = false;
  private observedMedia: ObservedMediaEntry[] = [];

  public async init(): Promise<void> {
    const cfg = await this.loadConfig();
    if (!cfg || !cfg.enabled) return;
    const host = window.location.hostname.toLowerCase();
    if (cfg.disabledHosts.includes(host)) return;

    this.listenMainWorldSniffer();
    this.listenHoverTracking();
    this.listenObservedMedia();
    this.scan();

    const observer = new MutationObserver(() => this.scheduleScan());
    observer.observe(document.documentElement, { childList: true, subtree: true });

    window.addEventListener('scroll', () => this.schedulePosition(), { passive: true });
    window.addEventListener('resize', () => this.schedulePosition(), { passive: true });
    document.addEventListener('fullscreenchange', () => this.schedulePosition());
    window.addEventListener('popstate', () => this.handleUrlChange());
    window.addEventListener('yt-navigate-finish', () => this.handleUrlChange());

    window.setInterval(() => {
      if (document.hidden) return;
      // Always detect pushState SPA navigation, even while the card is open or host disabled.
      if (window.location.href !== this.lastUrl) this.handleUrlChange();
      else if (this.disabled || this.isOpen) return;
      else if (document.querySelector('video')) this.scan();
    }, 1500);
  }

  private listenMainWorldSniffer(): void {
    window.addEventListener('message', (ev) => {
      if (ev.source !== window || !ev.data || typeof ev.data !== 'object') return;
      const msg = ev.data as Record<string, any>;
      const tag = msg.__mdSniff;
      if (typeof tag !== 'string') return;

      if (tag === 'magicdown:media-sniff:v1' && Array.isArray(msg.items)) {
        for (const it of msg.items) {
          if (it?.k === 'drm') {
            this.pageDrmDetected = true;
          } else if (typeof it?.u === 'string' && isHttpUrl(it.u)) {
            this.sniffedStreams.set(it.u, { kind: String(it.k || ''), at: Date.now() });
            if (this.sniffedStreams.size > 60) {
              const first = this.sniffedStreams.keys().next().value;
              if (first) this.sniffedStreams.delete(first);
            }
          }
        }
        this.scheduleScan();
      } else if (tag === 'magicdown:yt-player:v1' && msg.payload) {
        const p = msg.payload as YtMainPayload;
        this.ytPayloads.set(p.videoId || '_latest', p);
        this.scheduleScan();
      } else if (tag === 'magicdown:bili-cover:v1' && msg.payload) {
        this.biliCover = msg.payload as { pageUrl: string; title: string; cover: string };
        this.scheduleScan();
      } else if (tag === 'magicdown:bili-play:v1' && msg.payload) {
        this.biliPlay = msg.payload as BiliPlayPayload;
        this.scheduleScan();
        if (this.isOpen) this.renderBody();
      } else if (tag === 'magicdown:xhs-note:v1' && Array.isArray(msg.notes)) {
        for (const n of msg.notes as XhsNoteRecord[]) {
          if (n?.noteId && (n?.url || (Array.isArray(n.videos) && n.videos.length > 0))) {
            this.xhsNotes.set(n.noteId, n);
          }
        }
        this.scheduleScan();
        if (this.isOpen) this.renderBody();
      } else if (tag === 'magicdown:x-media:v1' && Array.isArray(msg.entries)) {
        for (const e of msg.entries as RawXMediaEntry[]) {
          if (e?.key && Array.isArray(e.variants)) this.xEntries.set(e.key, e);
        }
        this.scheduleScan();
        if (this.isOpen) this.renderBody();
      } else if (tag === 'magicdown:weibo-group:v1' && Array.isArray(msg.groups)) {
        for (const g of msg.groups as WeiboGroup[]) {
          if (g?.id && Array.isArray(g.variants)) this.weiboGroups.set(g.id, g);
        }
        this.scheduleScan();
        if (this.isOpen) this.renderBody();
      }
    });

    // Request buffered replay from inject-main.ts
    window.postMessage({ __mdSniff: 'magicdown:media-sniff-ready:v1' }, '*');
  }

  private listenObservedMedia(): void {
    try {
      chrome.runtime.onMessage.addListener((msg) => {
        if (!msg || typeof msg !== 'object') return false;
        if (msg.type === 'MEDIA_OBSERVED' && Array.isArray(msg.items)) {
          this.mergeObservedMedia(msg.items);
        }
        return false;
      });
    } catch {
      // Runtime messaging unavailable (invalidated context).
    }
    try {
      chrome.runtime.sendMessage({ type: 'GET_OBSERVED_MEDIA' }, (resp: unknown) => {
        if (chrome.runtime.lastError) return;
        if (resp && typeof resp === 'object' && 'items' in resp && Array.isArray(resp.items)) {
          this.mergeObservedMedia(resp.items);
        }
      });
    } catch {
      // ignore invalidated extension context
    }
  }

  private mergeObservedMedia(items: unknown[]): void {
    const byUrl = new Map<string, ObservedMediaEntry>();
    for (const existing of this.observedMedia) {
      byUrl.set(normalizeObservedUrl(existing.url), existing);
    }
    let changed = false;
    for (const raw of items) {
      const entry = parseObservedMediaEntry(raw);
      if (!entry) continue;
      const key = normalizeObservedUrl(entry.url);
      const prev = byUrl.get(key);
      if (prev) {
        byUrl.set(key, {
          ...prev,
          ...entry,
          mime: entry.mime || prev.mime,
          size: entry.size ?? prev.size,
          filename: entry.filename ?? prev.filename,
          pageUrl: entry.pageUrl ?? prev.pageUrl,
          firstSeen: Math.min(prev.firstSeen, entry.firstSeen),
          lastSeen: Math.max(prev.lastSeen, entry.lastSeen),
        });
      } else {
        byUrl.set(key, entry);
      }
      changed = true;
    }
    if (!changed) return;
    this.observedMedia = Array.from(byUrl.values())
      .sort((a, b) => b.lastSeen - a.lastSeen)
      .slice(0, 50);
    this.scheduleScan();
    // Do not replace the loading state or rebuild buttons under the cursor mid-probe;
    // ensureProbed/renderBody will paint the merged list once the probe settles.
    if (this.isOpen && !this.probing) this.renderBody();
  }

  private visibleObservedMedia(): ObservedMediaEntry[] {
    const skip = new Set<string>();
    if (this.ctx) {
      if (this.ctx.directSrc) skip.add(normalizeObservedUrl(this.ctx.directSrc));
      for (const variant of this.ctx.directVariants) {
        skip.add(normalizeObservedUrl(variant.url));
      }
    }
    return this.observedMedia.filter((item) => !skip.has(normalizeObservedUrl(item.url)));
  }

  private buildObservedContext(): DetectedVideoContext {
    const pageUrl = window.location.href;
    const title = (document.title || window.location.hostname || 'Media')
      .replace(/^\(\d+\)\s*/, '')
      .trim();
    return {
      pageUrl,
      targetUrl: pageUrl,
      probeUrl: null,
      isKnownVideoPage: false,
      directSrc: null,
      directVariants: [],
      posterUrl: null,
      title,
      videoEl: null,
      drmDetected: this.pageDrmDetected,
      observedOnly: true,
    };
  }

  private listenHoverTracking(): void {
    document.addEventListener(
      'pointerover',
      (ev) => {
        if (this.isOpen) return;
        const target = ev.target as Element | null;
        if (!target || target.id === HOST_ID) return;
        let video: HTMLVideoElement | null = null;
        if (target instanceof HTMLVideoElement) {
          video = target;
        } else {
          const scope = target.closest('article, [data-testid="videoPlayer"], .html5-video-player, .bpx-player-video-wrap');
          const found = scope?.querySelector('video');
          if (found instanceof HTMLVideoElement) video = found;
        }
        if (video && video !== this.hoveredVideo) {
          this.hoveredVideo = video;
          this.scheduleScan();
        }
      },
      { passive: true },
    );
  }

  private loadConfig(): Promise<OverlayConfig | null> {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage({ type: 'GET_OVERLAY_CONFIG' }, (resp) => {
          if (chrome.runtime.lastError || !resp) {
            resolve(null);
            return;
          }
          resolve(resp as OverlayConfig);
        });
      } catch {
        resolve(null);
      }
    });
  }

  private handleUrlChange(): void {
    this.lastUrl = window.location.href;
    this.probedUrl = null;
    this.probeRes = null;
    this.probing = false;
    this.pageDrmDetected = false;
    this.hoveredVideo = null;
    this.isOpen = false;
    this.observedMedia = [];
    this.cardEl?.classList.add('hidden');
    if (isYouTubeHost(window.location.hostname)) {
      window.postMessage({ __mdSniff: 'magicdown:yt-probe:v1' }, '*');
    }
    this.scan();
  }

  private scheduleScan(): void {
    if (this.disabled || document.hidden) return;
    if (this.scanTimer) clearTimeout(this.scanTimer);
    this.scanTimer = window.setTimeout(() => { this.scanTimer = null; if (!document.hidden) this.scan(); }, 350);
  }

  private schedulePosition(): void {
    if (this.disabled || !this.host) return;
    window.requestAnimationFrame(() => this.updatePosition());
  }

  private pickActiveVideo(knownPage: boolean): { video: HTMLVideoElement | null; count: number } {
    const all = Array.from(document.querySelectorAll('video'));
    const valid: HTMLVideoElement[] = [];

    for (const v of all) {
      const style = window.getComputedStyle(v);
      if (isHiddenVideoStyle(style)) continue;
      const rect = this.rectCache.get(v) ?? v.getBoundingClientRect();
      this.rectCache.set(v, rect);
      if (rect.width === 0 || rect.height === 0) continue;
      const inView =
        rect.width >= 180 &&
        rect.height >= 110 &&
        rect.bottom > 20 &&
        rect.top < window.innerHeight - 20 &&
        rect.right > 20 &&
        rect.left < window.innerWidth - 20;
      if (!inView && !isYouTubeHost(window.location.hostname)) continue;

      const directSrc = extractDirectVideoSrc(v);
      if (!knownPage && v.muted && v.loop && !v.controls && !v.duration) continue;
      if (!knownPage && !directSrc && v.readyState < 1) continue;
      valid.push(v);
    }

    if (this.hoveredVideo && document.contains(this.hoveredVideo) && valid.includes(this.hoveredVideo)) {
      return { video: this.hoveredVideo, count: valid.length };
    }

    const playing = valid.find((v) => !v.paused && !v.ended);
    if (playing) return { video: playing, count: valid.length };

    let best: HTMLVideoElement | null = null;
    let bestArea = 0;
    for (const v of valid) {
      const r = this.rectCache.get(v) ?? v.getBoundingClientRect();
      const area = r.width * r.height;
      if (area > bestArea) {
        bestArea = area;
        best = v;
      }
    }
    return { video: best, count: valid.length };
  }

  private detectContext(): DetectedVideoContext | null {
    const pageUrl = window.location.href;
    if (!isHttpUrl(pageUrl)) return null;

    const host = window.location.hostname.toLowerCase();
    const isYt = isYouTubeHost(host);
    const isX = isXHost(host);
    const isWeibo = host === 'weibo.com' || host.endsWith('.weibo.com') || host === 'weibo.cn' || host.endsWith('.weibo.cn');
    const isBili = host === 'bilibili.com' || host.endsWith('.bilibili.com');
    const isXhs =
      host === 'xiaohongshu.com' ||
      host.endsWith('.xiaohongshu.com') ||
      host === 'rednote.com' ||
      host.endsWith('.rednote.com');

    const knownPage = isKnownVideoUrl(pageUrl);
    const { video: videoEl, count: videoCount } = this.pickActiveVideo(knownPage);
    if (!knownPage && !videoEl) return null;

    const directSrc = videoEl ? extractDirectVideoSrc(videoEl) : null;
    let targetUrl = knownPage ? pageUrl : (directSrc ?? pageUrl);
    let probeUrl: string | null = targetUrl;
    let title = (document.title || 'Video')
      .replace(/^\(\d+\)\s*/, '')
      .replace(/\s*[-|•]\s*YouTube$/i, '')
      .replace(/_哔哩哔哩_bilibili$/i, '')
      .trim();
    let posterUrl = extractDomVideoThumbnail(videoEl, document, pageUrl, videoCount);
    let directVariants: OverlayDirectVariant[] = [];
    let drmDetected = this.pageDrmDetected;

    // 1. YouTube: canonical URL, MAIN-world title/thumbnail/DRM
    if (isYt) {
      const vid = extractYouTubeVideoId(pageUrl);
      const yt = (vid && this.ytPayloads.get(vid)) || this.ytPayloads.get('_latest');
      const canonical = canonicalYouTubeUrl(pageUrl, yt?.videoId || '');
      if (canonical) {
        targetUrl = canonical;
        probeUrl = canonical;
      }
      if (yt?.title) title = yt.title;
      if (yt?.drmDetected) drmDetected = true;
      const ytThumb = pickBestYouTubeThumbnail(yt?.thumbnails, vid || yt?.videoId || '');
      if (ytThumb) posterUrl = ytThumb;
    }

    // 2. X / Twitter: instant per-tweet GraphQL MP4 variants + ?name=orig thumbnail
    if (isX) {
      const tweetId = extractTweetIdFromVideoElement(videoEl, pageUrl);
      const xEntry = matchXEntryForVideo(Array.from(this.xEntries.values()), {
        tweetId,
        posterUrl: videoEl?.poster || posterUrl || '',
        pageUrl,
      });
      if (xEntry) {
        directVariants = buildXDirectVariants(xEntry, pageUrl);
        if (xEntry.tweetId) {
          targetUrl = `https://x.com/i/status/${xEntry.tweetId}`;
          probeUrl = targetUrl;
        }
        if (xEntry.text) {
          title = xEntry.screenName ? `@${xEntry.screenName} - ${xEntry.text}` : xEntry.text;
        }
        const upgraded = upgradeXThumbnailUrl(xEntry.posterUrl || posterUrl);
        if (upgraded) posterUrl = upgraded;
      } else if (tweetId) {
        targetUrl = `https://x.com/i/status/${tweetId}`;
        probeUrl = targetUrl;
      }
    }

    // 3. Weibo: instant playback_list variants per post
    if (isWeibo && this.weiboGroups.size > 0) {
      const groups = Array.from(this.weiboGroups.values());
      const matched =
        groups.find((g) => directSrc && g.variants.some((v) => v.url === directSrc)) ||
        groups[groups.length - 1];
      if (matched) {
        directVariants = matched.variants
          .filter((v) => !v.isHls)
          .sort((a, b) => b.height - a.height || b.size - a.size)
          .map((v) => ({
            url: v.url,
            label: v.height >= 1080 ? `${v.height}p FHD` : v.height >= 720 ? `${v.height}p HD` : v.quality,
            height: v.height,
            ext: 'mp4',
            filesizeApprox: v.size || null,
            isHls: false,
            headers: { Referer: pageUrl, Origin: window.location.origin },
          }));
        if (matched.thumb) posterUrl = matched.thumb;
      }
    }

    // 4. Bilibili & Xiaohongshu cover + instant direct stream enrichment
    if (isBili) {
      if (this.biliCover?.cover) {
        posterUrl = this.biliCover.cover;
      }
      if (this.biliPlay && this.biliPlay.pageUrl === pageUrl) {
        if (this.biliPlay.durl.length > 0) {
          directVariants = this.biliPlay.durl.map((d, idx) => ({
            url: d.url,
            label: idx === 0 ? 'Bilibili Direct' : `Part ${idx + 1}`,
            height: 0,
            ext: 'mp4',
            filesizeApprox: d.size || null,
            isHls: false,
            headers: { Referer: pageUrl, Origin: window.location.origin },
          }));
        } else if (this.biliPlay.videos.length > 0) {
          const byH = new Map<number, { height: number; fps: number }>();
          for (const v of this.biliPlay.videos) {
            if (!v.height || v.height < 144) continue;
            const fps = Math.round(Number(v.frameRate) || 0);
            const prev = byH.get(v.height);
            if (!prev || fps > prev.fps) {
              byH.set(v.height, { height: v.height, fps });
            }
          }
          directVariants = Array.from(byH.values())
            .sort((a, b) => b.height - a.height)
            .map((v) => ({
              url: pageUrl,
              label: v.fps >= 50 ? `${v.height}p${v.fps}` : `${v.height}p`,
              height: v.height,
              ext: 'mp4',
              filesizeApprox: null,
              isHls: false,
              formatSelector: `bestvideo[height<=${v.height}]+bestaudio/best[height<=${v.height}]`,
              headers: { Referer: pageUrl, Origin: window.location.origin },
            }));
        }
      }
    }
    if (isXhs) {
      const noteId = extractXiaohongshuNoteId(pageUrl);
      const xhs = noteId ? this.xhsNotes.get(noteId) : undefined;
      if (xhs?.url) posterUrl = xhs.url;
      if (xhs?.title) title = xhs.title;
      if (xhs?.videos && xhs.videos.length > 0) {
        const sorted = [...xhs.videos].sort(
          (a, b) => b.height - a.height || b.bitrate - a.bitrate,
        );
        const seenH = new Set<number>();
        for (const v of sorted) {
          if (v.height > 0 && seenH.has(v.height)) continue;
          if (v.height > 0) seenH.add(v.height);
          const isHls = /\.m3u8(?:$|[?#])/i.test(v.url);
          directVariants.push({
            url: v.url,
            label: v.height >= 1080 ? `${v.height}p FHD` : v.height >= 720 ? `${v.height}p HD` : v.height > 0 ? `${v.height}p` : `${tr('overlayLabelOriginal') || 'Original'} (${v.codec.toUpperCase()})`,
            height: v.height,
            ext: 'mp4',
            filesizeApprox: v.size || null,
            isHls,
            headers: { Referer: pageUrl, Origin: window.location.origin },
          });
        }
      } else if (directSrc && /\.(?:mp4|m4v|mov|webm)(?:$|[?#])/i.test(directSrc)) {
        directVariants.push({
          url: directSrc,
          label: tr('overlayLabelOriginalDirect') || 'Original video (Direct)',
          height: 0,
          ext: 'mp4',
          filesizeApprox: null,
          isHls: false,
          headers: { Referer: pageUrl, Origin: window.location.origin },
        });
      }
    }

    // 5. Generic HLS/DASH stream sniffed via MAIN world
    if (!knownPage && !directSrc && directVariants.length === 0) {
      const latestStream = Array.from(this.sniffedStreams.keys())
        .reverse()
        .find((u) => /\.(?:m3u8|mpd)(?:$|[?#])/i.test(u));
      if (latestStream) {
        targetUrl = latestStream;
        probeUrl = latestStream;
      }
    }

    return {
      pageUrl,
      targetUrl,
      probeUrl,
      isKnownVideoPage: knownPage,
      directSrc,
      directVariants,
      posterUrl,
      title,
      videoEl,
      drmDetected,
      observedOnly: false,
    };
  }

  private scan(): void {
    if (this.disabled) return;
    // One rect measurement per element per scan; stale rects broke lazy/hidden players
    // and scroll-in detection.
    this.rectCache = new WeakMap<HTMLVideoElement, DOMRect>();
    const detected = this.detectContext();
    if (!detected && this.observedMedia.length === 0) {
      this.unmount();
      this.ctx = null;
      return;
    }
    const effective = detected ?? this.buildObservedContext();

    const targetChanged =
      this.ctx?.targetUrl !== effective.targetUrl || this.ctx?.observedOnly !== effective.observedOnly;
    const drmChanged = this.ctx?.drmDetected !== effective.drmDetected;
    this.ctx = effective;
    if (targetChanged) {
      this.probedUrl = null;
      this.probeRes = null;
      this.probing = false;
      if (this.isOpen) {
        void this.ensureProbed();
      }
    } else if (drmChanged && this.isOpen && !this.probing) {
      this.renderBody();
    }

    this.ensureMounted();
    this.updatePosition();
  }

  private ensureMounted(): void {
    if (this.host && document.documentElement.contains(this.host)) return;
    const existing = document.getElementById(HOST_ID);
    if (existing) existing.remove();

    const host = document.createElement('div');
    host.id = HOST_ID;
    const shadow = host.attachShadow({ mode: 'closed' });

    const style = document.createElement('style');
    style.textContent = OVERLAY_CSS;

    const wrap = document.createElement('div');
    wrap.className = 'wrap';

    const pill = document.createElement('button');
    pill.type = 'button';
    pill.className = 'pill';
    pill.innerHTML =
      '<span class="pill-icon" aria-hidden="true"><svg viewBox="0 0 16 16" width="14" height="14" fill="currentColor"><path d="M8 1a1 1 0 0 1 1 1v6.586l2.293-2.293a1 1 0 1 1 1.414 1.414l-4 4a1 1 0 0 1-1.414 0l-4-4a1 1 0 0 1 1.414-1.414L7 8.586V2a1 1 0 0 1 1-1Zm-5 12a1 1 0 1 0 0 2h10a1 1 0 1 0 0-2H3Z"/></svg></span>';
    const pillLabel = document.createElement('span');
    pillLabel.textContent = tr('overlayPillLabel') || 'Download video';
    pill.appendChild(pillLabel);
    pill.addEventListener('click', (ev) => {
      if (!ev.isTrusted) return;
      ev.stopPropagation();
      this.toggleCard();
    });

    const card = document.createElement('div');
    card.className = 'card hidden';
    card.addEventListener('click', (ev) => ev.stopPropagation());

    const head = document.createElement('div');
    head.className = 'head';

    const brand = document.createElement('span');
    brand.className = 'brand';
    brand.textContent = 'Magic Down';

    const headActions = document.createElement('div');
    headActions.className = 'head-actions';

    const btnMuteHost = document.createElement('button');
    btnMuteHost.type = 'button';
    btnMuteHost.className = 'icon-btn';
    btnMuteHost.textContent = tr('overlayHideSite') || 'Hide on this site';
    btnMuteHost.addEventListener('click', () => {
      const hostname = window.location.hostname.toLowerCase();
      chrome.runtime.sendMessage({ type: 'DISABLE_VIDEO_HOST', host: hostname });
      this.disabled = true;
      this.unmount();
    });

    const btnClose = document.createElement('button');
    btnClose.type = 'button';
    btnClose.className = 'icon-btn';
    btnClose.textContent = '✕';
    btnClose.setAttribute('aria-label', tr('overlayClose') || 'Close');
    btnClose.addEventListener('click', () => this.closeCard());

    headActions.append(btnMuteHost, btnClose);
    head.append(brand, headActions);

    const body = document.createElement('div');
    const status = document.createElement('div');
    status.className = 'status';

    card.append(head, body, status);
    wrap.append(pill, card);
    shadow.append(style, wrap);
    document.documentElement.appendChild(host);

    this.host = host;
    this.cardEl = card;
    this.bodyEl = body;
    this.statusEl = status;
  }

  private unmount(): void {
    if (this.host) {
      this.host.remove();
      this.host = null;
      this.cardEl = null;
      this.bodyEl = null;
      this.statusEl = null;
    }
  }

  private updatePosition(): void {
    if (!this.host || !this.ctx) return;

    if (document.fullscreenElement) {
      this.host.style.display = 'none';
      return;
    }
    this.host.style.display = 'block';

    let rect = this.ctx.videoEl && document.contains(this.ctx.videoEl)
      ? this.ctx.videoEl.getBoundingClientRect()
      : null;

    if (isYouTubeHost(window.location.hostname)) {
      const playerEl =
        document.getElementById('movie_player') ?? document.getElementById('shorts-player');
      const containerRect = playerEl ? playerEl.getBoundingClientRect() : null;
      const resolved = resolveYouTubeAnchorRect(
        rect,
        containerRect,
        window.innerWidth,
        window.innerHeight,
      );
      if (resolved) rect = resolved as DOMRect;
    }

    if (rect) {
      const visible =
        rect.width >= 180 &&
        rect.height >= 110 &&
        rect.bottom > 40 &&
        rect.top < window.innerHeight - 40 &&
        rect.right > 40 &&
        rect.left < window.innerWidth - 40;

      if (visible) {
        const top = Math.max(12, Math.min(rect.top + 12, window.innerHeight - 60));
        const right = Math.max(12, window.innerWidth - Math.min(rect.right, window.innerWidth) + 12);
        this.host.style.top = `${Math.round(top)}px`;
        this.host.style.right = `${Math.round(right)}px`;
        this.host.style.bottom = 'auto';
        return;
      }
    }

    this.host.style.top = 'auto';
    this.host.style.bottom = '20px';
    this.host.style.right = '20px';
  }

  private toggleCard(): void {
    if (!this.cardEl) return;
    this.isOpen = !this.isOpen;
    this.cardEl.classList.toggle('hidden', !this.isOpen);
    if (this.isOpen) {
      void this.ensureProbed();
    }
  }

  private closeCard(): void {
    this.isOpen = false;
    this.cardEl?.classList.add('hidden');
  }

  private setStatus(text: string, kind: 'idle' | 'ok' | 'err' = 'idle'): void {
    if (!this.statusEl) return;
    this.statusEl.textContent = text;
    this.statusEl.className = kind === 'idle' ? 'status' : `status ${kind}`;
  }

  private async ensureProbed(): Promise<void> {
    if (!this.ctx || !this.bodyEl) return;

    // Observed-only pages (no <video> element, no known player page): never probe the page URL.
    if (this.ctx.observedOnly) {
      this.renderBody();
      return;
    }

    // Instant render when direct platform variants (X / Weibo / RedNote / Bilibili) or DRM are already known!
    if (this.ctx.drmDetected || this.ctx.directVariants.length > 0) {
      this.renderBody();
      return;
    }
    // Generic non-known page with a direct HTML5 MP4/WebM src: render immediately without yt-dlp roundtrip
    if (!this.ctx.isKnownVideoPage && this.ctx.directSrc) {
      this.renderBody();
      return;
    }

    const url = this.ctx.probeUrl || this.ctx.targetUrl;
    if (this.probedUrl === url && this.probeRes) {
      this.renderBody();
      return;
    }
    if (this.probing) return;

    this.probing = true;
    this.setStatus('');
    const loading = document.createElement('div');
    loading.className = 'loading';
    loading.textContent = tr('overlayLoading') || 'Analyzing video resolutions…';
    this.bodyEl.replaceChildren(loading);

    const res = await new Promise<ProbeMediaResponse>((resolve) => {
      if (!chrome?.runtime?.id) {
        resolve({
          ok: false,
          code: 'context_invalidated',
          message: tr('overlayErrorContextInvalidatedProbe') || 'Extension was just updated — reload the page (F5) to continue.',
        });
        return;
      }
      try {
        chrome.runtime.sendMessage({ type: 'PROBE_MEDIA', url, referrer: window.location.href }, (resp) => {
          const errMsg = chrome.runtime.lastError?.message || '';
          if (errMsg || !resp) {
            const invalidated = /invalidated|receiving end does not exist/i.test(errMsg);
            resolve({
              ok: false,
              code: invalidated ? 'context_invalidated' : 'runtime_error',
              message: invalidated
                ? tr('overlayErrorContextInvalidated') || 'Extension was just updated — reload the page (F5) to reconnect.'
                : tr('overlayErrorExtensionConnection', [errMsg || tr('overlayErrorNoResponse') || 'no response']) ||
                  `Extension connection error: ${errMsg || 'no response'}`,
            });
            return;
          }
          resolve(resp as ProbeMediaResponse);
        });
      } catch {
        resolve({
          ok: false,
          code: 'context_invalidated',
          message: tr('overlayErrorContextInvalidated') || 'Extension was just updated — reload the page (F5) to reconnect.',
        });
      }
    });

    this.probing = false;
    this.probedUrl = url;
    this.probeRes = res;
    this.renderBody();
  }

  private renderBody(): void {
    if (!this.bodyEl || !this.ctx) return;
    this.bodyEl.innerHTML = '';

    if (this.ctx.drmDetected) {
      const box = document.createElement('div');
      box.className = 'drm-box';
      box.textContent = tr('overlayDrmNotice') || 'This video stream is protected by DRM and cannot be downloaded.';
      this.bodyEl.appendChild(box);
      return;
    }

    if (this.ctx.observedOnly) {
      this.renderObservedOnlyBody();
      return;
    }

    const probe: MediaProbeResult | null = this.probeRes?.ok ? this.probeRes.data : null;
    const title = probe?.title || this.ctx.title;
    const thumbUrl = probe?.thumbnail || this.ctx.posterUrl;
    const duration = formatDuration(probe?.duration_secs);
    const stem = sanitizeFilenameStem(title);

    // 1. Preview row (thumbnail + title + duration)
    const preview = document.createElement('div');
    preview.className = 'preview';
    if (thumbUrl) {
      const img = document.createElement('img');
      img.className = 'thumb';
      img.src = thumbUrl;
      img.alt = title;
      preview.appendChild(img);
    }
    const info = document.createElement('div');
    info.className = 'preview-info';
    const titleEl = document.createElement('div');
    titleEl.className = 'title';
    titleEl.textContent = title;
    const subEl = document.createElement('div');
    subEl.className = 'sub';
    subEl.textContent = [probe?.uploader, duration].filter(Boolean).join(' • ') || window.location.hostname;
    info.append(titleEl, subEl);
    preview.appendChild(info);
    this.bodyEl.appendChild(preview);

    // 2. Thumbnail 1-click button
    const thumbRow = document.createElement('div');
    thumbRow.className = 'thumb-btn-row';
    const thumbFmt = detectImageFormat(thumbUrl);
    const btnThumb = document.createElement('button');
    btnThumb.type = 'button';
    btnThumb.className = 'action-btn';
    const imgIcon =
      '<svg viewBox="0 0 16 16" width="13" height="13" fill="currentColor" aria-hidden="true"><path d="M2 3a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V4a1 1 0 0 0-1-1H2Zm1 2h10v5.086l-2.293-2.293a1 1 0 0 0-1.414 0L6.5 10.586 5.207 9.293a1 1 0 0 0-1.414 0L3 10.086V5Zm3 1.5a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z"/></svg>';
    btnThumb.innerHTML = imgIcon;
    const thumbLabel = document.createElement('span');
    thumbLabel.textContent = thumbUrl
      ? tr('overlayDownloadThumbnail', [thumbFmt.format]) || `Download Thumbnail image (${thumbFmt.format})`
      : tr('overlayNoThumbnail') || 'No Thumbnail available';
    btnThumb.appendChild(thumbLabel);
    btnThumb.disabled = !thumbUrl;
    btnThumb.addEventListener('click', () => {
      if (!thumbUrl) return;
      void this.triggerDownload({
        mode: 'thumbnail',
        url: thumbUrl,
        filenameHint: `${stem}-thumbnail.${thumbFmt.ext}`,
        label: tr('overlayLabelThumbnail') || 'thumbnail image',
      });
    });
    thumbRow.appendChild(btnThumb);
    this.bodyEl.appendChild(thumbRow);

    // 3. MP3 presets (320k / 192k / 128k)
    const mp3Label = document.createElement('div');
    mp3Label.className = 'section-label';
    mp3Label.textContent = tr('overlayMp3Audio') || 'MP3 audio';
    this.bodyEl.appendChild(mp3Label);

    const mp3Row = document.createElement('div');
    mp3Row.className = 'mp3-row';
    const mp3TargetUrl = this.ctx.probeUrl || this.ctx.targetUrl;
    const musicIcon =
      '<svg viewBox="0 0 16 16" width="12" height="12" fill="currentColor" aria-hidden="true"><path d="M13 1.75a.75.75 0 0 0-.89-.736l-6.5 1.25A.75.75 0 0 0 5 3v7.55a2.5 2.5 0 1 0 1.5 2.2V6.37l5-0.96v3.14a2.5 2.5 0 1 0 1.5 2.2V1.75Z"/></svg>';
    for (const preset of MP3_PRESETS) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'action-btn';
      btn.innerHTML = `${musicIcon}<span>${preset.label}</span>`;
      btn.addEventListener('click', () => {
        void this.triggerDownload({
          mode: 'mp3',
          url: mp3TargetUrl,
          audioBitrate: preset.bitrate,
          filenameHint: `${stem} (${preset.label}).mp3`,
          label: `MP3 ${preset.label}`,
        });
      });
      mp3Row.appendChild(btn);
    }
    this.bodyEl.appendChild(mp3Row);

    // 4. Video resolutions list (instant direct variants OR yt-dlp probe results OR HTML5 src)
    const label = document.createElement('div');
    label.className = 'section-label';
    label.textContent = tr('overlayVideoResolutions') || 'Video resolutions';
    this.bodyEl.appendChild(label);

    const list = document.createElement('div');
    list.className = 'res-list';

    if (this.ctx.directVariants.length > 0) {
      for (const v of this.ctx.directVariants) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'res-btn';

        const left = document.createElement('span');
        left.className = 'res-left';
        const text = document.createElement('span');
        text.textContent = v.label;
        const badge = document.createElement('span');
        badge.className = 'badge';
        badge.textContent = v.isHls ? 'HLS' : v.ext;
        left.append(text, badge);

        const meta = document.createElement('span');
        meta.className = 'res-meta';
        meta.textContent = formatBytes(v.filesizeApprox) || tr('overlayDownloadNow') || 'Download now';

        btn.append(left, meta);
        btn.addEventListener('click', () => {
          void this.triggerDownload({
            mode: v.formatSelector || v.isHls ? 'video' : 'direct_video',
            url: v.url,
            formatId: v.formatSelector,
            headers: v.headers,
            filenameHint: `${stem}${v.height ? ` (${v.height}p)` : ''}.${v.ext}`,
            label: `video ${v.label}`,
          });
        });
        list.appendChild(btn);
      }
    } else if (probe) {
      const options: ResolutionOption[] = groupVideoResolutions(probe.formats);
      if (options.length > 0) {
        for (const opt of options) {
          const btn = document.createElement('button');
          btn.type = 'button';
          btn.className = 'res-btn';

          const left = document.createElement('span');
          left.className = 'res-left';
          const text = document.createElement('span');
          text.textContent = opt.label;
          const badge = document.createElement('span');
          badge.className = 'badge';
          badge.textContent = opt.ext;
          left.append(text, badge);

          const meta = document.createElement('span');
          meta.className = 'res-meta';
          meta.textContent = formatBytes(opt.filesizeApprox) || tr('overlayDownloadNow') || 'Download now';

          btn.append(left, meta);
          btn.addEventListener('click', () => {
            void this.triggerDownload({
              mode: 'video',
              url: this.ctx!.targetUrl,
              formatId: opt.formatSelector,
              filenameHint: `${stem} (${opt.height}p).${opt.ext}`,
              label: `video ${opt.label}`,
            });
          });
          list.appendChild(btn);
        }
      } else {
        list.appendChild(this.createBestFallbackButton(stem));
      }
    } else if (this.ctx.directSrc) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'res-btn';
      const left = document.createElement('span');
      left.className = 'res-left';
      const leftText = document.createElement('span');
      leftText.textContent = tr('overlayOriginalHtml5Video') || 'Original video (HTML5)';
      const badge = document.createElement('span');
      badge.className = 'badge';
      badge.textContent = 'MP4';
      left.append(leftText, badge);
      const meta = document.createElement('span');
      meta.className = 'res-meta';
      meta.textContent = tr('overlayDownloadDirect') || 'Download directly';
      btn.append(left, meta);
      btn.addEventListener('click', () => {
        void this.triggerDownload({
          mode: 'direct_video',
          url: this.ctx!.directSrc!,
          headers: { Referer: window.location.href, Origin: window.location.origin },
          filenameHint: `${stem}.mp4`,
          label: tr('overlayLabelDirectVideo') || 'direct video',
        });
      });
      list.appendChild(btn);
    }

    this.bodyEl.appendChild(list);

    // 4b. Network media observed by the background webRequest observer (deduped vs direct items)
    this.renderObservedSection();

    // 5. Diagnostic status when probe failed
    if (this.probeRes && !this.probeRes.ok) {
      if (this.probeRes.code === 'context_invalidated') {
        const reloadBtn = document.createElement('button');
        reloadBtn.type = 'button';
        reloadBtn.className = 'action-btn';
        reloadBtn.style.marginTop = '8px';
        reloadBtn.textContent = tr('overlayReloadPage') || '↻ Reload page to reconnect';
        reloadBtn.addEventListener('click', () => window.location.reload());
        this.bodyEl.appendChild(reloadBtn);
      }
      this.setStatus(localizedProbeError(this.probeRes.code), 'err');
    }
  }

  private renderObservedOnlyBody(): void {
    if (!this.bodyEl || !this.ctx) return;
    if (this.visibleObservedMedia().length === 0) return;

    const preview = document.createElement('div');
    preview.className = 'preview';
    const info = document.createElement('div');
    info.className = 'preview-info';
    const titleEl = document.createElement('div');
    titleEl.className = 'title';
    titleEl.textContent = this.ctx.title;
    const subEl = document.createElement('div');
    subEl.className = 'sub';
    subEl.textContent = window.location.hostname;
    info.append(titleEl, subEl);
    preview.appendChild(info);
    this.bodyEl.appendChild(preview);

    this.renderObservedSection();
  }

  private renderObservedSection(): void {
    if (!this.bodyEl || !this.ctx) return;
    const items = this.visibleObservedMedia();
    if (items.length === 0) return;

    const label = document.createElement('div');
    label.className = 'section-label';
    label.textContent = tr('overlayNetworkMedia') || 'Network media';
    this.bodyEl.appendChild(label);

    const list = document.createElement('div');
    list.className = 'res-list';
    for (const item of items) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'res-btn';

      const left = document.createElement('span');
      left.className = 'res-left';
      const text = document.createElement('span');
      text.textContent = observedKindLabel(item.kind);
      const badge = document.createElement('span');
      badge.className = 'badge';
      badge.textContent = observedKindBadge(item);
      left.append(text, badge);

      const meta = document.createElement('span');
      meta.className = 'res-meta';
      meta.textContent =
        [observedHost(item.url), formatBytes(item.size)].filter(Boolean).join(' • ') ||
        tr('overlayDownloadNow') ||
        'Download now';

      btn.title = observedSafeLabel(item);
      btn.append(left, meta);
      btn.addEventListener('click', () => {
        const request = observedRequestContext(item, window.location.href);
        const isManifest = item.kind === 'hls' || item.kind === 'dash';
        void this.triggerDownload({
          mode: isManifest ? 'video' : 'direct_video',
          url: item.url,
          headers: request.headers,
          referrer: request.referer,
          filenameHint: observedFilenameHint(item),
          label: observedKindLabel(item.kind),
        });
      });
      list.appendChild(btn);
    }
    this.bodyEl.appendChild(list);
  }

  private createBestFallbackButton(stem: string): HTMLButtonElement {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'res-btn';
    const left = document.createElement('span');
    left.className = 'res-left';
    const leftText = document.createElement('span');
    leftText.textContent = tr('overlayBestQuality') || 'Best quality';
    const badge = document.createElement('span');
    badge.className = 'badge';
    badge.textContent = 'AUTO';
    left.append(leftText, badge);
    const meta = document.createElement('span');
    meta.className = 'res-meta';
    meta.textContent = tr('overlayDownloadNow') || 'Download now';
    btn.append(left, meta);
    btn.addEventListener('click', () => {
      void this.triggerDownload({
        mode: 'video',
        url: this.ctx!.targetUrl,
        filenameHint: `${stem}.mp4`,
        label: tr('overlayLabelBestVideo') || 'best quality video',
      });
    });
    return btn;
  }

  private async triggerDownload(opts: {
    mode: 'video' | 'mp3' | 'thumbnail' | 'direct_video';
    url: string;
    formatId?: string;
    audioBitrate?: string;
    headers?: Record<string, string>;
    referrer?: string;
    filenameHint?: string;
    label: string;
  }): Promise<void> {
    this.setStatus(tr('overlaySendingDownload', [opts.label]) || `Sending download: ${opts.label}…`);
    const resp = await new Promise<{ ok: boolean; code?: string }>((resolve) => {
      if (!chrome?.runtime?.id) {
        resolve({ ok: false, code: 'extension_invalidated' });
        return;
      }
      try {
        chrome.runtime.sendMessage(
          {
            type: 'DOWNLOAD_MEDIA',
            mode: opts.mode,
            url: opts.url,
            formatId: opts.formatId,
            audioBitrate: opts.audioBitrate,
            headers: opts.headers,
            filenameHint: opts.filenameHint,
            referrer: opts.referrer || window.location.href,
          },
          (r) => {
            const errMsg = chrome.runtime.lastError?.message || '';
            if (errMsg || !r) {
              const invalidated = /invalidated|receiving end does not exist/i.test(errMsg);
              resolve({
                ok: false,
                code: invalidated ? 'extension_invalidated' : 'runtime_error',
              });
              return;
            }
            resolve(r as { ok: boolean; code?: string });
          },
        );
      } catch {
        resolve({ ok: false, code: 'extension_invalidated' });
      }
    });

    if (resp.ok) {
      this.setStatus(tr('overlayAddedToMagicDown', [opts.label]) || `Added ${opts.label} to Magic Down ✓`, 'ok');
    } else {
      this.setStatus(localizedDownloadError(resp.code), 'err');
    }
  }
}

function registerModifierKeyTracker(): void {
  let lastSentAlt = false;
  let lastSentCtrl = false;

  const sendState = (altKey: boolean, ctrlKey: boolean) => {
    if (!altKey && !ctrlKey && !lastSentAlt && !lastSentCtrl) {
      return;
    }
    lastSentAlt = altKey;
    lastSentCtrl = ctrlKey;
    try {
      chrome.runtime.sendMessage({ type: 'MODIFIER_STATE', altKey, ctrlKey }, () => {
        void chrome.runtime.lastError;
      });
    } catch {
      // Ignore invalidated extension context
    }
  };

  // Only record Alt/Ctrl modifiers on actual pointer clicks (never on standalone keydown
  // such as Alt+Tab or Ctrl+C), and clear immediately on plain clicks, keyup, or blur.
  window.addEventListener(
    'mousedown',
    (ev) => {
      if (ev.button !== 0) return;
      const target = ev.target instanceof Element ? ev.target : null;
      const interactive = target?.closest('a, button, [role="button"], input[type="submit"], input[type="button"], [download]');
      if ((ev.altKey || ev.ctrlKey) && interactive) {
        sendState(ev.altKey, ev.ctrlKey);
      } else {
        sendState(false, false);
      }
    },
    true,
  );

  window.addEventListener(
    'keyup',
    (ev) => {
      if (ev.key === 'Alt' || ev.key === 'Control') {
        sendState(false, false);
      }
    },
    true,
  );

  window.addEventListener('blur', () => {
    sendState(false, false);
  });
}

if (typeof window !== 'undefined' && typeof document !== 'undefined') {
  registerModifierKeyTracker();

  if (window.top === window) {
    const overlay = new VideoDetectorOverlay();
    void overlay.init();
  }
}
