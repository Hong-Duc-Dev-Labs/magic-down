import assert from 'node:assert/strict';
import { test } from 'node:test';
import { build } from 'esbuild';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

async function bundle(entry, name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-bulk-'));
  const out = path.join(dir, name);
  await build({
    entryPoints: [path.join(root, entry)],
    outfile: out,
    bundle: true,
    format: 'esm',
    platform: 'node',
  });
  return import(`${pathToFileURL(out).href}?${Date.now()}-${Math.random()}`);
}

const classify = await bundle('src/bulk/classify.ts', 'classify.mjs');
const collect = await bundle('src/bulk/collect.ts', 'collect.mjs');

test('classifyUrl maps extensions, MIME type and DOM kind hints', () => {
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.mp4').category, 'video');
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.MKV?token=1').category, 'video');
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.mp3').category, 'audio');
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.webp').category, 'image');
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.pdf').category, 'document');
  assert.equal(classify.classifyUrl('https://cdn.example.com/a.zip').category, 'archive');
  assert.equal(classify.classifyUrl('https://cdn.example.com/setup.exe').category, 'program');
  assert.equal(classify.classifyUrl('https://cdn.example.com/page').category, 'other');

  const stream = classify.classifyUrl('https://cdn.example.com/live/index.m3u8?auth=1');
  assert.equal(stream.category, 'video');
  assert.equal(stream.isStream, true);
  assert.equal(classify.isStreamUrl('https://cdn.example.com/manifest.mpd'), true);
  assert.equal(classify.isStreamUrl('https://cdn.example.com/a.mp4'), false);

  // URL without extension: MIME hint classifies, then kind hint.
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/media/123', { mime: 'video/mp4' }).category,
    'video',
  );
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/media/123', { mime: 'application/pdf' }).category,
    'document',
  );
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/media/123', { mime: 'application/zip' }).category,
    'archive',
  );
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/image/123', { kind: 'image' }).category,
    'image',
  );
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/clip', { kind: 'video' }).category,
    'video',
  );
  // Filename hint fills a missing URL extension.
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/download?id=7', { filename: 'report.pdf' }).category,
    'document',
  );
  // Explicit URL extension wins over a contradictory kind hint.
  assert.equal(
    classify.classifyUrl('https://cdn.example.com/a.zip', { kind: 'image' }).category,
    'archive',
  );
});

test('normalizeHttpUrl strips fragments, keeps queries and rejects non-http schemes', () => {
  assert.equal(
    classify.normalizeHttpUrl('https://Example.com/a/b?x=1#frag'),
    'https://example.com/a/b?x=1',
  );
  assert.equal(
    classify.normalizeHttpUrl('/files/report.pdf#page=2', 'https://example.com/docs/'),
    'https://example.com/files/report.pdf',
  );
  assert.equal(classify.normalizeHttpUrl('#section', 'https://example.com/'), null);
  assert.equal(classify.normalizeHttpUrl('javascript:void(0)'), null);
  assert.equal(classify.normalizeHttpUrl('mailto:a@b.example'), null);
  assert.equal(classify.normalizeHttpUrl('data:text/plain,hi'), null);
  assert.equal(classify.normalizeHttpUrl('blob:https://example.com/id'), null);
  assert.equal(classify.normalizeHttpUrl('ftp://example.com/a.zip'), null);
  assert.equal(classify.normalizeHttpUrl('not a url'), null);
  assert.equal(classify.normalizeHttpUrl('   '), null);
});

test('filenameFromUrl decodes path leaf and falls back to host', () => {
  assert.equal(
    classify.filenameFromUrl('https://example.com/files/B%C3%A1o%20c%C3%A1o.pdf?x=1'),
    'Báo cáo.pdf',
  );
  assert.equal(classify.filenameFromUrl('https://example.com/'), 'example.com');
});

test('cleanText collapses whitespace and caps length', () => {
  assert.equal(collect.cleanText('  hello\n\t world  '), 'hello world');
  assert.equal(collect.cleanText(null), '');
  const long = collect.cleanText('x'.repeat(250));
  assert.equal(long.length, 200);
});

