import { BulkCategory, BulkKind, classifyUrl, filenameFromUrl, normalizeHttpUrl } from './classify';

export type { BulkCategory, BulkKind };

export interface BulkItem {
  url: string;
  name: string;
  text: string;
  kind: BulkKind;
  thumb?: string;
  source: string;
  filenameHint?: string;
}

export const MAX_COLLECT_ITEMS = 3000;
export const MAX_BULK_ITEMS = 500;
export const MAX_TEXT_LEN = 200;

const KIND_RANK: Record<BulkKind, number> = {
  link: 0,
  file: 1,
  media: 2,
  image: 3,
  audio: 4,
  video: 5,
};

export function cleanText(value: string | null | undefined, maxLen = MAX_TEXT_LEN): string {
  if (!value) return '';
  const collapsed = value.replace(/\s+/g, ' ').trim();
  if (collapsed.length <= maxLen) return collapsed;
  return collapsed.slice(0, maxLen);
}

function nameScore(name: string, url: string): number {
  const value = name.trim();
  if (!value) return 0;
  if (value === filenameFromUrl(url)) return 1;
  return 2;
}

/** Merges two entries for the same normalized URL, keeping the richer metadata. */
export function mergeBulkItem(existing: BulkItem, incoming: BulkItem): BulkItem {
  const url = existing.url;
  const kind =
    KIND_RANK[incoming.kind] > KIND_RANK[existing.kind] ? incoming.kind : existing.kind;
  const name =
    nameScore(incoming.name, url) > nameScore(existing.name, url)
      ? incoming.name
      : existing.name || incoming.name;
  const text =
    incoming.text.length > existing.text.length ? incoming.text : existing.text;
  return {
    url,
    name: cleanText(name),
    text: cleanText(text),
    kind,
    thumb: existing.thumb || incoming.thumb,
    source: existing.source || incoming.source,
    ...(existing.filenameHint || incoming.filenameHint
      ? { filenameHint: existing.filenameHint || incoming.filenameHint }
      : {}),
  };
}

export function dedupeItems(items: BulkItem[]): BulkItem[] {
  const byUrl = new Map<string, BulkItem>();
  for (const item of items) {
    if (!item || typeof item.url !== 'string') continue;
    const url = normalizeHttpUrl(item.url);
    if (!url) continue;
    const normalized: BulkItem = url === item.url ? item : { ...item, url };
    const existing = byUrl.get(url);
    byUrl.set(url, existing ? mergeBulkItem(existing, normalized) : { ...normalized });
  }
  return Array.from(byUrl.values());
}

function trimUrlPunctuation(raw: string): string {
  let value = raw.trim();
  while (/[.,;:!?]$/.test(value)) value = value.slice(0, -1);
  while (value.endsWith(')') && !value.includes('(')) value = value.slice(0, -1);
  while (value.endsWith(']') && !value.includes('[')) value = value.slice(0, -1);
  return value;
}

