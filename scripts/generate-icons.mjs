#!/usr/bin/env node
// 生成 mini-mail 应用品牌图标：
//   - resources/icon.png  (512x512 RGBA PNG，给 macOS .icns 与 Linux .deb 桌面图标用)
//   - resources/icon.ico  (16/32/48/64/128/256 多尺寸 PNG-in-ICO，给 Windows exe 资源与 NSIS 安装器用)
//
// 像素公式与 crates/mini-mail/src/icon.rs 保持一致（蓝底圆角方块 + 白色信封 + 蓝线 V 字封口），
// 采用 4x4 超采样抗锯齿，让大尺寸 PNG/ICO 与小尺寸任务栏图标都清晰锐利。
//
// 用法：
//   node scripts/generate-icons.mjs          # 生成/覆盖 resources/icon.png 与 resources/icon.ico
//   node scripts/generate-icons.mjs --check  # CI 校验：检查磁盘文件与生成结果逐字节一致

import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { deflateSync } from 'node:zlib';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');
const OUT_DIR = path.join(ROOT, 'resources');
const PNG_PATH = path.join(OUT_DIR, 'icon.png');
const ICO_PATH = path.join(OUT_DIR, 'icon.ico');

const BLUE = [37, 99, 235, 255];
const WHITE = [255, 255, 255, 255];

function inRoundedSquare(x, y, s, r) {
  const cx = Math.max(r, Math.min(s - r, x));
  const cy = Math.max(r, Math.min(s - r, y));
  const dx = x - cx;
  const dy = y - cy;
  return dx * dx + dy * dy <= r * r;
}

function distanceToSegment(px, py, ax, ay, bx, by) {
  const abx = bx - ax;
  const aby = by - ay;
  const lenSq = abx * abx + aby * aby;
  const t = Math.max(0, Math.min(1, ((px - ax) * abx + (py - ay) * aby) / lenSq));
  const qx = ax + t * abx;
  const qy = ay + t * aby;
  return Math.hypot(px - qx, py - qy);
}

function samplePixel(x, y, s) {
  if (!inRoundedSquare(x, y, s, 0.22 * s)) {
    return [0, 0, 0, 0];
  }
  const left = 0.2 * s;
  const top = 0.3 * s;
  const right = 0.8 * s;
  const bottom = 0.7 * s;
  if (x < left || x > right || y < top || y > bottom) {
    return BLUE;
  }
  const tipX = 0.5 * s;
  const tipY = 0.54 * s;
  const width = 0.05 * s;
  if (
    distanceToSegment(x, y, left, top, tipX, tipY) < width ||
    distanceToSegment(x, y, right, top, tipX, tipY) < width
  ) {
    return BLUE;
  }
  return WHITE;
}

function renderRgba(size) {
  const samples = 4;
  const invSamples = 1 / samples;
  const total = samples * samples;
  const out = Buffer.alloc(size * size * 4);
  let offset = 0;

  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      let rSum = 0;
      let gSum = 0;
      let bSum = 0;
      let aSum = 0;
      for (let sy = 0; sy < samples; sy++) {
        const py = y + (sy + 0.5) * invSamples;
        for (let sx = 0; sx < samples; sx++) {
          const px = x + (sx + 0.5) * invSamples;
          const [r, g, b, a] = samplePixel(px, py, size);
          // 预乘 alpha 混合，避免透明边缘出现黑边
          const af = a / 255;
          rSum += r * af;
          gSum += g * af;
          bSum += b * af;
          aSum += a;
        }
      }
      const alpha = Math.round(aSum / total);
      if (alpha === 0) {
        out[offset++] = 0;
        out[offset++] = 0;
        out[offset++] = 0;
        out[offset++] = 0;
      } else {
        const alphaSumNorm = aSum / 255;
        out[offset++] = Math.min(255, Math.round(rSum / alphaSumNorm));
        out[offset++] = Math.min(255, Math.round(gSum / alphaSumNorm));
        out[offset++] = Math.min(255, Math.round(bSum / alphaSumNorm));
        out[offset++] = alpha;
      }
    }
  }
  return out;
}

// ── 极简确定性 PNG 编码器（无外部依赖，zlib 级别固定以保证输出字节稳定） ──

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const typeBuf = Buffer.from(type, 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32BE(data.length, 0);
  const crcInput = Buffer.concat([typeBuf, data]);
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(crc32(crcInput), 0);
  return Buffer.concat([lenBuf, typeBuf, data, crcBuf]);
}

function encodePng(width, height, rgba) {
  const stride = width * 4;
  const raw = Buffer.alloc((stride + 1) * height);
  for (let y = 0; y < height; y++) {
    const rowStart = y * (stride + 1);
    raw[rowStart] = 0; // Filter type 0 (None)
    rgba.copy(raw, rowStart + 1, y * stride, (y + 1) * stride);
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // color type RGBA
  ihdr[10] = 0; // compression
  ihdr[11] = 0; // filter
  ihdr[12] = 0; // interlace

  const idat = deflateSync(raw, { level: 9 });
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    pngChunk('IHDR', ihdr),
    pngChunk('IDAT', idat),
    pngChunk('IEND', Buffer.alloc(0)),
  ]);
}

function encodeIco(entries) {
  const header = Buffer.alloc(6);
  header.writeUInt16LE(0, 0); // reserved
  header.writeUInt16LE(1, 2); // ICO type
  header.writeUInt16LE(entries.length, 4);

  const dirEntries = [];
  let imageOffset = 6 + entries.length * 16;
  for (const { size, png } of entries) {
    const entry = Buffer.alloc(16);
    entry[0] = size >= 256 ? 0 : size;
    entry[1] = size >= 256 ? 0 : size;
    entry[2] = 0; // color count
    entry[3] = 0; // reserved
    entry.writeUInt16LE(1, 4); // planes
    entry.writeUInt16LE(32, 6); // bit count
    entry.writeUInt32LE(png.length, 8);
    entry.writeUInt32LE(imageOffset, 12);
    dirEntries.push(entry);
    imageOffset += png.length;
  }

  return Buffer.concat([header, ...dirEntries, ...entries.map((e) => e.png)]);
}

const checkMode = process.argv.includes('--check');
const png512 = encodePng(512, 512, renderRgba(512));
const icoSizes = [16, 32, 48, 64, 128, 256];
const icoBuf = encodeIco(
  icoSizes.map((size) => ({ size, png: encodePng(size, size, renderRgba(size)) })),
);

if (checkMode) {
  const mismatches = [];
  for (const [label, filePath, expected] of [
    ['resources/icon.png', PNG_PATH, png512],
    ['resources/icon.ico', ICO_PATH, icoBuf],
  ]) {
    let actual;
    try {
      actual = readFileSync(filePath);
    } catch {
      mismatches.push(`${label} 缺失`);
      continue;
    }
    if (!actual.equals(expected)) {
      mismatches.push(`${label} 与脚本生成结果不一致`);
    }
  }
  if (mismatches.length > 0) {
    console.error(`图标校验失败：\n- ${mismatches.join('\n- ')}\n请运行: node scripts/generate-icons.mjs`);
    process.exit(1);
  }
  console.log('图标资源校验通过（resources/icon.png, resources/icon.ico）');
} else {
  mkdirSync(OUT_DIR, { recursive: true });
  writeFileSync(PNG_PATH, png512);
  writeFileSync(ICO_PATH, icoBuf);
  console.log(`已生成 resources/icon.png (${png512.length} bytes) 与 resources/icon.ico (${icoBuf.length} bytes)`);
}