test('dedupeItems merges rich metadata and keeps stable order', () => {
  const merged = collect.dedupeItems([
    {
      url: 'https://example.com/a.pdf#one',
      name: 'a.pdf',
      text: '',
      kind: 'link',
      source: 'a',
    },
    {
      url: 'https://example.com/a.pdf#two',
      name: 'Annual report',
      text: 'Annual report',
      kind: 'file',
      thumb: 'https://example.com/thumb.png',
      source: 'a',
      filenameHint: 'annual-report.pdf',
    },
    {
      url: 'javascript:void(0)',
      name: 'bad',
      text: '',
      kind: 'link',
      source: 'a',
    },
    {
      url: 'https://example.com/a.pdf',
      name: 'Annual report',
      text: 'Annual report PDF',
      kind: 'image',
      source: 'img',
      thumb: 'https://example.com/other.png',
    },
  ]);
  assert.equal(merged.length, 1);
  const item = merged[0];
  assert.equal(item.url, 'https://example.com/a.pdf');
  assert.equal(item.kind, 'image');
  assert.equal(item.name, 'Annual report');
  assert.equal(item.text, 'Annual report PDF');
  assert.equal(item.thumb, 'https://example.com/thumb.png');
  assert.equal(item.filenameHint, 'annual-report.pdf');
  assert.equal(item.source, 'a');
});

test('pickBestSrcset picks the largest width/density candidate', () => {
  assert.equal(
    collect.pickBestSrcset(
      'small.jpg 320w, large.jpg 1280w, medium.jpg 640w',
      'https://example.com/page',
    ),
    'https://example.com/large.jpg',
  );
  assert.equal(
    collect.pickBestSrcset('a.jpg 1x, b.jpg 2x', 'https://example.com/'),
    'https://example.com/b.jpg',
  );
  assert.equal(collect.pickBestSrcset('', 'https://example.com/'), null);
  assert.equal(collect.pickBestSrcset('data:image/png;base64,AAA 1x', 'https://example.com/'), null);
});

test('extractQueryEmbeddedUrls decodes inner http(s) URLs and skips invalid ones', () => {
  const found = collect.extractQueryEmbeddedUrls(
    'https://example.com/redirect?url=https%3A%2F%2Fcdn.example.com%2Ffile.zip&file=/local.txt&next=http%3A%2F%2Fexample.org%2Fv.mp4#top',
  );
  assert.deepEqual(found, [
    'https://cdn.example.com/file.zip',
    'http://example.org/v.mp4',
  ]);
  assert.deepEqual(
    collect.extractQueryEmbeddedUrls('https://example.com/?url=https%3A%2F%2Fexample.com%2F'),
    [],
  );
  assert.deepEqual(collect.extractQueryEmbeddedUrls('not a url'), []);
});

test('extractUrlsFromText finds plain URLs without trailing punctuation', () => {
  assert.deepEqual(
    collect.extractUrlsFromText(
      'See https://example.com/a.pdf. Also (https://example.org/b.zip) and https://example.com/a.pdf#x',
    ),
    ['https://example.com/a.pdf', 'https://example.org/b.zip'],
  );
});

