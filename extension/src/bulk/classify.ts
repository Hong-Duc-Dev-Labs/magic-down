export type BulkCategory =
  | 'video'
  | 'audio'
  | 'image'
  | 'document'
  | 'archive'
  | 'program'
  | 'other';

export type BulkKind = 'link' | 'image' | 'video' | 'audio' | 'media' | 'file';

export interface ClassifyHints {
  kind?: BulkKind;
  mime?: string;
  filename?: string;
}

export interface Classification {
  category: BulkCategory;
  extension: string;
  isStream: boolean;
}

const EXTENSION_CATEGORY: Record<string, BulkCategory> = {
  // video
  mp4: 'video', mkv: 'video', webm: 'video', avi: 'video', mov: 'video',
  flv: 'video', wmv: 'video', m4v: 'video', mpg: 'video', mpeg: 'video',
  '3gp': 'video', '3g2': 'video', ogv: 'video', ts: 'video', m2ts: 'video',
  mts: 'video', vob: 'video', rmvb: 'video', asf: 'video',
  m3u8: 'video', mpd: 'video',
  // audio
  mp3: 'audio', flac: 'audio', wav: 'audio', aac: 'audio', ogg: 'audio',
  oga: 'audio', m4a: 'audio', m4b: 'audio', opus: 'audio', wma: 'audio',
  aiff: 'audio', aif: 'audio', mid: 'audio', midi: 'audio', amr: 'audio',
  mka: 'audio',
  // image
  jpg: 'image', jpeg: 'image', png: 'image', gif: 'image', webp: 'image',
  svg: 'image', bmp: 'image', ico: 'image', tif: 'image', tiff: 'image',
  avif: 'image', heic: 'image', heif: 'image', apng: 'image',
  // document
  pdf: 'document', doc: 'document', docx: 'document', xls: 'document',
  xlsx: 'document', ppt: 'document', pptx: 'document', txt: 'document',
  md: 'document', markdown: 'document', rtf: 'document', odt: 'document',
  ods: 'document', odp: 'document', csv: 'document', tsv: 'document',
  epub: 'document', mobi: 'document', azw3: 'document', djvu: 'document',
  vtt: 'document', srt: 'document', ass: 'document', lrc: 'document',
  json: 'document', xml: 'document',
  // archive
  zip: 'archive', rar: 'archive', '7z': 'archive', tar: 'archive',
  gz: 'archive', tgz: 'archive', bz2: 'archive', tbz2: 'archive',
  xz: 'archive', txz: 'archive', zst: 'archive', lz: 'archive',
  lzma: 'archive', iso: 'archive', cab: 'archive', arj: 'archive',
  z: 'archive', zipx: 'archive', jar: 'archive',
  // program
  exe: 'program', msi: 'program', msix: 'program', msixbundle: 'program',
  appx: 'program', dmg: 'program', deb: 'program', rpm: 'program',
  pkg: 'program', apk: 'program', ipa: 'program', bin: 'program',
  appimage: 'program', bat: 'program', cmd: 'program', com: 'program',
  scr: 'program',
};

const STREAM_EXTENSIONS: Record<string, true> = { m3u8: true, mpd: true };

const KIND_CATEGORY: Partial<Record<BulkKind, BulkCategory>> = {
  image: 'image',
  video: 'video',
  audio: 'audio',
};

function extensionFromPath(pathname: string): string {
  const leaf = pathname.split('/').pop() ?? '';
  const dot = leaf.lastIndexOf('.');
  if (dot <= 0 || dot === leaf.length - 1) return '';
  return leaf.slice(dot + 1).toLowerCase();
}

function extensionFromFilename(name: string): string {
  return extensionFromPath(name.replace(/\\/g, '/').split('/').pop() ?? '');
}

