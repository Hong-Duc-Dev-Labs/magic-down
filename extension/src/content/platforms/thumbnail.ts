// Smart multi-platform thumbnail extractor adapted from Hong-Duc-Dev-Labs/magic-down.

const FORMAT_BY_EXT: Record<string, { format: string; ext: string }> = {
  jpg: { format: 'JPG', ext: 'jpg' },
  jpeg: { format: 'JPG', ext: 'jpg' },
  png: { format: 'PNG', ext: 'png' },
  webp: { format: 'WEBP', ext: 'webp' },
  gif: { format: 'GIF', ext: 'gif' },
  avif: { format: 'AVIF', ext: 'avif' },
};

export function normalizeThumbnailUrl(rawUrl?: string | null, baseUrl?: string): string {
  if (typeof rawUrl !== 'string') return '';
  let trimmed = rawUrl.trim();
  if (!trimmed) return '';
  if (trimmed.startsWith('//')) trimmed = `https:${trimmed}`;
  if (/^(?:data:|blob:|javascript:|about:)/i.test(trimmed)) return '';
  try {
    const u = baseUrl ? new URL(trimmed, baseUrl) : new URL(trimmed);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return '';
    return u.toString();
  } catch {
    return '';
  }
}

export function detectImageFormat(rawUrl?: string | null): { format: string; ext: string } {
  const fallback = { format: 'JPG', ext: 'jpg' };
  if (typeof rawUrl !== 'string' || !rawUrl.trim()) return fallback;
  try {
    const u = new URL(rawUrl, 'https://example.com');
    const path = u.pathname.toLowerCase();
    const m = path.match(/\.([a-z0-9]{3,4})$/);
    if (m && FORMAT_BY_EXT[m[1]]) return FORMAT_BY_EXT[m[1]];
    for (const param of ['fm', 'format', 'f', 'ext']) {
      const val = (u.searchParams.get(param) || '').toLowerCase().trim();
      if (FORMAT_BY_EXT[val]) return FORMAT_BY_EXT[val];
    }
    const bangIdx = path.indexOf('!');
    if (bangIdx !== -1) {
      const xhsFmt = path.slice(bangIdx + 1).match(/(?:^|[_-])(webp|jpg|jpeg|png|gif|avif)(?:[_-]|$)/i);
      if (xhsFmt && FORMAT_BY_EXT[xhsFmt[1].toLowerCase()]) {
        return FORMAT_BY_EXT[xhsFmt[1].toLowerCase()];
      }
    }
    const suffixMatch = path.match(/\.(jpg|jpeg|png|webp|gif|avif)(?:@|!|_|$)/i);
    if (suffixMatch && FORMAT_BY_EXT[suffixMatch[1].toLowerCase()]) {
      return FORMAT_BY_EXT[suffixMatch[1].toLowerCase()];
    }
  } catch {
    // ignore
  }
  return fallback;
}

export function isSingleVideoPage(pageUrl: string, videoCount: number): boolean {
  if (videoCount > 1) return false;
  try {
    const u = new URL(pageUrl);
    const host = u.hostname.toLowerCase();
    const path = u.pathname.toLowerCase();

    if (host === 'x.com' || host.endsWith('.x.com') || host === 'twitter.com' || host.endsWith('.twitter.com')) {
      return /\/(?:status|statuses)\/\d{5,25}(?:\/|$)/i.test(path);
    }
    if (path === '/' || path === '' || path === '/feed' || path === '/home' || path === '/explore' || path === '/explore/') {
      if (
        host.endsWith('facebook.com') ||
        host.endsWith('weibo.com') ||
        host.endsWith('weibo.cn') ||
        host.endsWith('douyin.com') ||
        host.endsWith('tiktok.com') ||
        host.endsWith('youtube.com') ||
        host.endsWith('bilibili.com') ||
        host.endsWith('xiaohongshu.com') ||
        host.endsWith('rednote.com')
      ) {
        return false;
      }
    }
    if (host.endsWith('facebook.com') && (path === '/watch' || path === '/watch/') && !u.searchParams.get('v')) {
      return false;
    }
    return true;
  } catch {
    return videoCount <= 1;
  }
}