/** Extracts absolute http(s) URLs embedded in query parameter values (e.g. `?url=https%3A...`). */
export function extractQueryEmbeddedUrls(url: string): string[] {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return [];
  }
  const self = normalizeHttpUrl(url);
  let selfBase = self;
  if (self) {
    try {
      const parsedSelf = new URL(self);
      parsedSelf.search = '';
      selfBase = parsedSelf.href;
    } catch {
      selfBase = self;
    }
  }
  const seen = new Set<string>();
  const out: string[] = [];
  const values: string[] = [];
  parsed.searchParams.forEach((value) => values.push(value));
  for (const rawValue of values) {
    let candidate = rawValue.trim();
    if (!candidate) continue;
    const match = candidate.match(/https?:\/\/[^\s"'<>]+/i);
    if (match) {
      candidate = match[0];
    } else {
      try {
        const decoded = decodeURIComponent(candidate);
        const decodedMatch = decoded.match(/https?:\/\/[^\s"'<>]+/i);
        if (!decodedMatch) continue;
        candidate = decodedMatch[0];
      } catch {
        continue;
      }
    }
    const normalized = normalizeHttpUrl(trimUrlPunctuation(candidate));
    if (!normalized || normalized === self || normalized === selfBase || seen.has(normalized)) continue;
    seen.add(normalized);
    out.push(normalized);
  }
  return out;
}

/** Extracts absolute http(s) URLs from selected/plain text. */
export function extractUrlsFromText(text: string): string[] {
  if (!text) return [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const match of text.matchAll(/https?:\/\/[^\s<>"']+/gi)) {
    const normalized = normalizeHttpUrl(trimUrlPunctuation(match[0]));
    if (!normalized || seen.has(normalized)) continue;
    seen.add(normalized);
    out.push(normalized);
  }
  return out;
}

/** Picks the largest/best candidate from a srcset attribute. */
export function pickBestSrcset(srcset: string | null | undefined, base?: string): string | null {
  if (!srcset) return null;
  let bestUrl: string | null = null;
  let bestScore = -1;
  let i = 0;
  const length = srcset.length;
  while (i < length) {
    while (i < length && /[\s,]/.test(srcset[i])) i += 1;
    if (i >= length) break;
    const start = i;
    const isData = srcset.slice(i, i + 5).toLowerCase() === 'data:';
    while (i < length && !/\s/.test(srcset[i]) && (isData || srcset[i] !== ',')) i += 1;
    const rawUrl = srcset.slice(start, i);
    const descriptorStart = i;
    while (i < length && srcset[i] !== ',') i += 1;
    const descriptor = srcset.slice(descriptorStart, i).trim().toLowerCase();
    i += 1;
    if (!rawUrl || isData) continue;
    let score = 0;
    const widthMatch = descriptor.match(/^(\d+(?:\.\d+)?)w$/);
    const densityMatch = descriptor.match(/^(\d+(?:\.\d+)?)x$/);
    if (widthMatch) score = Number(widthMatch[1]);
    else if (densityMatch) score = Number(densityMatch[1]) * 1_000_000;
    const normalized = normalizeHttpUrl(rawUrl, base);
    if (!normalized) continue;
    if (score > bestScore) {
      bestScore = score;
      bestUrl = normalized;
    }
  }
  return bestUrl;
}

export type BulkChip =
  | 'all'
  | 'link'
  | 'media'
  | 'image'
  | 'video'
  | 'audio'
  | 'document'
  | 'archive'
  | 'other';

export function matchesChip(item: BulkItem, chip: BulkChip): boolean {
  if (chip === 'all') return true;
  if (chip === 'link') return item.kind === 'link' || item.kind === 'file';
  const classification = classifyUrl(item.url, {
    kind: item.kind,
    filename: item.filenameHint,
  });
  const category = classification.category;
  if (chip === 'media') {
    return (
      item.kind === 'image' ||
      item.kind === 'video' ||
      item.kind === 'audio' ||
      item.kind === 'media' ||
      category === 'image' ||
      category === 'video' ||
      category === 'audio'
    );
  }
  if (chip === 'image') return category === 'image';
  if (chip === 'video') return category === 'video';
  if (chip === 'audio') return category === 'audio';
  if (chip === 'document') return category === 'document';
  if (chip === 'archive') return category === 'archive';
  return category === 'other' || category === 'program';
}

export type FilterFields = Pick<BulkItem, 'url' | 'name' | 'text'>;

export interface CompiledFilter {
  kind: 'all' | 'text' | 'wildcard' | 'regex' | 'invalid';
  pattern: string;
  error?: string;
  test: (item: FilterFields) => boolean;
}

function haystack(item: FilterFields): string {
  return `${item.url}\n${item.name}\n${item.text}`;
}

function matchesRegex(regex: RegExp, item: FilterFields): boolean {
  for (const field of [item.url, item.name, item.text]) {
    regex.lastIndex = 0;
    if (regex.test(field)) return true;
  }
  return false;
}

function invalidFilter(pattern: string, error: string): CompiledFilter {
  return { kind: 'invalid', pattern, error, test: () => false };
}

/**
 * Compiles the search box into a matcher:
 * - plain text: case-insensitive substring across URL/name/text
 * - `*` / `?` wildcards: case-insensitive, unanchored regex
 * - `/regex/flags`: JavaScript regex (stateful flags reset per item)
 */
export function compileFilter(raw: string): CompiledFilter {
  const query = (raw ?? '').trim();
  if (!query) {
    return { kind: 'all', pattern: '', test: () => true };
  }
  if (query.startsWith('/')) {
    const last = query.lastIndexOf('/');
    if (last <= 0) return invalidFilter(query, 'Unterminated regular expression');
    const pattern = query.slice(1, last);
    const flags = query.slice(last + 1);
    if (/\s/.test(flags)) return invalidFilter(query, 'Invalid regular expression flags');
    let regex: RegExp;
    try {
      regex = new RegExp(pattern, flags);
    } catch (err) {
      return invalidFilter(query, err instanceof Error ? err.message : 'Invalid regular expression');
    }
    return {
      kind: 'regex',
      pattern: query,
      test: (item) => matchesRegex(regex, item),
    };
  }
  if (/[*?]/.test(query)) {
    const escaped = query
      .replace(/[.+^${}()|[\]\\]/g, '\\$&')
      .replace(/\*/g, '.*')
      .replace(/\?/g, '.');
    let regex: RegExp;
    try {
      regex = new RegExp(escaped, 'i');
    } catch (err) {
      return invalidFilter(query, err instanceof Error ? err.message : 'Invalid wildcard');
    }
    return {
      kind: 'wildcard',
      pattern: query,
      test: (item) => matchesRegex(regex, item),
    };
  }
  const needle = query.toLowerCase();
  return {
    kind: 'text',
    pattern: query,
    test: (item) => haystack(item).toLowerCase().includes(needle),
  };
}

export function filterItems(
  items: BulkItem[],
  filter: CompiledFilter,
  chip: BulkChip = 'all',
): BulkItem[] {
  return items.filter((item) => matchesChip(item, chip) && filter.test(item));
}
