import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'esbuild';

const extensionRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-interceptor-'));
const bundlePath = path.join(tmpDir, 'interceptor.mjs');

function makeItem(overrides = {}) {
  return {
    id: 42,
    url: 'https://example.com/archive.zip',
    finalUrl: 'https://example.com/archive.zip',
    filename: 'archive.zip',
    mime: 'application/zip',
    totalBytes: 5 * 1024 * 1024,
    canResume: true,
    incognito: false,
    referrer: 'https://example.com/',
    ...overrides,
  };
}

function installChromeMock({ fetchImpl, storage = {} }) {
  const calls = {
    paused: [],
    resumed: [],
    cancelled: [],
    erased: [],
    determiningListeners: [],
    notifications: [],
  };

  globalThis.chrome = {
    storage: {
      local: {
        async get() {
          return {
            port: 41920,
            token: 'a'.repeat(64),
            interceptionEnabled: true,
            minSizeBytes: 1024 * 1024,
            excludedDomains: [],
            excludedExtensions: ['tmp', 'part', 'crdownload'],
            bypassKeyEnabled: true,
            ...storage,
          };
        },
        async set() {},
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
    downloads: {
      onDeterminingFilename: {
        addListener(fn) {
          calls.determiningListeners.push(fn);
        },
      },
      onCreated: { addListener() {} },
      async pause(id) {
        calls.paused.push(id);
      },
      async resume(id) {
        calls.resumed.push(id);
      },
      async cancel(id) {
        calls.cancelled.push(id);
      },
      async erase(q) {
        calls.erased.push(q.id);
      },
    },
    runtime: {
      onInstalled: { addListener() {} },
      sendNativeMessage(_host, _msg, cb) {
        cb?.(undefined);
      },
      getURL: (p) => `chrome-extension://test/${p}`,
      lastError: null,
    },
    contextMenus: {
      removeAll() {},
      create() {},
      onClicked: { addListener() {} },
    },
    tabs: {
      async sendMessage() {},
    },
    notifications: {
      create(_id, options) {
        calls.notifications.push(options);
      },
    },
    i18n: {
      getMessage: (k, substitutions) =>
        substitutions && substitutions.length ? `${k}:${substitutions.join('|')}` : k,
    },
  };

  globalThis.fetch = fetchImpl;
  return calls;
}

try {
  await build({
    entryPoints: [path.join(extensionRoot, 'src', 'background', 'interceptor.ts')],
    bundle: true,
    format: 'esm',
    platform: 'node',
    define: {
      __BROWSER_TARGET__: JSON.stringify('chrome'),
    },
    outfile: bundlePath,
  });
  const mod = await import(pathToFileURL(bundlePath).href);

  test('onDeterminingFilename returns true so Chrome waits before opening Save As', async () => {
    const calls = installChromeMock({
      fetchImpl: async () =>
        new Response(
          JSON.stringify({
            type: 'add_download_ack',
            download_id: null,
            queued: false,
            pending_add_id: 'pend-1',
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
    });

    mod.registerInterceptors();
    assert.equal(calls.determiningListeners.length, 1);

    let suggested = 0;
    const ret = calls.determiningListeners[0](makeItem({ id: 101 }), () => {
      suggested += 1;
    });
    assert.equal(ret, true);
    assert.equal(suggested, 0);
    // Let the fire-and-forget handoff finish before the next test swaps the mock.
    await new Promise((r) => setTimeout(r, 20));
    assert.deepEqual(calls.cancelled, [101]);
    assert.equal(suggested, 1);
  });

  test('handed-off download cancels Chrome before settling suggest (no Windows Save As)', async () => {
    const order = [];
    const calls = installChromeMock({
      fetchImpl: async () =>
        new Response(
          JSON.stringify({
            type: 'add_download_ack',
            download_id: null,
            queued: false,
            pending_add_id: 'pend-2',
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
    });
    const origCancel = globalThis.chrome.downloads.cancel;
    globalThis.chrome.downloads.cancel = async (id) => {
      order.push('cancel');
      return origCancel(id);
    };

    await mod.handleIntercept(makeItem({ id: 102 }), () => {
      order.push('suggest');
    });

    assert.deepEqual(order, ['cancel', 'suggest']);
    assert.deepEqual(calls.paused, [102]);
    assert.deepEqual(calls.cancelled, [102]);
    assert.deepEqual(calls.erased, [102]);
    assert.deepEqual(calls.resumed, []);
  });

  test('non-intercepted download immediately releases Chrome via suggest', async () => {
    const calls = installChromeMock({
      fetchImpl: async () => {
        throw new Error('should not contact daemon');
      },
    });

    let suggested = 0;
    await mod.handleIntercept(makeItem({ id: 103, totalBytes: 128 }), () => {
      suggested += 1;
    });

    assert.equal(suggested, 1);
    assert.deepEqual(calls.paused, []);
    assert.deepEqual(calls.cancelled, []);
  });

  test('offline daemon fails open: calls suggest and resumes Chrome download', async () => {
    const calls = installChromeMock({
      fetchImpl: async () => {
        throw new Error('ECONNREFUSED');
      },
    });

    let suggested = 0;
    await mod.handleIntercept(makeItem({ id: 104 }), () => {
      suggested += 1;
    });

    assert.equal(suggested, 1);
    assert.deepEqual(calls.paused, [104]);
    assert.deepEqual(calls.resumed, [104]);
    assert.deepEqual(calls.cancelled, []);
  });

  test('late daemon accept after the 300ms fail-open timeout is aborted', async () => {
    let fetchSignal = null;
    const calls = installChromeMock({
      fetchImpl: (url, init) => {
        if (!String(url).endsWith('/downloads')) {
          return Promise.reject(new Error('no background pairing in this test'));
        }
        fetchSignal = init.signal;
        return new Promise((resolve) => {
          // Simulate a slow daemon/mock that ignores abort and resolves after the budget.
          setTimeout(
            () =>
              resolve(
                new Response(
                  JSON.stringify({
                    type: 'add_download_ack',
                    download_id: null,
                    queued: false,
                    pending_add_id: 'pend-late',
                  }),
                  { status: 200, headers: { 'Content-Type': 'application/json' } },
                ),
              ),
            420,
          );
        });
      },
    });

    let suggested = 0;
    await mod.handleIntercept(makeItem({ id: 105 }), () => {
      suggested += 1;
    });

    assert.equal(fetchSignal?.aborted, true);
    assert.equal(suggested, 1);
    assert.deepEqual(calls.paused, [105]);
    assert.deepEqual(calls.resumed, [105]);
    assert.deepEqual(calls.cancelled, []);
    assert.deepEqual(calls.erased, []);

    // The 300 ms budget expiry is reported as a timeout, not as "Magic Down is not running".
    assert.equal(calls.notifications.length, 1);
    const message = String(calls.notifications[0].message ?? '');
    assert.match(message, /daemonErrorTimeout/);
    assert.doesNotMatch(message, /notifReasonOffline|Magic Down is not running/);
  });

  test('genuine transport failure still reports offline/not-running', async () => {
    const calls = installChromeMock({
      fetchImpl: async () => {
        throw new Error('ECONNREFUSED');
      },
    });

    let suggested = 0;
    await mod.handleIntercept(makeItem({ id: 106 }), () => {
      suggested += 1;
    });

    assert.equal(suggested, 1);
    assert.deepEqual(calls.paused, [106]);
    assert.deepEqual(calls.resumed, [106]);
    assert.equal(calls.notifications.length, 1);
    assert.match(String(calls.notifications[0].message ?? ''), /notifReasonOffline/);
  });
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
