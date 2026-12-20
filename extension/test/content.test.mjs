import assert from 'node:assert/strict';
import { test } from 'node:test';
import { build } from 'esbuild';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

async function bundle(entry, name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-content-'));
  const out = path.join(dir, name);
  await build({
    entryPoints: [path.join(root, entry)],
    outfile: out,
    bundle: true,
    format: 'esm',
    platform: 'node',
    define: { __BROWSER_TARGET__: '"chrome"' },
  });
  return import(`${pathToFileURL(out).href}?${Date.now()}-${Math.random()}`);
}

function observe(overrides = {}) {
  return {
    url: 'https://cdn.example.com/video/movie.mp4',
    kind: 'video',
    mime: 'video/mp4',
    size: null,
    filename: null,
    tabId: 7,
    firstSeen: 1000,
    lastSeen: 1000,
    ...overrides,
  };
}

test('overlay merges observed media, skips renders during a probe, and clears on URL change', async () => {
  const detector = await bundle('src/content/video-detector.ts', 'video-detector.mjs');
  globalThis.window = {
    location: {
      href: 'https://site.example/watch/1',
      hostname: 'site.example',
      origin: 'https://site.example',
    },
    top: null,
    postMessage() {},
  };
  globalThis.document = { title: 'Watch Page' };

  try {
    const overlay = new detector.VideoDetectorOverlay();
    overlay.disabled = true; // scheduleScan exits without touching the DOM
    let renders = 0;
    overlay.renderBody = () => {
      renders += 1;
    };
    overlay.isOpen = true;
    overlay.probing = true;

    overlay.mergeObservedMedia([
      observe(),
      { url: 'javascript:alert(1)', kind: 'video' },
      { url: 'blob:https://site.example/id', kind: 'video' },
    ]);
    assert.equal(overlay.observedMedia.length, 1);
    assert.equal(renders, 0, 'must not rebuild the open panel while probing');

    overlay.mergeObservedMedia([
      observe({
        url: 'https://cdn.example.com/video/movie.mp4#fragment',
        size: 4096,
        filename: 'movie.mp4',
        pageUrl: 'https://embed.example/player?id=1',
        firstSeen: 200,
        lastSeen: 5000,
      }),
      observe({ url: 'https://cdn.example.com/audio/song.m4a', kind: 'audio', lastSeen: 6000 }),
    ]);
    assert.equal(overlay.observedMedia.length, 2);
    assert.equal(overlay.observedMedia[0].url, 'https://cdn.example.com/audio/song.m4a');
    const merged = overlay.observedMedia.find((e) =>
      e.url.startsWith('https://cdn.example.com/video/movie.mp4'),
    );
    assert.equal(merged.size, 4096);
    assert.equal(merged.filename, 'movie.mp4');
    assert.equal(merged.pageUrl, 'https://embed.example/player?id=1');
    assert.equal(merged.firstSeen, 200);
    assert.equal(merged.lastSeen, 5000);
    assert.equal(renders, 0, 'still probing');

    overlay.probing = false;
    overlay.mergeObservedMedia([observe({ url: 'https://cdn.example.com/video/new.mp4', lastSeen: 9000 })]);
    assert.equal(renders, 1, 'renders once the probe is no longer running');

    // Overlay caps the merged list at 50 entries, newest first.
    overlay.mergeObservedMedia(
      Array.from({ length: 60 }, (_, i) =>
        observe({ url: `https://cdn.example.com/video/item-${i}.mp4`, lastSeen: 10000 + i }),
      ),
    );
    assert.equal(overlay.observedMedia.length, 50);
    assert.equal(overlay.observedMedia[0].lastSeen, 10059);

    // SPA URL change drops the previous page's observed media immediately.
    window.location.href = 'https://site.example/other';
    overlay.handleUrlChange();
    assert.deepEqual(overlay.observedMedia, []);
  } finally {
    delete globalThis.window;
    delete globalThis.document;
  }
});

test('observed-only context carries page DRM state and safe labels/referers', async () => {
  const detector = await bundle('src/content/video-detector.ts', 'video-detector-drm.mjs');
  globalThis.window = {
    location: {
      href: 'https://top.example/watch',
      hostname: 'top.example',
      origin: 'https://top.example',
    },
    top: null,
  };
  globalThis.document = { title: 'Streaming Page' };
  try {
    const overlay = new detector.VideoDetectorOverlay();
    overlay.pageDrmDetected = true;
    const ctx = overlay.buildObservedContext();
    assert.equal(ctx.observedOnly, true);
    assert.equal(ctx.drmDetected, true);
    overlay.pageDrmDetected = false;
    assert.equal(overlay.buildObservedContext().drmDetected, false);

    const withPageUrl = detector.observedRequestContext(
      { url: 'https://cdn.example.com/v.mp4?sig=secret', pageUrl: 'https://embed.example/player' },
      'https://top.example/watch',
    );
    assert.equal(withPageUrl.referer, 'https://embed.example/player');
    assert.deepEqual(withPageUrl.headers, {
      Referer: 'https://embed.example/player',
      Origin: 'https://embed.example',
    });
    const fallback = detector.observedRequestContext(
      { url: 'https://cdn.example.com/v.mp4' },
      'https://top.example/watch',
    );
    assert.equal(fallback.referer, 'https://top.example/watch');

    const signed = 'https://cdn.example.com/private/movie.mp4?token=SECRET';
    assert.equal(
      detector.observedSafeLabel(observe({ url: signed, filename: null })),
      'movie.mp4',
    );
    assert.equal(
      detector.observedSafeLabel(observe({ url: signed, filename: 'Nice Name.mp4' })),
      'Nice Name.mp4',
    );
    assert.doesNotMatch(
      detector.observedSafeLabel(observe({ url: 'https://cdn.example.com/private/?token=SECRET' })),
      /SECRET|https?:/,
    );
  } finally {
    delete globalThis.window;
    delete globalThis.document;
  }
});

