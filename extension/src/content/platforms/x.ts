// X / Twitter GraphQL variant matching, DOM tweet scoping, and ?name=orig thumbnail upgrader.

function tr(key: string): string {
  try {
    return chrome.i18n?.getMessage?.(key) ?? '';
  } catch {
    return '';
  }
}

export interface RawXVariant {
  url: string;
  content_type?: string;
  bitrate?: number;
}

export interface RawXMediaEntry {
  key: string;
  tweetId: string;
  mediaId: string;
  posterUrl: string;
  text: string;
  screenName: string;
  width: number;
  height: number;
  variants: RawXVariant[];
}

export interface DirectVideoVariant {
  url: string;
  label: string;
  height: number;
  ext: string;
  filesizeApprox: number | null;
  isHls: boolean;
  headers?: Record<string, string>;
}

export function isXHost(hostname: string): boolean {
  const h = hostname.toLowerCase().trim();
  return h === 'x.com' || h.endsWith('.x.com') || h === 'twitter.com' || h.endsWith('.twitter.com');
}

export function extractXTweetId(rawUrl: string): string {
  try {
    const u = new URL(rawUrl, 'https://x.com');
    if (!isXHost(u.hostname)) return '';
    const m = u.pathname.match(/\/(?:status|statuses)\/(\d{5,25})(?:\/|$)/i);
    return m ? m[1] : '';
  } catch {
    return '';
  }
}

export function upgradeXThumbnailUrl(rawUrl?: string | null): string {
  if (typeof rawUrl !== 'string') return '';
  let trimmed = rawUrl.trim();
  if (!trimmed) return '';
  if (trimmed.startsWith('//')) trimmed = `https:${trimmed}`;
  if (!/^https?:\/\//i.test(trimmed)) return '';
  try {
    const u = new URL(trimmed);
    const h = u.hostname.toLowerCase();
    if (h === 'pbs.twimg.com' || h.endsWith('.twimg.com')) {
      u.pathname = u.pathname.replace(/:(?:thumb|small|medium|large|orig)$/i, '');
      u.searchParams.set('name', 'orig');
    }
    return u.toString();
  } catch {
    return trimmed;
  }
}

export function normalizeXPosterKey(rawUrl?: string | null): string {
  if (typeof rawUrl !== 'string' || !rawUrl.trim()) return '';
  try {
    const u = new URL(rawUrl.trim(), 'https://pbs.twimg.com');
    return u.pathname
      .replace(/:(?:thumb|small|medium|large|orig)$/i, '')
      .replace(/\.(?:jpg|jpeg|png|webp)$/i, '')
      .toLowerCase();
  } catch {
    return '';
  }
}

export function inferXVideoResolution(rawUrl: string): { height: number; label: string } {
  try {
    const u = new URL(rawUrl);
    const m = u.pathname.match(/\/(\d{3,4})x(\d{3,4})(?:\/|$)/i);
    if (m) {
      const w = Number.parseInt(m[1], 10);
      const h = Number.parseInt(m[2], 10);
      const shortSide = Math.min(w, h);
      if (shortSide >= 144 && shortSide <= 4320) {
        return { height: shortSide, label: `${shortSide}p` };
      }
    }
  } catch {
    // ignore
  }
  return { height: 0, label: tr('overlayLabelOriginal') || 'Original' };
}

export function extractTweetIdFromVideoElement(videoEl: HTMLVideoElement | null, pageUrl: string): string {
  if (videoEl) {
    const scopes: Element[] = [];
    const quoted = videoEl.closest('[role="link"][tabindex="0"]');
    const article = videoEl.closest('article[data-testid="tweet"], article');
    if (quoted && quoted !== article) scopes.push(quoted);
    if (article) scopes.push(article);

    for (const scope of scopes) {
      const timeLinks = Array.from(scope.querySelectorAll('a[href*="/status/"] time'));
      for (const tEl of timeLinks) {
        const a = tEl.closest<HTMLAnchorElement>('a[href]');
        const id = extractXTweetId(a?.href || a?.getAttribute('href') || '');
        if (id) return id;
      }
      const links = Array.from(scope.querySelectorAll<HTMLAnchorElement>('a[href*="/status/"]'));
      for (const a of links) {
        const id = extractXTweetId(a.href || a.getAttribute('href') || '');
        if (id) return id;
      }
    }
  }
  return extractXTweetId(pageUrl);
}

export function matchXEntryForVideo(
  entries: RawXMediaEntry[],
  opts: { tweetId?: string; posterUrl?: string; pageUrl?: string },
): RawXMediaEntry | null {
  if (!entries.length) return null;

  const targetPosterKey = normalizeXPosterKey(opts.posterUrl);
  if (targetPosterKey) {
    for (let i = entries.length - 1; i >= 0; i--) {
      if (normalizeXPosterKey(entries[i].posterUrl) === targetPosterKey) {
        return entries[i];
      }
    }
  }

  const tid = (opts.tweetId || '').trim();
  if (tid) {
    for (let i = entries.length - 1; i >= 0; i--) {
      if (entries[i].tweetId === tid) return entries[i];
    }
  }

  if (!tid && opts.pageUrl) {
    const pageTid = extractXTweetId(opts.pageUrl);
    if (pageTid) {
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i].tweetId === pageTid) return entries[i];
      }
    }
  }

  return null;
}

export function buildXDirectVariants(entry: RawXMediaEntry, pageUrl: string): DirectVideoVariant[] {
  const headers = {
    Referer: pageUrl || 'https://x.com/',
    Origin: 'https://x.com',
  };
  const mp4s: Array<DirectVideoVariant & { bitrate: number }> = [];
  const hls: DirectVideoVariant[] = [];
  const seen = new Set<string>();

  for (const v of entry.variants) {
    if (!v.url || seen.has(v.url)) continue;
    seen.add(v.url);
    const ct = (v.content_type || '').toLowerCase();
    const path = v.url.split('?')[0].toLowerCase();
    const bitrate = Number(v.bitrate) || 0;

    if (ct === 'video/mp4' || path.endsWith('.mp4')) {
      const res = inferXVideoResolution(v.url);
      const label =
        res.height > 0
          ? res.height >= 1080
            ? `${res.height}p FHD`
            : res.height >= 720
              ? `${res.height}p HD`
              : `${res.height}p`
          : bitrate > 0
            ? `${(bitrate / 1_000_000).toFixed(1)} Mbps`
            : tr('overlayLabelOriginal') || 'Original';
      mp4s.push({
        url: v.url,
        label,
        height: res.height,
        ext: 'mp4',
        filesizeApprox: null,
        isHls: false,
        headers,
        bitrate,
      });
    } else if (ct.includes('mpegurl') || path.endsWith('.m3u8')) {
      hls.push({
        url: v.url,
        label: tr('overlayLabelHlsStream') || 'HLS Stream',
        height: 0,
        ext: 'mp4',
        filesizeApprox: null,
        isHls: true,
        headers,
      });
    }
  }

  mp4s.sort((a, b) => b.height - a.height || b.bitrate - a.bitrate);
  if (mp4s.length > 0) {
    return mp4s.map(({ bitrate: _b, ...rest }) => rest);
  }
  return hls;
}
