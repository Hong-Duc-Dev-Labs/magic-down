import assert from 'node:assert/strict';
import { test } from 'node:test';
import { build } from 'esbuild';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
async function bundle(entry, name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-logic-'));
  const out = path.join(dir, name);
  await build({ entryPoints: [path.join(root, entry)], outfile: out, bundle: true, format: 'esm', platform: 'node', define: { __BROWSER_TARGET__: '"chrome"' } });
  return import(`${pathToFileURL(out).href}?${Date.now()}`);
}

test('badge updates only when active count changes', async () => {
  const { shouldUpdateBadge } = await bundle('src/background/ws-client.ts', 'ws.mjs');
  assert.equal(shouldUpdateBadge(2, 2), false);
  assert.equal(shouldUpdateBadge(2, 1), true);
});

test('release guard is one-shot', async () => {
  const { createReleaseGuard } = await bundle('src/background/interceptor.ts', 'interceptor.mjs');
  let calls = 0;
  const release = createReleaseGuard(() => { calls += 1; });
  release(); release();
  assert.equal(calls, 1);
});
