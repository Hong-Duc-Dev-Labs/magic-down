import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'esbuild';

// Bundle the pure TypeScript builders so the tests exercise the shipped source without a browser.
const extensionRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'magicdown-capture-'));
const bundlePath = path.join(tmpDir, 'notify-text.mjs');

function loadLocale(locale) {
  return JSON.parse(
    fs.readFileSync(path.join(extensionRoot, 'src', '_locales', locale, 'messages.json'), 'utf8'),
  );
}

/** Mirrors chrome.i18n.getMessage: substitutes `$NAME$` placeholders with the `$N` arguments. */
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

try {
  await build({
    entryPoints: [path.join(extensionRoot, 'src', 'background', 'notify-text.ts')],
    bundle: true,
    format: 'esm',
    platform: 'node',
    outfile: bundlePath,
  });
  const notify = await import(pathToFileURL(bundlePath).href);
  const en = makeTranslate(loadLocale('en'));
  const vi = makeTranslate(loadLocale('vi'));
  const EPUB = 'Ma Quỷ Dân Gian Ký Tập 1.epub';

  test('failure popup says why and that Chrome continues the download', () => {
    const enNotice = notify.buildCaptureFailureNotice(en, 'SSRF blocked: private address');
    assert.match(enNotice.message, /SSRF blocked: private address/);
    assert.match(enNotice.message, /Chrome is downloading it instead/);

    const viNotice = notify.buildCaptureFailureNotice(vi, 'SSRF blocked: private address');
    assert.match(viNotice.message, /Chrome sẽ tự tải file này/);
  });

  test('failure without a daemon reason falls back to the offline explanation', () => {
    assert.match(notify.buildCaptureFailureNotice(en, '').message, /Magic Down is not running/);
    assert.match(notify.buildCaptureFailureNotice(en, null).message, /Magic Down is not running/);
    assert.match(notify.buildCaptureFailureNotice(vi, '').message, /Magic Down đang không chạy/);
  });

  test('display name comes from the basename, never the full download path', () => {
    assert.equal(notify.displayNameFor(`C:\\Users\\me\\Downloads\\${EPUB}`, 'https://x/y'), EPUB);
    assert.equal(notify.displayNameFor('/home/me/a%20b.pdf', 'https://x/y'), 'a b.pdf');
    assert.equal(notify.displayNameFor('', 'https://cdn.example.com/file.epub?sig=1'), 'file.epub');
    assert.equal(notify.displayNameFor(undefined, 'https://cdn.example.com/'), 'cdn.example.com');
  });

  test('hostile filenames cannot break the toast or notification layout', () => {
    const long = 'a'.repeat(500) + '.epub';
    const toast = notify.buildCaptureToast(en, true, long);
    assert.ok(toast.text.length <= 240);

    const noisy = notify.buildCaptureToast(en, true, 'evil\nname\r\t.zip');
    assert.equal(noisy.text, 'Captured: evil name .zip');

    const clamped = notify.clampNotificationMessage('x'.repeat(400));
    assert.equal(clamped.length, notify.NOTIFICATION_MESSAGE_MAX);
    assert.ok(clamped.endsWith('…'));
  });

  test('toast text is localized and bounded', () => {
    const okToast = notify.buildCaptureToast(vi, true, EPUB);
    assert.equal(okToast.text, `Đã bắt: ${EPUB}`);
    assert.equal(okToast.action, 'Mở Magic Down');

    const failToast = notify.buildCaptureToast(en, false, '');
    assert.equal(failToast.text, 'Not captured — Chrome is downloading it instead');
    assert.equal(failToast.action, 'Open Magic Down');
  });

  test('every locale defines the keys the capture popup asks for', () => {
    const keys = (locale) => Object.keys(loadLocale(locale)).sort();
    assert.deepEqual(keys('en'), keys('vi'));

    for (const locale of ['en', 'vi']) {
      const messages = loadLocale(locale);
      for (const key of [
        'notifCaptureFailed',
        'notifReasonOffline',
        'btnOpenMagicDown',
        'toastCaptured',
        'toastCaptureFailed',
      ]) {
        assert.ok(messages[key]?.message, `${locale} is missing ${key}`);
      }
      for (const key of ['notifCaptureFailed', 'toastCaptured']) {
        assert.ok(messages[key].placeholders, `${locale} ${key} has no placeholder definition`);
      }
    }
  });
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