function isLikelyIconOrAvatar(img: HTMLImageElement, url: string): boolean {
  const cls = String(img.className || '').toLowerCase();
  const alt = String(img.alt || '').toLowerCase();
  if (/(?:avatar|profile|icon|emoji|badge|logo|user-head|head-img|comment|sticker)/i.test(cls)) return true;
  if (/(?:avatar|profile picture|头像)/i.test(alt)) return true;
  if (/sns-avatar-qc\.xhscdn\.com|\/avatar\//i.test(url.toLowerCase())) return true;
  return false;
}

export function extractContainerCoverImage(videoEl: HTMLVideoElement | null, pageUrl: string): string | null {
  if (!videoEl?.parentElement) return null;
  let container: HTMLElement | null = videoEl.parentElement;
  let bestUrl = '';
  let bestArea = 0;

  for (let depth = 0; depth < 4 && container; depth++) {
    if (container.querySelectorAll('video').length > 1) break;
    const imgs = Array.from(container.querySelectorAll('img'));
    for (const img of imgs) {
      const rawSrc = img.currentSrc || img.src || img.getAttribute('src') || '';
      const url = normalizeThumbnailUrl(rawSrc, pageUrl);
      if (!url || isLikelyIconOrAvatar(img, url)) continue;
      const w = img.naturalWidth || img.width || 0;
      const h = img.naturalHeight || img.height || 0;
      if ((w > 0 && w < 120) || (h > 0 && h < 80)) continue;
      const area = w > 0 && h > 0 ? w * h : 1;
      if (area > bestArea) {
        bestArea = area;
        bestUrl = url;
      }
    }
    if (bestUrl) break;
    container = container.parentElement;
  }

  return bestUrl || null;
}

export function extractMetaThumbnail(doc: Document, pageUrl: string): string | null {
  const selectors = [
    'meta[property="og:image:secure_url"]',
    'meta[property="og:image"]',
    'meta[name="twitter:image"]',
    'meta[property="twitter:image"]',
    'meta[itemprop="thumbnailUrl"]',
  ];
  for (const sel of selectors) {
    const el = doc.querySelector<HTMLMetaElement>(sel);
    const url = normalizeThumbnailUrl(el?.content || el?.getAttribute('content'), pageUrl);
    if (url) return url;
  }
  return null;
}

export function extractXiaohongshuNoteId(rawUrl: string): string {
  try {
    const u = new URL(rawUrl, 'https://www.xiaohongshu.com');
    const h = u.hostname.toLowerCase();
    if (
      h !== 'xiaohongshu.com' &&
      !h.endsWith('.xiaohongshu.com') &&
      h !== 'rednote.com' &&
      !h.endsWith('.rednote.com')
    ) {
      return '';
    }
    const parts = u.pathname.split('/').filter(Boolean);
    if (parts.length >= 2 && (parts[0] === 'explore' || parts[0] === 'note')) {
      return /^[A-Za-z0-9_-]{16,36}$/.test(parts[1]) ? parts[1] : '';
    }
    if (parts.length >= 3 && parts[0] === 'discovery' && parts[1] === 'item') {
      return /^[A-Za-z0-9_-]{16,36}$/.test(parts[2]) ? parts[2] : '';
    }
  } catch {
    // ignore
  }
  return '';
}

export function extractDomVideoThumbnail(
  videoEl: HTMLVideoElement | null,
  doc: Document,
  pageUrl: string,
  videoCount: number,
): string | null {
  if (videoEl) {
    const poster = normalizeThumbnailUrl(videoEl.poster || videoEl.getAttribute('poster'), pageUrl);
    if (poster) return poster;
    const containerThumb = extractContainerCoverImage(videoEl, pageUrl);
    if (containerThumb) return containerThumb;
  }
  if (isSingleVideoPage(pageUrl, videoCount)) {
    return extractMetaThumbnail(doc, pageUrl);
  }
  return null;
}
