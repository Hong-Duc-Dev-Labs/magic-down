import assert from 'node:assert/strict';
import { test } from 'node:test';
import { build } from 'esbuild';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-media-observer-'));
const out = path.join(dir, 'media-observer.mjs');

const media = await (async () => {
  await build({
    entryPoints: [path.join(root, 'src/background/media-observer.ts')],
    outfile: out,
    bundle: true,
    format: 'esm',
    platform: 'node',
    define: { __BROWSER_TARGET__: '"chrome"' },
  });
  return import(`${pathToFileURL(out).href}?${Date.now()}`);
})();

function header(value, name = 'content-type') {
  return [{ name, value }];
}

function classify(overrides = {}) {
  return media.classifyMediaResponse({
    url: 'https://cdn.example.com/video/master.m3u8',
    statusCode: 200,
    type: 'media',
    responseHeaders: header('application/vnd.apple.mpegurl'),
    ...overrides,
  });
}

test('classifies HLS, DASH, video and audio by MIME or URL extension', () => {
  assert.equal(classify().kind, 'hls');

  assert.equal(
    classify({
      url: 'https://cdn.example.com/stream?id=1',
      responseHeaders: header('application/x-mpegURL; charset=utf-8'),
    }).kind,
    'hls',
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/manifest',
      responseHeaders: header('application/dash+xml'),
    }).kind,
    'dash',
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/video/movie.mp4',
      responseHeaders: header('video/mp4'),
    }).kind,
    'video',
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/movie.webm',
      responseHeaders: [],
    }).kind,
    'video',
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/song.flac',
      responseHeaders: header('application/octet-stream'),
    }).kind,
    'audio',
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/audio',
      responseHeaders: header('audio/mpeg'),
    }).kind,
    'audio',
  );

  // Octet-stream is only accepted when the URL carries a known media extension.
  assert.equal(
    classify({
      url: 'https://cdn.example.com/download?id=9',
      responseHeaders: header('application/octet-stream'),
    }),
    null,
  );

  assert.equal(
    classify({
      url: 'https://cdn.example.com/list.mpd',
      responseHeaders: header('application/octet-stream'),
    }).kind,
    'dash',
  );
});

test('rejects segment noise and non-media response/resource types', () => {
  for (const url of [
    'https://cdn.example.com/seg/00001.ts',
    'https://cdn.example.com/seg/chunk.m4s',
    'https://cdn.example.com/seg/chunk.m4f',
    'https://cdn.example.com/seg/chunk.cmfv',
    'https://cdn.example.com/seg/chunk.cmfa',
    'https://cdn.example.com/seg/enc.key',
    'https://cdn.example.com/seg/123456',
  ]) {
    assert.equal(
      classify({ url, responseHeaders: header('video/mp4') }),
      null,
      `expected segment rejected: ${url}`,
    );
  }

  assert.equal(
    classify({
      url: 'https://cdn.example.com/segment',
      responseHeaders: header('video/mp2t'),
    }),
    null,
  );

  for (const mime of [
    'text/css',
    'application/javascript',
    'image/png',
    'text/html',
    'font/woff2',
  ]) {
    assert.equal(
      classify({
        url: 'https://cdn.example.com/media.mp4',
        responseHeaders: header(mime),
      }),
      null,
      `expected mime rejected: ${mime}`,
    );
  }

  for (const type of ['script', 'stylesheet', 'image', 'font', 'main_frame']) {
    assert.equal(
      classify({ type }),
      null,
      `expected resource type rejected: ${type}`,
    );
  }
  for (const type of ['media', 'xmlhttprequest', 'other', 'object']) {
    assert.notEqual(classify({ type }), null, `expected resource type accepted: ${type}`);
  }

  assert.equal(classify({ url: 'ftp://example.com/video.mp4' }), null);
  assert.equal(classify({ url: 'blob:https://example.com/abc' }), null);
});

test('status filtering accepts 2xx (including 206) and rejects 3xx/4xx/5xx', () => {
  assert.notEqual(classify({ statusCode: 200 }), null);
  assert.notEqual(classify({ statusCode: 206 }), null);
  assert.notEqual(classify({ statusCode: 201 }), null);
  for (const statusCode of [101, 302, 304, 400, 403, 404, 500, 503]) {
    assert.equal(classify({ statusCode }), null, `expected status rejected: ${statusCode}`);
  }
});