/** Lowercase extension of the URL pathname (query and fragment ignored). */
export function extensionOfUrl(url: string): string {
  try {
    const parsed = new URL(url);
    return extensionFromPath(parsed.pathname);
  } catch {
    const withoutQuery = url.split(/[?#]/)[0];
    return extensionFromPath(withoutQuery);
  }
}

/** Best-effort human filename from a URL path, decoded when possible. */
export function filenameFromUrl(url: string): string {
  try {
    const parsed = new URL(url);
    const leaf = parsed.pathname.split('/').filter(Boolean).pop();
    if (!leaf) return parsed.hostname || 'download';
    try {
      return decodeURIComponent(leaf);
    } catch {
      return leaf;
    }
  } catch {
    const leaf = url.split(/[?#]/)[0].split('/').filter(Boolean).pop();
    return leaf || 'download';
  }
}

/** True for HLS/DASH manifests that must be sent as media tasks, not plain HTTP files. */
export function isStreamUrl(url: string): boolean {
  const ext = extensionOfUrl(url);
  if (STREAM_EXTENSIONS[ext]) return true;
  try {
    const parsed = new URL(url);
    const path = parsed.pathname.toLowerCase();
    return path.endsWith('.m3u8') || path.endsWith('.mpd');
  } catch {
    const path = url.split(/[?#]/)[0].toLowerCase();
    return path.endsWith('.m3u8') || path.endsWith('.mpd');
  }
}

function classifyMime(mime: string | undefined): BulkCategory | null {
  const value = (mime ?? '').trim().toLowerCase().split(';')[0];
  if (!value) return null;
  if (value.startsWith('video/')) return 'video';
  if (value.startsWith('audio/')) return 'audio';
  if (value.startsWith('image/')) return 'image';
  if (value === 'application/pdf' || value.startsWith('text/')) return 'document';
  if (
    value.includes('zip') ||
    value.includes('compressed') ||
    value.includes('tar') ||
    value.includes('rar') ||
    value.includes('7z') ||
    value.includes('gzip') ||
    value.includes('bzip')
  ) {
    return 'archive';
  }
  if (
    value === 'application/vnd.microsoft.portable-executable' ||
    value === 'application/x-msdownload' ||
    value === 'application/x-msi' ||
    value === 'application/vnd.android.package-archive' ||
    value === 'application/x-deb' ||
    value === 'application/x-rpm' ||
    value === 'application/x-apple-diskimage'
  ) {
    return 'program';
  }
  if (value === 'application/x-mpegurl' || value === 'application/vnd.apple.mpegurl') return 'video';
  if (value === 'application/dash+xml') return 'video';
  return null;
}

/**
 * Deterministic URL classifier: extension first (plus filename hint), then MIME, then DOM kind hint.
 * Never touches the DOM or network.
 */
export function classifyUrl(url: string, hints: ClassifyHints = {}): Classification {
  const urlExt = extensionOfUrl(url);
  const hintExt = hints.filename ? extensionFromFilename(hints.filename) : '';
  const extension = urlExt || hintExt;
  const isStream = Boolean(STREAM_EXTENSIONS[extension]);

  let category: BulkCategory | undefined = extension ? EXTENSION_CATEGORY[extension] : undefined;
  if (!category) {
    const mimeCategory = classifyMime(hints.mime);
    if (mimeCategory) category = mimeCategory;
  }
  if (!category && hints.kind) {
    category = KIND_CATEGORY[hints.kind];
  }
  return {
    category: category ?? 'other',
    extension,
    isStream,
  };
}

/**
 * Normalizes a raw URL to an absolute http(s) URL without a fragment (query preserved).
 * Returns null for non-http(s) schemes, bare `#fragment` targets, and invalid input.
 */
export function normalizeHttpUrl(raw: string, base?: string): string | null {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.startsWith('#')) return null;
  if (/^(javascript|mailto|tel|data|blob|about|file):/i.test(trimmed)) return null;
  let parsed: URL;
  try {
    parsed = base ? new URL(trimmed, base) : new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
  if (!parsed.hostname) return null;
  parsed.hash = '';
  return parsed.href;
}
