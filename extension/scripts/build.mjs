import * as esbuild from 'esbuild';
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

const target = process.argv[2] || 'chrome';
if (target !== 'chrome' && target !== 'firefox') {
  console.error(`Unsupported target: ${target}`);
  process.exit(1);
}

const root = path.resolve(import.meta.dirname, '..');
const distRoot = path.join(root, 'dist');
const outDir = path.join(distRoot, target);
fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(path.join(outDir, 'popup'), { recursive: true });
fs.mkdirSync(path.join(outDir, 'options'), { recursive: true });
fs.mkdirSync(path.join(outDir, 'bulk'), { recursive: true });
fs.mkdirSync(path.join(outDir, 'content'), { recursive: true });
fs.mkdirSync(path.join(outDir, 'icons'), { recursive: true });

await esbuild.build({
  entryPoints: [
    path.join(root, 'src', 'background', 'index.ts'),
    path.join(root, 'src', 'popup', 'popup.ts'),
    path.join(root, 'src', 'options', 'options.ts'),
    path.join(root, 'src', 'bulk', 'bulk.ts'),
  ],
  outdir: outDir,
  bundle: true,
  format: 'esm',
  target: 'es2022',
  define: {
    __BROWSER_TARGET__: JSON.stringify(target),
  },
});

// MV3 content scripts run as classic scripts, so bundle as IIFE.
await esbuild.build({
  entryPoints: [path.join(root, 'src', 'content', 'inject-main.ts')],
  outfile: path.join(outDir, 'content', 'inject-main.js'),
  bundle: true,
  format: 'iife',
  target: 'es2022',
  define: {
    __BROWSER_TARGET__: JSON.stringify(target),
  },
});

await esbuild.build({
  entryPoints: [path.join(root, 'src', 'content', 'video-detector.ts')],
  outfile: path.join(outDir, 'content', 'video-detector.js'),
  bundle: true,
  format: 'iife',
  target: 'es2022',
  define: {
    __BROWSER_TARGET__: JSON.stringify(target),
  },
});

await esbuild.build({
  entryPoints: [path.join(root, 'src', 'content', 'capture-toast.ts')],
  outfile: path.join(outDir, 'content', 'capture-toast.js'),
  bundle: true,
  format: 'iife',
  target: 'es2022',
  define: {
    __BROWSER_TARGET__: JSON.stringify(target),
  },
});

await esbuild.build({
  entryPoints: [path.join(root, 'src', 'content', 'page-collector.ts')],
  outfile: path.join(outDir, 'content', 'page-collector.js'),
  bundle: true,
  format: 'iife',
  target: 'es2022',
  define: {
    __BROWSER_TARGET__: JSON.stringify(target),
  },
});

// Copy popup, options, _locales static assets and target manifest
fs.copyFileSync(
  path.join(root, 'src', 'popup', 'index.html'),
  path.join(outDir, 'popup', 'index.html'),
);
fs.copyFileSync(
  path.join(root, 'src', 'popup', 'styles.css'),
  path.join(outDir, 'popup', 'styles.css'),
);
fs.copyFileSync(
  path.join(root, 'src', 'options', 'index.html'),
  path.join(outDir, 'options', 'index.html'),
);
fs.copyFileSync(
  path.join(root, 'src', 'options', 'options.css'),
  path.join(outDir, 'options', 'options.css'),
);
fs.copyFileSync(
  path.join(root, 'src', 'bulk', 'index.html'),
  path.join(outDir, 'bulk', 'index.html'),
);
fs.copyFileSync(
  path.join(root, 'src', 'bulk', 'styles.css'),
  path.join(outDir, 'bulk', 'styles.css'),
);
fs.cpSync(
  path.join(root, 'src', '_locales'),
  path.join(outDir, '_locales'),
  { recursive: true },
);
fs.copyFileSync(
  path.join(root, 'src', `manifest.${target}.json`),
  path.join(outDir, 'manifest.json'),
);

// Standard IEEE 802.3 CRC32 used by ZIP archives.
const crcTable = new Uint32Array(256);
for (let i = 0; i < 256; i++) {
  let c = i;
  for (let k = 0; k < 8; k++) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
  crcTable[i] = c >>> 0;
}
function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

for (const size of [16, 24, 32, 48, 64, 96, 128]) {
  const file = `icon-${size}.png`;
  fs.copyFileSync(path.join(root, '..', 'brand', file), path.join(outDir, 'icons', file));
}

// Package dist/<target> into an installable ZIP (Chrome) or XPI (Firefox) archive.
function collectFiles(dir, base = dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...collectFiles(full, base));
    else out.push({ rel: path.relative(base, full).replaceAll('\\', '/'), full });
  }
  return out;
}

function writeZipArchive(sourceDir, archivePath) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  for (const { rel, full } of collectFiles(sourceDir)) {
    const data = fs.readFileSync(full);
    const compressed = zlib.deflateRawSync(data);
    const nameBuf = Buffer.from(rel, 'utf8');
    const sum = crc32(data);

    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(8, 8); // deflate
    local.writeUInt32LE(sum, 14);
    local.writeUInt32LE(compressed.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    localParts.push(local, nameBuf, compressed);

    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(8, 10);
    central.writeUInt32LE(sum, 16);
    central.writeUInt32LE(compressed.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt32LE(offset, 42);
    centralParts.push(central, nameBuf);

    offset += local.length + nameBuf.length + compressed.length;
  }

  const centralBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  const count = centralParts.length / 2;
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(count, 8);
  eocd.writeUInt16LE(count, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);

  fs.writeFileSync(archivePath, Buffer.concat([...localParts, centralBuf, eocd]));
}

const archivePath = path.join(
  distRoot,
  target === 'firefox' ? 'magicdown-firefox.xpi' : 'magicdown-chrome.zip',
);
writeZipArchive(outDir, archivePath);

console.log(`Built Magic Down extension for ${target} -> ${outDir}`);
console.log(`Packaged archive -> ${archivePath}`);