test('compileFilter supports text, wildcard and regex with invalid detection', () => {
  const items = [
    { url: 'https://example.com/files/report.pdf', name: 'Annual Report', text: '2026' },
    { url: 'https://cdn.example.com/video/clip.mp4', name: 'Demo clip', text: 'trailer' },
    { url: 'https://cdn.example.com/archive/data.tar.gz', name: 'data', text: 'backup' },
  ];

  const empty = collect.compileFilter('');
  assert.equal(empty.kind, 'all');
  assert.equal(empty.test(items[0]), true);

  const text = collect.compileFilter('annual');
  assert.equal(text.kind, 'text');
  assert.deepEqual(items.filter(text.test).map((i) => i.name), ['Annual Report']);

  const urlText = collect.compileFilter('CDN.example');
  assert.equal(items.filter(urlText.test).length, 2);

  const wildcard = collect.compileFilter('*.pdf');
  assert.equal(wildcard.kind, 'wildcard');
  assert.deepEqual(items.filter(wildcard.test).map((i) => i.name), ['Annual Report']);

  const qmark = collect.compileFilter('cl?p');
  assert.deepEqual(items.filter(qmark.test).map((i) => i.name), ['Demo clip']);

  const regex = collect.compileFilter('/\\.(mp4|tar\\.gz)$/i');
  assert.equal(regex.kind, 'regex');
  assert.equal(regex.test(items[0]), false);
  assert.equal(regex.test(items[1]), true);
  assert.equal(regex.test(items[2]), true);

  const globalRegex = collect.compileFilter('/example/g');
  assert.equal(globalRegex.test(items[0]), true);
  assert.equal(globalRegex.test(items[0]), true);

  const invalid = collect.compileFilter('/[unterminated/');
  assert.equal(invalid.kind, 'invalid');
  assert.ok(invalid.error);
  assert.equal(invalid.test(items[0]), false);

  const invalidFlags = collect.compileFilter('/abc/zz');
  assert.equal(invalidFlags.kind, 'invalid');

  const unterminated = collect.compileFilter('/abc');
  assert.equal(unterminated.kind, 'invalid');
});

test('matchesChip partitions links, media and documents', () => {
  const link = {
    url: 'https://example.com/page.html',
    name: 'Page',
    text: '',
    kind: 'link',
    source: 'a',
  };
  const image = {
    url: 'https://cdn.example.com/pic',
    name: 'pic',
    text: '',
    kind: 'image',
    source: 'img',
  };
  const pdf = {
    url: 'https://example.com/doc.pdf',
    name: 'doc.pdf',
    text: '',
    kind: 'link',
    source: 'a',
  };
  const stream = {
    url: 'https://cdn.example.com/live.m3u8',
    name: 'live',
    text: '',
    kind: 'link',
    source: 'a',
  };

  assert.equal(collect.matchesChip(link, 'link'), true);
  assert.equal(collect.matchesChip(pdf, 'link'), true);
  assert.equal(collect.matchesChip(image, 'link'), false);
  assert.equal(collect.matchesChip(image, 'media'), true);
  assert.equal(collect.matchesChip(image, 'image'), true);
  assert.equal(collect.matchesChip(stream, 'video'), true);
  assert.equal(collect.matchesChip(pdf, 'document'), true);
  assert.equal(collect.matchesChip(pdf, 'link'), true);
  assert.equal(collect.matchesChip(link, 'other'), true);
  assert.equal(collect.matchesChip(link, 'all'), true);
});

test('filterItems combines chip and compiled filter', () => {
  const items = [
    { url: 'https://example.com/a.pdf', name: 'a.pdf', text: '', kind: 'link', source: 'a' },
    { url: 'https://example.com/b.mp4', name: 'b.mp4', text: '', kind: 'link', source: 'a' },
  ];
  const filtered = collect.filterItems(items, collect.compileFilter('*.pdf'), 'document');
  assert.deepEqual(filtered.map((item) => item.name), ['a.pdf']);
  assert.equal(collect.MAX_BULK_ITEMS, 500);
  assert.equal(collect.MAX_COLLECT_ITEMS, 3000);
});

test('bulk result summary separates ok, awaiting confirmation and failures', async () => {
  const results = await bundle('src/bulk/results.ts', 'results.mjs');
  assert.equal(results.isAwaitingConfirmationAck({ queued: true, pending_add_id: null }), false);
  assert.equal(results.isAwaitingConfirmationAck({ queued: true }), false);
  assert.equal(results.isAwaitingConfirmationAck({ queued: false, pending_add_id: null }), true);
  assert.equal(results.isAwaitingConfirmationAck({ queued: true, pending_add_id: 'pend-1' }), true);
  assert.equal(results.isAwaitingConfirmationAck(null), false);

  const summary = results.summarizeBulkResults([
    { url: 'https://example.com/a', ok: true },
    { url: 'https://example.com/b', ok: false, status: 'awaiting_confirmation' },
    { url: 'https://example.com/c', ok: false, code: 'add_failed' },
    { ok: true },
    null,
  ]);
  assert.equal(summary.okCount, 1);
  assert.deepEqual(summary.awaiting.map((r) => r.url), ['https://example.com/b']);
  assert.deepEqual(summary.failures.map((r) => r.url), ['https://example.com/c']);
});

