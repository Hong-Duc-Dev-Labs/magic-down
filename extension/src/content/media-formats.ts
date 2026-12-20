import type { MediaFormatOption } from '../background/api-client';

export interface ResolutionOption {
  height: number;
  label: string;
  ext: string;
  fps: number | null;
  filesizeApprox: number | null;
  formatSelector: string;
  needsMerge: boolean;
}

function parseHeight(fmt: MediaFormatOption): number | null {
  if (typeof fmt.height === 'number' && fmt.height > 0) {
    return fmt.height;
  }
  if (fmt.resolution) {
    const match = fmt.resolution.match(/x(\d{3,4})$/i) ?? fmt.resolution.match(/^(\d{3,4})p/i);
    if (match) {
      const parsed = Number(match[1]);
      if (Number.isFinite(parsed) && parsed > 0) return parsed;
    }
  }
  if (fmt.note) {
    const match = fmt.note.match(/(\d{3,4})p/i);
    if (match) {
      const parsed = Number(match[1]);
      if (Number.isFinite(parsed) && parsed > 0) return parsed;
    }
  }
  return null;
}

function formatScore(fmt: MediaFormatOption): number {
  let score = 0;
  const ext = (fmt.ext || '').toLowerCase();
  if (ext === 'mp4') score += 40;
  else if (ext === 'webm') score += 20;
  if (fmt.has_audio) score += 15;
  if (typeof fmt.fps === 'number' && fmt.fps >= 50) score += 10;
  if (typeof fmt.filesize_approx === 'number' && fmt.filesize_approx > 0) score += 5;
  return score;
}

function qualityBadge(height: number): string {
  if (height >= 2160) return `${height}p 4K`;
  if (height >= 1440) return `${height}p 2K`;
  if (height >= 1080) return `${height}p FHD`;
  if (height >= 720) return `${height}p HD`;
  return `${height}p`;
}

/**
 * Groups raw yt-dlp formats by resolution height (descending), picking the best
 * candidate per height and attaching `+bestaudio` when the stream is video-only.
 */
export function groupVideoResolutions(formats: MediaFormatOption[]): ResolutionOption[] {
  const bestByHeight = new Map<number, { fmt: MediaFormatOption; score: number }>();

  for (const fmt of formats) {
    if (fmt.has_video === false) continue;
    const height = parseHeight(fmt);
    if (!height || height < 144) continue;

    const score = formatScore(fmt);
    const existing = bestByHeight.get(height);
    if (!existing || score > existing.score) {
      bestByHeight.set(height, { fmt, score });
    }
  }

  return Array.from(bestByHeight.entries())
    .sort((a, b) => b[0] - a[0])
    .map(([height, { fmt }]) => {
      const needsMerge = fmt.has_audio === false;
      const formatSelector = needsMerge
        ? `${fmt.format_id}+bestaudio/best[height<=${height}]`
        : fmt.format_id;
      const fps = typeof fmt.fps === 'number' && fmt.fps >= 50 ? fmt.fps : null;
      return {
        height,
        label: fps ? `${qualityBadge(height)} ${fps}fps` : qualityBadge(height),
        ext: needsMerge ? 'mp4' : (fmt.ext || 'mp4').toLowerCase(),
        fps,
        filesizeApprox: fmt.filesize_approx ?? null,
        formatSelector,
        needsMerge,
      };
    });
}

export function formatBytes(n?: number | null): string {
  if (!n || n <= 0) return '';
  if (n < 1024) return `${n} B`;
  if (n < 1024 ** 2) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 ** 3) return `${(n / 1024 ** 2).toFixed(1)} MB`;
  return `${(n / 1024 ** 3).toFixed(2)} GB`;
}

export function formatDuration(secs?: number | null): string {
  if (!secs || secs <= 0) return '';
  const total = Math.floor(secs);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (v: number) => String(v).padStart(2, '0');
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

export function sanitizeFilenameStem(raw: string): string {
  const cleaned = raw
    .replace(/[<>:"/\\|?*\u0000-\u001F]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  return (cleaned || 'video').slice(0, 100);
}

export function inferImageExt(url: string): string {
  const clean = url.split('?')[0].toLowerCase();
  if (clean.endsWith('.png')) return 'png';
  if (clean.endsWith('.webp')) return 'webp';
  if (clean.endsWith('.jpeg')) return 'jpg';
  if (clean.endsWith('.jpg')) return 'jpg';
  return 'jpg';
}
