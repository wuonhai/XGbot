#!/usr/bin/env node
// Generates maximum-quality (q=11) Brotli (.br) sidecar files for large immutable
// vendored web assets embedded into the standalone Go binary via web/embed.go.
// Run via: `go generate ./web` or `node web/scripts/gen_brotli.mjs`.

import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { fileURLToPath } from "node:url";

const webDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const targets = [
  "vendor/openblocks/worker.js",
  "vendor/openblocks/chunks/chunk-6GEGHZ2O.js",
];

for (const rel of targets) {
  const srcPath = path.join(webDir, rel);
  const dstPath = srcPath + ".br";
  const raw = fs.readFileSync(srcPath);
  const compressed = zlib.brotliCompressSync(raw, {
    params: {
      [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
      [zlib.constants.BROTLI_PARAM_QUALITY]: 11,
      [zlib.constants.BROTLI_PARAM_SIZE_HINT]: raw.length,
    },
  });
  fs.writeFileSync(dstPath, compressed);
  const pct = ((compressed.length / raw.length) * 100).toFixed(1);
  console.log(`${rel}: ${raw.length} B -> ${compressed.length} B (${pct}%)`);
}
