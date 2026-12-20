import assert from 'node:assert/strict';
import { test } from 'node:test';
import { build } from 'esbuild';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

async function bundle(entry, name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-fixes-'));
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

function loadLocale(locale) {
  return JSON.parse(
    fs.readFileSync(path.join(root, 'src', '_locales', locale, 'messages.json'), 'utf8'),
  );
}

function makeTranslate(messages) {
  return (key, substitutions = []) => {
    const entry = messages[key];
    if (!entry) return '';
    let out = entry.message;
    for (const [name, placeholder] of Object.entries(entry.placeholders ?? {})) {
      const index = Number(String(placeholder.content).replace('$', '')) - 1;
      out = out.replaceAll(`$${name}$`, substitutions[index] ?? '');
    }
    return out;
  };
}

function walkSourceFiles(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walkSourceFiles(full, out);
    else if (/\.(ts|html)$/.test(entry.name)) out.push(full);
  }
  return out;
}

test('popup syncCards keeps snapshot order and recovers after cards are cleared', async () => {
  const { syncCards } = await bundle('src/popup/sync-cards.ts', 'sync-cards.mjs');
  const cards = new Map();
  const mounted = [];
  const hooks = {
    create: (item) => ({ id: item.id, value: item.value }),
    update: (card, item) => {
      card.value = item.value;
    },
    mount: (card) => {
      const existing = mounted.indexOf(card);
      if (existing >= 0) mounted.splice(existing, 1);
      mounted.push(card);
    },
    unmount: (card) => {
      const index = mounted.indexOf(card);
      if (index >= 0) mounted.splice(index, 1);
    },
  };

  syncCards(cards, [{ id: 'a', value: 1 }, { id: 'b', value: 1 }], 12, hooks);
  assert.deepEqual(mounted.map((c) => c.id), ['a', 'b']);

  // New download inserted first: mounted order follows the snapshot order.
  syncCards(cards, [{ id: 'c', value: 1 }, { id: 'a', value: 2 }], 12, hooks);
  assert.deepEqual(mounted.map((c) => c.id), ['c', 'a']);
  assert.equal(cards.get('a').value, 2);
  assert.equal(cards.has('b'), false);

  // Offline/empty branches clear both the DOM list and cardsById; reconnect recreates cards.
  cards.clear();
  mounted.length = 0;
  syncCards(cards, [{ id: 'a', value: 3 }, { id: 'd', value: 1 }], 12, hooks);
  assert.deepEqual(mounted.map((c) => c.id), ['a', 'd']);
  assert.equal(cards.get('a').value, 3);
});

test('state broadcaster gates on UI presence and flushes the final state', async () => {
  const { StateBroadcaster } = await bundle('src/background/state-broadcast.ts', 'broadcast.mjs');
  let now = 0;
  let nextTimer = 1;
  const timers = new Map();
  const clock = {
    now: () => now,
    setTimeout: (fn, ms) => {
      const id = nextTimer++;
      timers.set(id, { at: now + ms, fn });
      return id;
    },
    clearTimeout: (id) => {
      timers.delete(id);
    },
  };
  const advance = (ms) => {
    now += ms;
    for (const [id, timer] of Array.from(timers)) {
      if (timer.at <= now) {
        timers.delete(id);
        timer.fn();
      }
    }
  };

  let state = { value: 1 };
  const sent = [];
  const broadcaster = new StateBroadcaster(
    () => state,
    (s) => sent.push(s.value),
    500,
    clock,
  );

  broadcaster.request();
  assert.deepEqual(sent, []);

  broadcaster.setUiConnected(true);
  assert.deepEqual(sent, [1]);

  advance(100);
  state = { value: 2 };
  broadcaster.request();
  assert.deepEqual(sent, [1]);
  state = { value: 3 };
  broadcaster.request();
  assert.deepEqual(sent, [1]);
  advance(400);
  assert.deepEqual(sent, [1, 3]);

  state = { value: 4 };
  broadcaster.request(true);
  assert.deepEqual(sent, [1, 3, 4]);

  broadcaster.setUiConnected(false);
  state = { value: 5 };
  broadcaster.request();
  broadcaster.request(true);
  assert.deepEqual(sent, [1, 3, 4]);

  broadcaster.setUiConnected(true);
  assert.deepEqual(sent, [1, 3, 4, 5]);
});