function fakeEl(tag, attrs = {}, extra = {}) {
  return {
    tagName: tag.toUpperCase(),
    textContent: attrs.textContent ?? '',
    currentSrc: '',
    parentElement: null,
    ...extra,
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
    querySelector(selector) {
      return extra.queryMap?.[selector] ?? null;
    },
  };
}

test('page collector collects DOM media, dedupes, expands query URLs and handles selection', async () => {
  const messages = [];
  globalThis.chrome = {
    runtime: {
      onMessage: { addListener: (fn) => messages.push(fn) },
    },
  };
  const pageUrl = 'https://site.example/page?url=https%3A%2F%2Fcdn.example.com%2Fembedded.zip';
  const anchors = [
    fakeEl('a', { href: '/files/report.pdf', textContent: ' Annual Report ' }),
    fakeEl('a', { href: '#top', textContent: 'top' }),
    fakeEl('a', { href: 'javascript:alert(1)', textContent: 'bad' }),
    fakeEl('a', { href: pageUrl, textContent: 'self' }),
  ];
  const parentVideo = fakeEl('video', { title: 'Source Label' });
  const elements = [
    ...anchors,
    fakeEl('img', { alt: 'Photo', src: '/img/photo.png', 'data-src': '/img/lazy.png' }),
    fakeEl('video', { title: 'Clip', src: '/media/clip.mp4' }),
    fakeEl('source', { src: '/media/stream.m3u8' }, { parentElement: parentVideo }),
    fakeEl('track', { src: '/media/sub.vtt', label: 'English' }),
    fakeEl('meta', { property: 'og:image', content: '/og.jpg' }),
  ];
  globalThis.location = { href: pageUrl };
  globalThis.window = {
    getSelection: () => null,
  };
  globalThis.document = {
    title: '  Test Page  ',
    querySelectorAll(selector) {
      if (selector === 'a[href]') return anchors;
      return elements;
    },
  };

  try {
    await bundle('src/content/page-collector.ts', 'page-collector.mjs');
    assert.equal(messages.length, 1);
    const listener = messages[0];

    let response;
    const keep = listener({ type: 'COLLECT_PAGE_ITEMS', mode: 'all' }, null, (value) => {
      response = value;
    });
    assert.equal(keep, false);
    assert.equal(response.ok, true);
    assert.equal(response.pageTitle, 'Test Page');
    assert.equal(response.pageUrl, pageUrl);
    const byUrl = new Map(response.items.map((item) => [item.url, item]));
    assert.equal(byUrl.get('https://site.example/files/report.pdf').source, 'a');
    assert.equal(byUrl.get('https://site.example/files/report.pdf').name, 'Annual Report');
    assert.equal(byUrl.has(pageUrl), false);
    assert.equal(byUrl.get('https://site.example/img/photo.png').kind, 'image');
    assert.equal(byUrl.get('https://site.example/img/lazy.png').source, 'img-lazy');
    assert.equal(byUrl.get('https://site.example/media/clip.mp4').kind, 'video');
    assert.equal(byUrl.get('https://site.example/media/stream.m3u8').name, 'Source Label');
    assert.equal(byUrl.get('https://site.example/media/sub.vtt').kind, 'file');
    assert.equal(byUrl.get('https://site.example/og.jpg').source, 'meta:og:image');
    assert.equal(byUrl.get('https://cdn.example.com/embedded.zip').source, 'query-embed');
    assert.equal(response.items.some((item) => /^javascript:/i.test(item.url)), false);

    // Selection without a text selection reports empty_selection.
    listener({ type: 'COLLECT_PAGE_ITEMS', mode: 'selection' }, null, (value) => {
      response = value;
    });
    assert.equal(response.reason, 'empty_selection');
    assert.deepEqual(response.items, []);

    // Selection collects intersecting anchors and URLs embedded in selected text.
    const range = { intersectsNode: (node) => node === anchors[0] };
    window.getSelection = () => ({
      rangeCount: 1,
      isCollapsed: false,
      toString: () => 'see https://example.com/from-text.zip',
      getRangeAt: () => range,
    });
    listener({ type: 'COLLECT_PAGE_ITEMS', mode: 'selection' }, null, (value) => {
      response = value;
    });
    const selectedUrls = response.items.map((item) => item.url);
    assert.ok(selectedUrls.includes('https://site.example/files/report.pdf'));
    assert.ok(selectedUrls.includes('https://example.com/from-text.zip'));
    assert.equal(selectedUrls.includes('https://site.example/page?url=https%3A%2F%2Fcdn.example.com%2Fembedded.zip'), false);

    let ignoredResponse = false;
    assert.equal(
      listener({ type: 'OTHER' }, null, () => {
        ignoredResponse = true;
      }),
      false,
    );
    assert.equal(ignoredResponse, false);
  } finally {
    delete globalThis.chrome;
    delete globalThis.location;
    delete globalThis.window;
    delete globalThis.document;
  }
});
