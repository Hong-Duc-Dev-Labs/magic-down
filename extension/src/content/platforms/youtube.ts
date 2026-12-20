// YouTube detection, anchor rect fix, and non-letterboxed thumbnail selection.

export interface SimpleRect {
  top: number;
  right: number;
  bottom: number;
  left: number;
  width: number;
  height: number;
}

export interface YtThumbCandidate {
  url: string;
  width: number;
  height: number;
}

export function isYouTubeHost(hostname: string): boolean {
  const h = hostname.toLowerCase().trim();
  return (
    h === 'youtube.com' ||
    h.endsWith('.youtube.com') ||
    h === 'youtube-nocookie.com' ||
    h.endsWith('.youtube-nocookie.com') ||
    h === 'youtu.be'
  );
}

export function extractYouTubeVideoId(rawUrl: string): string {
  try {
    const u = new URL(rawUrl);
    const host = u.hostname.toLowerCase();
    if (host === 'youtu.be') {
      const seg = u.pathname.split('/').filter(Boolean)[0] || '';
      return /^[A-Za-z0-9_-]{6,20}$/.test(seg) ? seg : '';
    }
    if (!isYouTubeHost(host)) return '';
    const v = u.searchParams.get('v');
    if (v && /^[A-Za-z0-9_-]{6,20}$/.test(v)) return v;
    const parts = u.pathname.split('/').filter(Boolean);
    if (
      parts.length >= 2 &&
      (parts[0] === 'shorts' || parts[0] === 'embed' || parts[0] === 'live' || parts[0] === 'v')
    ) {
      return /^[A-Za-z0-9_-]{6,20}$/.test(parts[1]) ? parts[1] : '';
    }
  } catch {
    // ignore
  }
  return '';
}

export function canonicalYouTubeUrl(rawUrl: string, fallbackVideoId = ''): string {
  const id = extractYouTubeVideoId(rawUrl) || fallbackVideoId.trim();
  if (!id || !/^[A-Za-z0-9_-]{6,20}$/.test(id)) return '';
  try {
    const u = new URL(rawUrl);
    const first = u.pathname.split('/').filter(Boolean)[0];
    if (first === 'shorts') return `https://www.youtube.com/shorts/${id}`;
  } catch {
    // ignore
  }
  return `https://www.youtube.com/watch?v=${id}`;
}

function isLetterboxedYouTubeThumb(url: string, width: number, height: number): boolean {
  const lower = url.toLowerCase();
  if (/\/(?:maxresdefault|hq720|mqdefault)\.(?:jpg|webp)(?:$|\?)/i.test(lower)) return false;
  if (/\/(?:hqdefault|sddefault|default)\.(?:jpg|webp)(?:$|\?)/i.test(lower)) return true;
  if (width > 0 && height > 0) {
    const ratio = width / height;
    return ratio > 1.25 && ratio < 1.45;
  }
  return false;
}

export function pickBestYouTubeThumbnail(
  thumbnails: YtThumbCandidate[] | undefined,
  videoId: string,
): string | null {
  const valid = (thumbnails || [])
    .filter((t) => t && typeof t.url === 'string' && /^https?:\/\//i.test(t.url))
    .map((t) => ({
      url: t.url.trim(),
      area: (t.width || 0) * (t.height || 0),
      letterboxed: isLetterboxedYouTubeThumb(t.url, t.width || 0, t.height || 0),
    }));

  if (valid.length > 0) {
    valid.sort((a, b) => {
      if (b.area !== a.area) return b.area - a.area;
      if (a.letterboxed !== b.letterboxed) return a.letterboxed ? 1 : -1;
      return 0;
    });
    return valid[0].url;
  }

  if (videoId && /^[A-Za-z0-9_-]{6,20}$/.test(videoId)) {
    return `https://i.ytimg.com/vi/${videoId}/maxresdefault.jpg`;
  }
  return null;
}

/**
 * YouTube shifts <video> to negative top when paused/pre-play while #movie_player
 * stays in place. Prefer the player container rect whenever <video> is shifted.
 */
export function resolveYouTubeAnchorRect(
  videoRect: SimpleRect | null,
  containerRect: SimpleRect | null,
  viewportW: number,
  viewportH: number,
): SimpleRect | null {
  const visibleArea = (r: SimpleRect | null): number => {
    if (!r || !Number.isFinite(r.width) || !Number.isFinite(r.height)) return 0;
    const x = Math.max(0, Math.min(r.right, viewportW) - Math.max(r.left, 0));
    const y = Math.max(0, Math.min(r.bottom, viewportH) - Math.max(r.top, 0));
    return x * y;
  };

  const validContainer =
    containerRect &&
    containerRect.width >= 160 &&
    containerRect.height >= 90 &&
    visibleArea(containerRect) > 0;

  if (!validContainer) return videoRect;

  if (
    !videoRect ||
    videoRect.width < 160 ||
    videoRect.height < 90 ||
    videoRect.top < containerRect.top - 8 ||
    visibleArea(videoRect) < visibleArea(containerRect) * 0.75
  ) {
    return containerRect;
  }
  return videoRect;
}
