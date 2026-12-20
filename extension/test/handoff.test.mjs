import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'esbuild';

// Bundle the TypeScript module so the tests exercise the shipped source without a browser.
const extensionRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-handoff-'));
const bundlePath = path.join(tmpDir, 'api-client.mjs');

try {
  await build({
    entryPoints: [path.join(extensionRoot, 'src', 'background', 'api-client.ts')],
    bundle: true,
    format: 'esm',
    platform: 'node',
    outfile: bundlePath,
  });
  const api = await import(pathToFileURL(bundlePath).href);

  test('interactive handoff never spends its budget on a cold NMH host', () => {
    assert.equal(api.resolveSubmitStrategy(true, true), 'http-first');
    assert.equal(api.resolveSubmitStrategy(true, false), 'wake-and-fail-open');
  });

  test('non-interactive submits use the NMH-first path', () => {
    assert.equal(api.resolveSubmitStrategy(false, true), 'nmh-first');
    assert.equal(api.resolveSubmitStrategy(false, false), 'nmh-first');
  });

  test('NMH timeout covers the 3.5s daemon wake on cold starts', () => {
    assert.equal(api.nmhTimeoutFor(300), 5000);
    assert.equal(api.nmhTimeoutFor(3000), 5000);
    assert.equal(api.nmhTimeoutFor(6000), 6000);
  });

  test('budgets stay at 300ms interactive / 6000ms media', () => {
    assert.equal(api.FAST_HANDOFF_TIMEOUT_MS, 300);
    assert.equal(api.MEDIA_SUBMIT_TIMEOUT_MS, 6000);
    assert.equal(api.NMH_SUBMIT_TIMEOUT_FLOOR_MS, 5000);
  });
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