test('background BULK_DOWNLOAD submits http and stream tasks without capture prompt', async () => {
  const messageListeners = [];
  const fetchCalls = [];
  const cookieQueries = [];
  globalThis.chrome = {
    storage: {
      local: {
        async get() {
          return {
            port: 41920,
            token: 'a'.repeat(64),
            interceptionEnabled: true,
            minSizeBytes: 1024,
            videoOverlayEnabled: true,
            disabledVideoHosts: [],
            excludedDomains: [],
            excludedExtensions: ['tmp'],
            bypassKeyEnabled: true,
          };
        },
        async set() {},
      },
      onChanged: { addListener() {} },
    },
    runtime: {
      id: 'test',
      onMessage: { addListener: (fn) => messageListeners.push(fn) },
      lastError: undefined,
      getURL: (p) => `chrome-extension://test/${p}`,
      sendNativeMessage(_host, _msg, cb) {
        chrome.runtime.lastError = { message: 'no native host' };
        cb?.(undefined);
        chrome.runtime.lastError = undefined;
      },
    },
    cookies: {
      async getAllCookieStores() {
        return [{ id: '0' }];
      },
      async getAll(query) {
        cookieQueries.push(query.url);
        return [{ name: 'sid', value: 'abc' }];
      },
    },
    tabs: {
      get(_id, cb) {
        cb({ id: 7, incognito: false });
      },
      query() {},
      create() {},
      sendMessage() {},
    },
    commands: { onCommand: { addListener() {} } },
    i18n: { getMessage: (key) => key },
  };
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    fetchCalls.push({ url: String(url), body: JSON.parse(String(init?.body ?? '{}')) });
    return new Response(
      JSON.stringify({ type: 'add_download_ack', download_id: 'd1', queued: true }),
      { status: 200, headers: { 'content-type': 'application/json' } },
    );
  };
  try {
    const bg = await bundle('src/background/bulk.ts', 'bg-bulk.mjs');
    bg.registerBulkFeatures();
    assert.equal(messageListeners.length, 1);
    const response = await new Promise((resolve) => {
      const keepOpen = messageListeners[0](
        {
          type: 'BULK_DOWNLOAD',
          tabId: 7,
          referrer: 'https://example.com/page?x=1',
          items: [
            { url: 'https://cdn.example.com/a.zip', filenameHint: 'a.zip' },
            { url: 'https://cdn.example.com/live.m3u8', filenameHint: 'not-used' },
            { url: 'javascript:alert(1)' },
          ],
        },
        { id: 'test', url: 'chrome-extension://test/bulk/index.html' },
        resolve,
      );
      assert.equal(keepOpen, true);
    });

    assert.equal(response.ok, true);
    assert.equal(response.results.length, 2);
    assert.deepEqual(response.results.map((r) => r.ok), [true, true]);
    assert.equal(response.skipped, 1);
    assert.equal(fetchCalls.length, 2);
    // Cookies are queried with each item's real URL path, not just the origin root.
    assert.deepEqual(cookieQueries.sort(), [
      'https://cdn.example.com/a.zip',
      'https://cdn.example.com/live.m3u8',
    ]);

    const byUrl = new Map(fetchCalls.map((call) => [call.body.url, call.body]));
    const httpPayload = byUrl.get('https://cdn.example.com/a.zip');
    assert.equal(httpPayload.confirm_in_ui, false);
    assert.equal(httpPayload.bulk_confirmed, true);
    assert.equal(httpPayload.start_immediately, true);
    assert.equal(httpPayload.capture, undefined);
    assert.equal(httpPayload.filename_hint, 'a.zip');
    assert.equal(httpPayload.cookies, 'sid=abc');
    assert.equal(httpPayload.referrer, 'https://example.com/page?x=1');
    assert.deepEqual(httpPayload.task_kind, { kind: 'http' });

    const streamPayload = byUrl.get('https://cdn.example.com/live.m3u8');
    assert.equal(streamPayload.confirm_in_ui, false);
    assert.equal(streamPayload.bulk_confirmed, true);
    assert.deepEqual(streamPayload.task_kind, {
      kind: 'media',
      format_id: null,
      audio_format: null,
      audio_bitrate: null,
    });

    // Only extension pages may drive bulk collection/submission.
    for (const message of [
      { type: 'COLLECT_PAGE_ITEMS', tabId: 7, mode: 'all' },
      { type: 'BULK_DOWNLOAD', tabId: 7, items: [{ url: 'https://cdn.example.com/a.zip' }] },
    ]) {
      for (const sender of [
        {},
        { id: 'test', url: 'https://evil.example/page' },
        { id: 'test', tab: { id: 7 }, url: 'chrome-extension://test/bulk/index.html' },
        { id: 'other-extension', url: 'chrome-extension://other/bulk/index.html' },
      ]) {
        const denied = await new Promise((resolve) => {
          const keepOpen = messageListeners[0](message, sender, resolve);
          assert.equal(keepOpen, false);
        });
        assert.equal(denied.ok, false, `denied ${message.type} from ${JSON.stringify(sender)}`);
        assert.equal(denied.code, 'forbidden');
      }
    }
    assert.equal(fetchCalls.length, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('background BULK_DOWNLOAD re-pairs per item when concurrent submissions fail offline', async () => {
  const messageListeners = [];
  const failures = [];
  const oldToken = 'a'.repeat(64);
  const newToken = 'b'.repeat(64);
  globalThis.chrome = {
    storage: {
      local: {
        async get() {
          return {
            port: 41920,
            token: oldToken,
            interceptionEnabled: true,
            minSizeBytes: 1024,
            videoOverlayEnabled: true,
            disabledVideoHosts: [],
            excludedDomains: [],
            excludedExtensions: ['tmp'],
            bypassKeyEnabled: true,
          };
        },
        async set() {},
      },
      onChanged: { addListener() {} },
    },
    runtime: {
      id: 'test',
      onMessage: { addListener: (fn) => messageListeners.push(fn) },
      lastError: undefined,
      getURL: (p) => `chrome-extension://test/${p}`,
      sendNativeMessage(_host, msg, cb) {
        if (msg?.command?.command === 'get_bridge_info') {
          chrome.runtime.lastError = undefined;
          cb?.({ id: msg.id, result: { type: 'bridge_info', port: 41921, token: newToken } });
          return;
        }
        chrome.runtime.lastError = { message: 'no native host' };
        cb?.(undefined);
        chrome.runtime.lastError = undefined;
      },
    },
    cookies: {
      async getAllCookieStores() {
        return [{ id: '0' }];
      },
      async getAll() {
        return [{ name: 'sid', value: 'abc' }];
      },
    },
    tabs: {
      get(_id, cb) {
        cb({ id: 7, incognito: false });
      },
      query() {},
      create() {},
      sendMessage() {},
    },
    commands: { onCommand: { addListener() {} } },
    i18n: { getMessage: (key) => key },
  };
  const originalFetch = globalThis.fetch;
  // Hold both old-token /downloads requests until both have failed, reproducing two
  // concurrent workers that see the daemon offline before pairing completes.
  let waiters = [];
  globalThis.fetch = async (url, init) => {
    const target = String(url);
    if (target.endsWith('/downloads')) {
      const auth = init?.headers?.Authorization;
      if (auth !== `Bearer ${newToken}`) {
        failures.push(auth);
        await new Promise((_resolve, reject) => {
          waiters.push(reject);
          if (waiters.length === 2) {
            const pending = waiters;
            waiters = [];
            for (const rejectPending of pending) rejectPending(new TypeError('offline'));
          }
        });
      }
      return new Response(
        JSON.stringify({ type: 'add_download_ack', download_id: 'd1', queued: true }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      );
    }
    throw new TypeError(`unexpected fetch ${target}`);
  };
  try {
    const bg = await bundle('src/background/bulk.ts', 'bg-bulk-repair.mjs');
    bg.registerBulkFeatures();
    const response = await new Promise((resolve) => {
      const keepOpen = messageListeners[0](
        {
          type: 'BULK_DOWNLOAD',
          tabId: 7,
          referrer: 'https://example.com/page',
          items: [
            { url: 'https://cdn.example.com/a.zip' },
            { url: 'https://cdn.example.com/b.zip' },
          ],
        },
        { id: 'test', url: 'chrome-extension://test/bulk/index.html' },
        resolve,
      );
      assert.equal(keepOpen, true);
    });
    assert.equal(response.ok, true);
    assert.deepEqual(response.results.map((r) => r.ok), [true, true]);
    assert.equal(failures.length, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('background BULK_DOWNLOAD reports legacy pending_add / queued:false acknowledgements as awaiting', async () => {
  const messageListeners = [];
  globalThis.chrome = {
    storage: {
      local: {
        async get() {
          return {
            port: 41920,
            token: 'a'.repeat(64),
            interceptionEnabled: true,
            minSizeBytes: 1024,
            videoOverlayEnabled: true,
            disabledVideoHosts: [],
            excludedDomains: [],
            excludedExtensions: ['tmp'],
            bypassKeyEnabled: true,
          };
        },
        async set() {},
      },
      onChanged: { addListener() {} },
    },
    runtime: {
      id: 'test',
      onMessage: { addListener: (fn) => messageListeners.push(fn) },
      lastError: undefined,
      getURL: (p) => `chrome-extension://test/${p}`,
      sendNativeMessage(_host, _msg, cb) {
        chrome.runtime.lastError = { message: 'no native host' };
        cb?.(undefined);
        chrome.runtime.lastError = undefined;
      },
    },
    cookies: {
      async getAllCookieStores() {
        return [{ id: '0' }];
      },
      async getAll() {
        return [];
      },
    },
    tabs: {
      get(_id, cb) {
        cb({ id: 7, incognito: false });
      },
      query() {},
      create() {},
      sendMessage() {},
    },
    commands: { onCommand: { addListener() {} } },
    i18n: { getMessage: (key) => key },
  };
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (_url, init) => {
    const body = JSON.parse(String(init?.body ?? '{}'));
    const ack = body.url.includes('pending')
      ? { type: 'add_download_ack', download_id: null, queued: false, pending_add_id: 'pend-1' }
      : { type: 'add_download_ack', download_id: null, queued: false, pending_add_id: null };
    return new Response(JSON.stringify(ack), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    });
  };
  try {
    const bg = await bundle('src/background/bulk.ts', 'bg-bulk-legacy-pending.mjs');
    bg.registerBulkFeatures();
    const response = await new Promise((resolve) => {
      const keepOpen = messageListeners[0](
        {
          type: 'BULK_DOWNLOAD',
          tabId: 7,
          referrer: 'https://example.com/page',
          items: [
            { url: 'https://cdn.example.com/pending.zip' },
            { url: 'https://cdn.example.com/not-queued.zip' },
          ],
        },
        { id: 'test', url: 'chrome-extension://test/bulk/index.html' },
        resolve,
      );
      assert.equal(keepOpen, true);
    });
    assert.equal(response.ok, true);
    assert.deepEqual(
      response.results.map((result) => [result.ok, result.status, result.code]),
      [
        [false, 'awaiting_confirmation', 'awaiting_confirmation'],
        [false, 'awaiting_confirmation', 'awaiting_confirmation'],
      ],
    );
  } finally {
    globalThis.fetch = originalFetch;
  }
});
