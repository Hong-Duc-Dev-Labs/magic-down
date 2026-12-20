import { BulkKind, filenameFromUrl, normalizeHttpUrl } from '../bulk/classify';
import {
  BulkItem,
  MAX_COLLECT_ITEMS,
  cleanText,
  extractQueryEmbeddedUrls,
  extractUrlsFromText,
  mergeBulkItem,
  pickBestSrcset,
} from '../bulk/collect';

interface CollectResponse {
  ok: true;
  items: BulkItem[];
  truncated: boolean;
  pageTitle: string;
  pageUrl: string;
  reason?: 'empty_selection' | 'no_links';
}

interface AddFields {
  name?: string;
  text?: string;
  kind: BulkKind;
  thumb?: string;
  source: string;
  filenameHint?: string;
}

const LAZY_IMAGE_ATTRS = ['data-src', 'data-original', 'data-lazy-src', 'data-url'];

function collectPage(mode: 'all' | 'selection'): CollectResponse {
  const pageUrl = normalizeHttpUrl(location.href) ?? location.href;
  const pageTitle = cleanText(document.title);
  const byUrl = new Map<string, BulkItem>();
  let truncated = false;

  const addItem = (
    rawUrl: string | null | undefined,
    base: string | undefined,
    fields: AddFields,
    options?: { skipPage?: boolean },
  ): void => {
    if (!rawUrl) return;
    const url = normalizeHttpUrl(rawUrl, base);
    if (!url) return;
    if (options?.skipPage && url === pageUrl) return;
    const text = cleanText(fields.text);
    const name = cleanText(fields.name);
    const filenameHint = fields.filenameHint ? cleanText(fields.filenameHint) : undefined;
    const item: BulkItem = {
      url,
      name: name || filenameFromUrl(url),
      text: text || name,
      kind: fields.kind,
      thumb: fields.kind === 'image' ? fields.thumb || url : fields.thumb,
      source: fields.source,
      ...(filenameHint ? { filenameHint } : {}),
    };
    const existing = byUrl.get(url);
    if (existing) {
      byUrl.set(url, mergeBulkItem(existing, item));
      return;
    }
    if (byUrl.size >= MAX_COLLECT_ITEMS) {
      truncated = true;
      return;
    }
    byUrl.set(url, item);
  };

  const addAnchor = (anchor: HTMLAnchorElement): void => {
    const rawHref = anchor.getAttribute('href');
    if (!rawHref) return;
    const trimmed = rawHref.trim();
    if (!trimmed || trimmed.startsWith('#')) return;
    if (/^(javascript|mailto|tel|data|blob):/i.test(trimmed)) return;
    const download = anchor.getAttribute('download');
    const text = cleanText(anchor.textContent);
    const title = cleanText(anchor.getAttribute('title'));
    const aria = cleanText(anchor.getAttribute('aria-label'));
    const filenameHint = download ? cleanText(download) : undefined;
    addItem(
      trimmed,
      location.href,
      {
        name: filenameHint || text || title || aria,
        text: text || title || aria,
        kind: filenameHint ? 'file' : 'link',
        source: 'a',
        filenameHint,
      },
      { skipPage: true },
    );
  };

  if (mode === 'selection') {
    const selection = window.getSelection();
    const selectionText = selection?.toString() ?? '';
    if (!selection || selection.rangeCount === 0 || selection.isCollapsed || !selectionText.trim()) {
      return {
        ok: true,
        items: [],
        truncated: false,
        pageTitle,
        pageUrl,
        reason: 'empty_selection',
      };
    }
    const ranges: Range[] = [];
    for (let i = 0; i < selection.rangeCount; i += 1) {
      ranges.push(selection.getRangeAt(i));
    }
    for (const anchor of Array.from(document.querySelectorAll<HTMLAnchorElement>('a[href]'))) {
      if (byUrl.size >= MAX_COLLECT_ITEMS) {
        truncated = true;
        break;
      }
      const intersects = ranges.some((range) => {
        try {
          return range.intersectsNode(anchor);
        } catch {
          return false;
        }
      });
      if (!intersects) continue;
      addAnchor(anchor);
    }
    for (const url of extractUrlsFromText(selectionText)) {
      addItem(url, location.href, {
        kind: 'link',
        source: 'selection-text',
        text: cleanText(selectionText),
      });
    }
    if (byUrl.size === 0) {
      return { ok: true, items: [], truncated, pageTitle, pageUrl, reason: 'no_links' };
    }
    return { ok: true, items: Array.from(byUrl.values()), truncated, pageTitle, pageUrl };
  }

  const elements = document.querySelectorAll<HTMLElement>(
    'a[href], img, video, audio, source, track, meta[property], meta[name]',
  );

  for (const el of Array.from(elements)) {
    if (byUrl.size >= MAX_COLLECT_ITEMS) {
      truncated = true;
      break;
    }
    const tag = el.tagName.toLowerCase();
    if (tag === 'a') {
      addAnchor(el as HTMLAnchorElement);
      continue;
    }
    if (tag === 'img') {
      const img = el as HTMLImageElement;
      const alt = cleanText(img.getAttribute('alt'));
      const title = cleanText(img.getAttribute('title'));
      const name = alt || title;
      const candidates: Array<[string, string]> = [];
      const current = img.currentSrc || img.getAttribute('src') || '';
      if (current) candidates.push([current, 'img']);
      for (const attr of LAZY_IMAGE_ATTRS) {
        const value = img.getAttribute(attr);
        if (value) candidates.push([value, 'img-lazy']);
      }
      const srcset = pickBestSrcset(img.getAttribute('srcset'), location.href);
      if (srcset) candidates.push([srcset, 'img-srcset']);
      const lazySrcset = pickBestSrcset(img.getAttribute('data-srcset'), location.href);
      if (lazySrcset) candidates.push([lazySrcset, 'img-lazy-srcset']);
      for (const [url, source] of candidates) {
        addItem(url, location.href, { name, text: name, kind: 'image', source });
      }
      continue;
    }
    if (tag === 'video' || tag === 'audio') {
      const media = el as HTMLMediaElement;
      const label = cleanText(media.getAttribute('title') || media.getAttribute('aria-label'));
      const src = media.getAttribute('src') || media.currentSrc || '';
      if (src) {
        addItem(src, location.href, {
          name: label,
          text: label,
          kind: tag === 'video' ? 'video' : 'audio',
          source: tag,
        });
      }
      continue;
    }
    if (tag === 'source') {
      const sourceEl = el as HTMLSourceElement;
      const parentTag = sourceEl.parentElement?.tagName.toLowerCase() ?? '';
      const kind: BulkKind =
        parentTag === 'video' ? 'video' : parentTag === 'audio' ? 'audio' : parentTag === 'picture' ? 'image' : 'media';
      const label = cleanText(
        sourceEl.getAttribute('title') ||
          sourceEl.parentElement?.getAttribute('title') ||
          (parentTag === 'picture'
            ? sourceEl.parentElement?.querySelector('img')?.getAttribute('alt')
            : '') ||
          '',
      );
      const src = sourceEl.getAttribute('src');
      if (src) {
        addItem(src, location.href, {
          name: label,
          text: label,
          kind,
          source: `source:${parentTag || 'media'}`,
        });
      }
      const srcset = pickBestSrcset(sourceEl.getAttribute('srcset'), location.href);
      if (srcset) {
        addItem(srcset, location.href, {
          name: label,
          text: label,
          kind,
          source: `source-srcset:${parentTag || 'media'}`,
        });
      }
      continue;
    }
    if (tag === 'track') {
      const track = el as HTMLTrackElement;
      const src = track.getAttribute('src');
      if (!src) continue;
      const label = cleanText(track.getAttribute('label') || track.getAttribute('srclang'));
      addItem(src, location.href, {
        name: label,
        text: label,
        kind: 'file',
        source: 'track',
      });
      continue;
    }
    if (tag === 'meta') {
      const key = (el.getAttribute('property') || el.getAttribute('name') || '').toLowerCase();
      const content = el.getAttribute('content');
      if (!content) continue;
      if (
        key === 'og:image' ||
        key === 'og:image:url' ||
        key === 'og:image:secure_url' ||
        key === 'twitter:image' ||
        key === 'twitter:image:src'
      ) {
        addItem(content, location.href, {
          name: cleanText(el.getAttribute('alt')),
          text: pageTitle,
          kind: 'image',
          source: `meta:${key}`,
        });
      } else if (
        key === 'og:video' ||
        key === 'og:video:url' ||
        key === 'og:video:secure_url' ||
        key === 'twitter:player:stream'
      ) {
        addItem(content, location.href, {
          name: '',
          text: pageTitle,
          kind: 'video',
          source: `meta:${key}`,
        });
      }
    }
  }

  // URLs embedded in query parameters of the page or collected links (?url=, ?file=, ...).
  const embeddedSources = [pageUrl, ...Array.from(byUrl.values()).map((item) => item.url)];
  for (const sourceUrl of embeddedSources) {
    for (const inner of extractQueryEmbeddedUrls(sourceUrl)) {
      addItem(inner, undefined, {
        kind: 'link',
        source: 'query-embed',
        text: '',
      });
    }
  }

  return { ok: true, items: Array.from(byUrl.values()), truncated, pageTitle, pageUrl };
}

chrome.runtime.onMessage.addListener((msg: unknown, _sender, sendResponse) => {
  const request = msg as { type?: string; mode?: string } | null;
  if (!request || request.type !== 'COLLECT_PAGE_ITEMS') return false;
  try {
    sendResponse(collectPage(request.mode === 'selection' ? 'selection' : 'all'));
  } catch {
    sendResponse({ ok: false, code: 'collector_error' });
  }
  return false;
});