test('extracts content-length, content-disposition filename and page URL', () => {
  const res = classify({
    url: 'https://cdn.example.com/video.mp4',
    type: 'media',
    documentUrl: 'https://site.example.com/watch/42',
    responseHeaders: [
      { name: 'Content-Type', value: 'video/mp4' },
      { name: 'Content-Length', value: '10485760' },
      { name: 'Content-Disposition', value: "attachment; filename*=UTF-8''My%20Movie%20%C6%B0.mp4" },
    ],
  });
  assert.equal(res.kind, 'video');
  assert.equal(res.mime, 'video/mp4');
  assert.equal(res.size, 10485760);
  assert.equal(res.filename, 'My Movie ư.mp4');
  assert.equal(res.pageUrl, 'https://site.example.com/watch/42');

  assert.equal(
    media.parseContentDispositionFilename('attachment; filename="Clip; Part 1.mp4"'),
    'Clip; Part 1.mp4',
  );
  assert.equal(
    media.parseContentDispositionFilename('inline; filename=..\\..\\evil\\song.mp3'),
    'song.mp3',
  );
  assert.equal(media.parseContentDispositionFilename('attachment'), null);
  assert.equal(media.parseContentLength('12345'), 12345);
  assert.equal(media.parseContentLength('-1'), null);
  assert.equal(media.parseContentLength('abc'), null);
  assert.equal(media.parseContentLength(undefined), null);

  const fromObject = media.classifyMediaResponse({
    url: 'https://cdn.example.com/stream.m3u8',
    statusCode: 200,
    type: 'xmlhttprequest',
    responseHeaders: { 'Content-Type': 'application/vnd.apple.mpegurl', 'Content-Length': '512' },
  });
  assert.equal(fromObject.kind, 'hls');
  assert.equal(fromObject.size, 512);
});

test('206 partial responses report the Content-Range total size', () => {
  const res = classify({
    url: 'https://cdn.example.com/video/movie.mp4',
    statusCode: 206,
    type: 'media',
    responseHeaders: [
      { name: 'Content-Type', value: 'video/mp4' },
      { name: 'Content-Length', value: '1024' },
      { name: 'Content-Range', value: 'bytes 5000-6023/900000000' },
    ],
  });
  assert.equal(res.size, 900000000);
  assert.equal(media.parseContentRangeTotal('bytes 0-1/123'), 123);
  assert.equal(media.parseContentRangeTotal('bytes 0-1/*'), null);
  assert.equal(media.parseContentRangeTotal('items 0-1/123'), null);
  assert.equal(media.parseContentRangeTotal(undefined), null);

  // A 200 carrying Content-Range still uses Content-Length.
  const full = classify({
    url: 'https://cdn.example.com/video/movie.mp4',
    statusCode: 200,
    type: 'media',
    responseHeaders: [
      { name: 'Content-Type', value: 'video/mp4' },
      { name: 'Content-Length', value: '2048' },
      { name: 'Content-Range', value: 'bytes 0-2047/900000000' },
    ],
  });
  assert.equal(full.size, 2048);
});

test('store dedupes by URL, refreshes lastSeen and fills missing fields', () => {
  const store = media.createMediaObserverStore();
  const first = store.recordMediaResponse(
    {
      url: 'https://cdn.example.com/a.mp4',
      kind: 'video',
      mime: '',
      size: null,
      filename: null,
      tabId: 7,
    },
    1000,
  );
  assert.equal(first.lastSeen, 1000);
  assert.equal(store.getObservedMedia(7, 2000).length, 1);

  const updated = store.recordMediaResponse(
    {
      url: 'https://cdn.example.com/a.mp4',
      kind: 'video',
      mime: 'video/mp4',
      size: 2048,
      filename: 'a.mp4',
      tabId: 7,
      pageUrl: 'https://site.example.com/',
    },
    5000,
  );
  assert.equal(updated.lastSeen, 5000);
  assert.equal(updated.firstSeen, 1000);
  assert.equal(updated.mime, 'video/mp4');
  assert.equal(updated.size, 2048);
  assert.equal(updated.filename, 'a.mp4');
  assert.equal(updated.pageUrl, 'https://site.example.com/');

  const list = store.getObservedMedia(7, 6000);
  assert.equal(list.length, 1);
  assert.equal(list[0].firstSeen, 1000);
  assert.equal(list[0].lastSeen, 5000);

  // Different tabs stay isolated.
  store.recordMediaResponse(
    {
      url: 'https://cdn.example.com/b.m3u8',
      kind: 'hls',
      mime: 'application/vnd.apple.mpegurl',
      size: null,
      filename: null,
      tabId: 8,
    },
    5000,
  );
  assert.equal(store.getObservedMedia(7, 6000).length, 1);
  assert.equal(store.getObservedMedia(8, 6000).length, 1);
});