test('theme resolution follows stored/app setting with a surface fallback', async () => {
  const { resolveTheme, isThemeSetting } = await bundle('src/theme.ts', 'theme.mjs');
  assert.equal(isThemeSetting('system'), true);
  assert.equal(isThemeSetting('sepia'), false);
  assert.equal(resolveTheme('light', false, 'system'), 'light');
  assert.equal(resolveTheme('dark', true, 'system'), 'dark');
  assert.equal(resolveTheme('system', true, 'dark'), 'light');
  assert.equal(resolveTheme('system', false, 'dark'), 'dark');
  assert.equal(resolveTheme(undefined, true, 'system'), 'light');
  assert.equal(resolveTheme(undefined, true, 'dark'), 'dark');
});

test('hidden video styles are filtered out', async () => {
  const { isHiddenVideoStyle } = await bundle('src/content/video-visibility.ts', 'visibility.mjs');
  assert.equal(isHiddenVideoStyle({ display: 'none', visibility: 'visible', opacity: '1' }), true);
  assert.equal(isHiddenVideoStyle({ display: 'block', visibility: 'hidden', opacity: '1' }), true);
  assert.equal(isHiddenVideoStyle({ display: 'block', visibility: 'visible', opacity: '0' }), true);
  assert.equal(isHiddenVideoStyle({ display: 'block', visibility: 'visible', opacity: '0.5' }), false);
});

test('config cache discards a pre-change read when storage changes in flight', async () => {
  let listener = null;
  let reads = 0;
  let resolveFirst;
  const firstRead = new Promise((resolve) => {
    resolveFirst = resolve;
  });
  const base = {
    port: 41920,
    interceptionEnabled: true,
    minSizeBytes: 1024,
    videoOverlayEnabled: true,
    disabledVideoHosts: [],
    excludedDomains: [],
    excludedExtensions: [],
    bypassKeyEnabled: true,
  };

  globalThis.chrome = {
    storage: {
      local: {
        get: () => {
          reads += 1;
          if (reads === 1) return firstRead;
          return Promise.resolve({ ...base, token: 'new-token' });
        },
        set: async () => {},
      },
      onChanged: {
        addListener: (fn) => {
          listener = fn;
        },
      },
    },
  };

  const api = await bundle('src/background/api-client.ts', 'api-client.mjs');
  const pending = api.getBridgeConfig();
  assert.equal(reads, 1);
  listener({ token: { newValue: 'new-token' } }, 'local');
  resolveFirst({ ...base, token: 'old-token' });
  const loaded = await pending;
  assert.equal(loaded.token, 'new-token');
  assert.equal(reads, 2);
  assert.equal((await api.getBridgeConfig()).token, 'new-token');
});

test('context-menu failure notice is localized and not a browser-download message', async () => {
  const notify = await bundle('src/background/notify-text.ts', 'notify.mjs');
  const en = makeTranslate(loadLocale('en'));
  const vi = makeTranslate(loadLocale('vi'));

  const enNotice = notify.buildContextMenuFailureNotice(en, '');
  assert.match(enNotice.message, /Could not send to Magic Down/);
  assert.match(enNotice.message, /Magic Down is not running/);
  assert.doesNotMatch(enNotice.message, /Chrome/);

  const viNotice = notify.buildContextMenuFailureNotice(vi, '');
  assert.match(viNotice.message, /Không thể gửi tới Magic Down/);
  assert.match(viNotice.message, /Magic Down đang không chạy/);
  assert.doesNotMatch(viNotice.message, /Chrome/);

  assert.equal(notify.buildContextMenuFailureToast(vi).text, 'Không thể gửi tới Magic Down');
  assert.equal(notify.buildContextMenuFailureNotice(en, 'SSRF blocked').message.includes('SSRF blocked'), true);
});

test('locales have parity and cover every i18n key used in source', () => {
  const en = loadLocale('en');
  const vi = loadLocale('vi');
  const enKeys = Object.keys(en).sort();
  const viKeys = Object.keys(vi).sort();
  assert.deepEqual(enKeys, viKeys);
  const keys = new Set(enKeys);

  for (const file of walkSourceFiles(path.join(root, 'src'))) {
    const source = fs.readFileSync(file, 'utf8');
    for (const match of source.matchAll(/\b(?:tr|msg)\(\s*'([A-Za-z0-9_]+)'/g)) {
      assert.ok(keys.has(match[1]), `${path.relative(root, file)} uses missing i18n key ${match[1]}`);
    }
    for (const match of source.matchAll(/data-i18n(?:-title|-aria|-placeholder)?="([A-Za-z0-9_]+)"/g)) {
      assert.ok(keys.has(match[1]), `${path.relative(root, file)} uses missing i18n key ${match[1]}`);
    }
  }
  assert.ok(en.contextMenuDownloadTitle?.message);
  assert.ok(en.notifMenuFailed?.placeholders?.reason);
  assert.ok(vi.notifMenuFailed?.placeholders?.reason);
});