test('store keeps entries for the lifetime of the page, not a 2-minute TTL', () => {
  const store = media.createMediaObserverStore();
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/live/master.m3u8', kind: 'hls', mime: 'application/vnd.apple.mpegurl', size: null, filename: null, tabId: 1 },
    0,
  );
  // A VOD manifest fetched once stays available hours later while the tab is open.
  const later = 6 * 60 * 60 * 1000;
  assert.deepEqual(store.getObservedMedia(1).map((e) => e.url), [
    'https://cdn.example.com/live/master.m3u8',
  ]);
  assert.equal(store.getObservedMedia(1, later).length, 1);
  store.clearTab(1);
  assert.deepEqual(store.getObservedMedia(1, later), []);
});

test('store evicts the oldest non-manifest entry at capacity', () => {
  const store = media.createMediaObserverStore({ maxEntries: 2 });
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/1.mp4', kind: 'video', mime: '', size: null, filename: null, tabId: 1 },
    0,
  );
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/2.mp4', kind: 'video', mime: '', size: null, filename: null, tabId: 1 },
    1000,
  );
  // Touch entry 1 so entry 2 becomes the oldest lastSeen.
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/1.mp4', kind: 'video', mime: '', size: null, filename: null, tabId: 1 },
    2000,
  );
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/3.mp4', kind: 'video', mime: '', size: null, filename: null, tabId: 1 },
    3000,
  );
  const urls = store.getObservedMedia(1).map((e) => e.url);
  assert.deepEqual(urls, ['https://cdn.example.com/1.mp4', 'https://cdn.example.com/3.mp4']);
});

test('manifest entries are never evicted by segments and suppress later segment responses', () => {
  const store = media.createMediaObserverStore({ maxEntries: 3 });
  const manifest = 'https://cdn.example.com/hls/master.m3u8';
  store.recordMediaResponse(
    { url: manifest, kind: 'hls', mime: 'application/vnd.apple.mpegurl', size: 900, filename: null, tabId: 9 },
    0,
  );
  for (let i = 1; i <= 60; i += 1) {
    const entry = store.recordMediaResponse(
      {
        url: `https://cdn.example.com/hls/seg-${i}.mp4`,
        kind: 'video',
        mime: 'video/mp4',
        size: 1000,
        filename: null,
        tabId: 9,
      },
      i * 1000,
    );
    assert.equal(entry, null, `segment ${i} should be suppressed once a manifest is known`);
  }
  const afterSegments = store.getObservedMedia(9).map((e) => e.url);
  assert.deepEqual(afterSegments, [manifest]);

  // A real standalone video is still recorded alongside the manifest.
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/files/movie.mp4', kind: 'video', mime: 'video/mp4', size: 5000, filename: null, tabId: 9 },
    100000,
  );
  store.recordMediaResponse(
    { url: 'https://cdn.example.com/files/song.aac', kind: 'audio', mime: 'audio/aac', size: 4000, filename: null, tabId: 9 },
    100001,
  );
  let urls = store.getObservedMedia(9).map((e) => e.url);
  assert.ok(urls.includes(manifest));
  assert.ok(urls.includes('https://cdn.example.com/files/movie.mp4'));
  assert.ok(urls.includes('https://cdn.example.com/files/song.aac'));

  // Capacity pressure from non-manifest entries never evicts the manifest.
  for (let i = 0; i < 10; i += 1) {
    store.recordMediaResponse(
      { url: `https://cdn.example.com/files/clip-${i}.mp4`, kind: 'video', mime: 'video/mp4', size: 5000, filename: null, tabId: 9 },
      100010 + i,
    );
  }
  urls = store.getObservedMedia(9).map((e) => e.url);
  assert.ok(urls.includes(manifest));
  assert.equal(urls.length, 3);

  // Segments recorded before the manifest exist are dropped when the manifest arrives.
  const early = media.createMediaObserverStore();
  early.recordMediaResponse(
    { url: 'https://cdn.example.com/stream/seg_00012.aac', kind: 'audio', mime: 'audio/aac', size: null, filename: null, tabId: 3 },
    1,
  );
  early.recordMediaResponse(
    { url: manifest, kind: 'hls', mime: 'application/vnd.apple.mpegurl', size: null, filename: null, tabId: 3 },
    2,
  );
  assert.deepEqual(early.getObservedMedia(3).map((e) => e.url), [manifest]);
});

test('store clears a tab without touching other tabs', () => {
  const store = media.createMediaObserverStore();
  for (const tabId of [1, 2]) {
    store.recordMediaResponse(
      {
        url: `https://cdn.example.com/tab-${tabId}.mp4`,
        kind: 'video',
        mime: 'video/mp4',
        size: null,
        filename: null,
        tabId,
      },
      100,
    );
  }
  store.clearTab(1);
  assert.deepEqual(store.getObservedMedia(1, 200), []);
  assert.equal(store.getObservedMedia(2, 200).length, 1);
});

test('default store wrappers share state and validate inputs', () => {
  const tabId = 987654;
  assert.equal(
    media.recordMediaResponse(
      { url: 'https://cdn.example.com/default.mp4', kind: 'video', mime: '', size: null, filename: null, tabId },
      100,
    ).url,
    'https://cdn.example.com/default.mp4',
  );
  assert.equal(media.getObservedMedia(tabId, 200).length, 1);
  assert.equal(media.recordMediaResponse({ url: '', kind: 'video', mime: '', size: null, filename: null, tabId }), null);
  assert.equal(media.recordMediaResponse({ url: 'https://cdn.example.com/x.mp4', kind: 'video', mime: '', size: null, filename: null, tabId: -1 }), null);
  media.clearTab(tabId);
  assert.deepEqual(media.getObservedMedia(tabId, 200), []);
});

test('registerMediaObserver clears observed media on main-frame navigation, URL change and tab removal', () => {
  const headersListeners = [];
  const committedListeners = [];
  const updatedListeners = [];
  const removedListeners = [];
  globalThis.chrome = {
    webRequest: {
      onHeadersReceived: {
        addListener: (fn) => headersListeners.push(fn),
      },
    },
    tabs: {
      sendMessage() {},
      onRemoved: { addListener: (fn) => removedListeners.push(fn) },
      onUpdated: { addListener: (fn) => updatedListeners.push(fn) },
    },
    webNavigation: {
      onCommitted: { addListener: (fn) => committedListeners.push(fn) },
    },
    runtime: { lastError: undefined },
  };

  try {
    media.registerMediaObserver();
    assert.equal(headersListeners.length, 1);
    assert.equal(committedListeners.length, 1);
    assert.equal(updatedListeners.length, 1);
    assert.equal(removedListeners.length, 1);

    const tabId = 424242;
    const response = () =>
      headersListeners[0]({
        url: 'https://cdn.example.com/live/master.m3u8',
        tabId,
        statusCode: 200,
        type: 'media',
        responseHeaders: [{ name: 'content-type', value: 'application/vnd.apple.mpegurl' }],
      });

    response();
    assert.equal(media.getObservedMedia(tabId).length, 1);
    // Subframe commit must not clear the tab's entries.
    committedListeners[0]({ tabId, frameId: 1 });
    assert.equal(media.getObservedMedia(tabId).length, 1);
    // Main-frame navigation clears.
    committedListeners[0]({ tabId, frameId: 0 });
    assert.equal(media.getObservedMedia(tabId).length, 0);

    response();
    assert.equal(media.getObservedMedia(tabId).length, 1);
    updatedListeners[0](tabId, { url: 'https://other.example/page' });
    assert.equal(media.getObservedMedia(tabId).length, 0);

    response();
    assert.equal(media.getObservedMedia(tabId).length, 1);
    removedListeners[0](tabId);
    assert.equal(media.getObservedMedia(tabId).length, 0);
  } finally {
    delete globalThis.chrome;
  }
});

process.on('exit', () => {
  fs.rmSync(dir, { recursive: true, force: true });
});
