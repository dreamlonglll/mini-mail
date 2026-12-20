#!/usr/bin/env node
// 从主品牌图标 resources/icon.png 生成 Windows 多尺寸图标与 Android 手机版的启动器图标：
//   - 输入：resources/icon.png  (512x512 8-bit RGBA PNG，同步供 macOS .icns 与 Linux .deb 桌面图标用)
//   - 输出：resources/icon.ico  (16/32/48/64/128/256 多尺寸 PNG-in-ICO，供 Windows exe 资源、NSIS 安装器与运行时托盘/窗口图标共用)
//   - 输出：mobile/android/app/src/main/res/mipmap-*/ic_launcher.png（48dp：48/72/96/144/192，透明底，
//           与 PC 端图标一致，Android 7.x 的启动器直接显示）
//   - 输出：mobile/android/app/src/main/res/mipmap-*/ic_launcher_foreground.png（108dp 画布：108/162/216/324/432，
//           Android 8.0+ 自适应图标的前景层：按离中心最远的不透明像素整体缩放进直径 66dp 的安全区，
//           圆形、圆角方形等任何遮罩都裁不到；白色背景层与 mipmap-anydpi-v26/ic_launcher.xml 是手写的）
//
// 纯 Node.js 零外部依赖实现：使用全代数 IEEE-754 预乘 Alpha Catmull-Rom 双三次降采样与小尺寸轻度锐化，
// 不依赖任何可能随平台 libm 波动的超越函数，保证 Windows / macOS / Linux 下输出逐字节一致。
//
// 用法：
//   node scripts/generate-icons.mjs          # 从 resources/icon.png 生成/覆盖上面全部图标
//   node scripts/generate-icons.mjs --check  # CI 校验：检查 resources/icon.png 规格，以及上面全部图标与生成结果逐字节一致

import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { deflateSync, inflateSync } from 'node:zlib';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');
const OUT_DIR = path.join(ROOT, 'resources');
const PNG_PATH = path.join(OUT_DIR, 'icon.png');
const ICO_PATH = path.join(OUT_DIR, 'icon.ico');

const MASTER_SIZE = 512;
const ICO_SIZES = [16, 32, 48, 64, 128, 256];
const PNG_SIGNATURE = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);

// Android 启动器图标：[密度目录, 48dp 图标边长, 108dp 自适应前景画布边长]（单位 px）
const ANDROID_RES_DIR = path.join(ROOT, 'mobile', 'android', 'app', 'src', 'main', 'res');
const ANDROID_DENSITIES = [
  ['mdpi', 48, 108],
  ['hdpi', 72, 162],
  ['xhdpi', 96, 216],
  ['xxhdpi', 144, 324],
  ['xxxhdpi', 192, 432],
];
// 自适应图标画布 108dp，安全区是居中、直径 66dp 的圆
const ADAPTIVE_CANVAS_DP = 108;
const ADAPTIVE_SAFE_DIAMETER_DP = 66;

// ── 极简 PNG 解码器（支持 8-bit RGBA、全部 5 种滤波类型、非交错） ──

function paethPredictor(a, b, c) {
  const p = a + b - c;
  const pa = Math.abs(p - a);
  const pb = Math.abs(p - b);
  const pc = Math.abs(p - c);
  if (pa <= pb && pa <= pc) return a;
  if (pb <= pc) return b;
  return c;
}

function decodePngRgba(buf) {
  if (buf.length < 33 || !buf.subarray(0, 8).equals(PNG_SIGNATURE)) {
    throw new Error('无效的 PNG 文件头');
  }

  let offset = 8;
  let width = 0;
  let height = 0;
  let sawIhdr = false;
  let sawIend = false;
  const idatChunks = [];

  while (offset + 12 <= buf.length) {
    const length = buf.readUInt32BE(offset);
    const type = buf.subarray(offset + 4, offset + 8).toString('ascii');
    const dataStart = offset + 8;
    const dataEnd = dataStart + length;
    if (dataEnd + 4 > buf.length) {
      throw new Error(`PNG chunk ${type} 长度越界`);
    }
    const data = buf.subarray(dataStart, dataEnd);
    const expectedCrc = buf.readUInt32BE(dataEnd);
    const actualCrc = crc32(buf.subarray(offset + 4, dataEnd));
    if (expectedCrc !== actualCrc) {
      throw new Error(`PNG chunk ${type} CRC 校验失败`);
    }

    if (type === 'IHDR') {
      if (length !== 13) throw new Error('IHDR 长度无效');
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      const bitDepth = data[8];
      const colorType = data[9];
      const compression = data[10];
      const filter = data[11];
      const interlace = data[12];
      if (
        bitDepth !== 8 ||
        colorType !== 6 ||
        compression !== 0 ||
        filter !== 0 ||
        interlace !== 0
      ) {
        throw new Error(
          `仅支持 8-bit 非交错 RGBA PNG（实际 bitDepth=${bitDepth}, colorType=${colorType}, interlace=${interlace}）`,
        );
      }
      sawIhdr = true;
    } else if (type === 'IDAT') {
      idatChunks.push(data);
    } else if (type === 'IEND') {
      sawIend = true;
      break;
    }

    offset = dataEnd + 4;
  }

  if (!sawIhdr || !sawIend || idatChunks.length === 0) {
    throw new Error('PNG 缺少必要块（IHDR / IDAT / IEND）');
  }

  const raw = inflateSync(Buffer.concat(idatChunks));
  const bpp = 4;
  const stride = width * bpp;
  if (raw.length !== (stride + 1) * height) {
    throw new Error(`PNG 解压像素长度不匹配（期望 ${(stride + 1) * height}，实际 ${raw.length}）`);
  }

  const rgba = new Uint8Array(width * height * bpp);
  for (let y = 0; y < height; y++) {
    const filterType = raw[y * (stride + 1)];
    const srcRow = y * (stride + 1) + 1;
    const dstRow = y * stride;
    const prevRow = (y - 1) * stride;

    for (let x = 0; x < stride; x++) {
      const xByte = raw[srcRow + x];
      const a = x >= bpp ? rgba[dstRow + x - bpp] : 0;
      const b = y > 0 ? rgba[prevRow + x] : 0;
      const c = y > 0 && x >= bpp ? rgba[prevRow + x - bpp] : 0;

      let recon;
      switch (filterType) {
        case 0:
          recon = xByte;
          break;
        case 1:
          recon = (xByte + a) & 0xff;
          break;
        case 2:
          recon = (xByte + b) & 0xff;
          break;
        case 3:
          recon = (xByte + ((a + b) >>> 1)) & 0xff;
          break;
        case 4:
          recon = (xByte + paethPredictor(a, b, c)) & 0xff;
          break;
        default:
          throw new Error(`未知的 PNG 滤波类型: ${filterType}`);
      }
      rgba[dstRow + x] = recon;
    }
  }

  return { width, height, rgba };
}

// ── 确定性高质量降采样（预乘 Alpha Catmull-Rom 双三次 + 小尺寸轻度锐化） ──

function catmullRomWeight(x) {
  const ax = x < 0 ? -x : x;
  if (ax < 1) {
    return (1.5 * ax - 2.5) * ax * ax + 1.0;
  }
  if (ax < 2) {
    return ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0;
  }
  return 0.0;
}

function clampByte(v) {
  if (v <= 0) return 0;
  if (v >= 255) return 255;
  return Math.round(v);
}

function downsampleRgba(srcRgba, srcSize, dstSize) {
  // 1. 转预乘浮点（R, G, B 范围 [0, 255*a]，A 范围 [0, 1]）
  const premul = new Float64Array(srcSize * srcSize * 4);
  for (let i = 0; i < srcSize * srcSize; i++) {
    const o = i * 4;
    const a = srcRgba[o + 3] / 255.0;
    premul[o] = srcRgba[o] * a;
    premul[o + 1] = srcRgba[o + 1] * a;
    premul[o + 2] = srcRgba[o + 2] * a;
    premul[o + 3] = a;
  }

  const scale = srcSize / dstSize;
  const support = 2.0 * scale;

  // 预计算一维采样权重表（横向与纵向完全相同）
  const taps = new Array(dstSize);
  for (let d = 0; d < dstSize; d++) {
    const center = (d + 0.5) * scale - 0.5;
    const start = Math.max(0, Math.floor(center - support));
    const end = Math.min(srcSize - 1, Math.ceil(center + support));
    const indices = [];
    const weights = [];
    let wSum = 0.0;
    for (let s = start; s <= end; s++) {
      const w = catmullRomWeight((s - center) / scale);
      if (w !== 0.0) {
        indices.push(s);
        weights.push(w);
        wSum += w;
      }
    }
    const invSum = 1.0 / wSum;
    for (let k = 0; k < weights.length; k++) {
      weights[k] *= invSum;
    }
    taps[d] = { indices, weights };
  }

  // 2. 横向降采样：srcSize x srcSize -> dstSize x srcSize
  const horiz = new Float64Array(dstSize * srcSize * 4);
  for (let y = 0; y < srcSize; y++) {
    const srcRow = y * srcSize;
    const dstRow = y * dstSize;
    for (let dx = 0; dx < dstSize; dx++) {
      const { indices, weights } = taps[dx];
      let r = 0.0;
      let g = 0.0;
      let b = 0.0;
      let a = 0.0;
      for (let k = 0; k < indices.length; k++) {
        const so = (srcRow + indices[k]) * 4;
        const w = weights[k];
        r += premul[so] * w;
        g += premul[so + 1] * w;
        b += premul[so + 2] * w;
        a += premul[so + 3] * w;
      }
      const doff = (dstRow + dx) * 4;
      const ca = a < 0.0 ? 0.0 : a > 1.0 ? 1.0 : a;
      const maxRgb = 255.0 * ca;
      horiz[doff] = r < 0.0 ? 0.0 : r > maxRgb ? maxRgb : r;
      horiz[doff + 1] = g < 0.0 ? 0.0 : g > maxRgb ? maxRgb : g;
      horiz[doff + 2] = b < 0.0 ? 0.0 : b > maxRgb ? maxRgb : b;
      horiz[doff + 3] = ca;
    }
  }

  // 3. 纵向降采样并反预乘：dstSize x srcSize -> dstSize x dstSize
  const out = Buffer.alloc(dstSize * dstSize * 4);
  for (let dy = 0; dy < dstSize; dy++) {
    const { indices, weights } = taps[dy];
    const outRow = dy * dstSize;
    for (let x = 0; x < dstSize; x++) {
      let r = 0.0;
      let g = 0.0;
      let b = 0.0;
      let a = 0.0;
      for (let k = 0; k < indices.length; k++) {
        const ho = (indices[k] * dstSize + x) * 4;
        const w = weights[k];
        r += horiz[ho] * w;
        g += horiz[ho + 1] * w;
        b += horiz[ho + 2] * w;
        a += horiz[ho + 3] * w;
      }
      const oo = (outRow + x) * 4;
      const ca = a < 0.0 ? 0.0 : a > 1.0 ? 1.0 : a;
      const alphaByte = clampByte(ca * 255.0);
      if (alphaByte === 0) {
        out[oo] = 0;
        out[oo + 1] = 0;
        out[oo + 2] = 0;
        out[oo + 3] = 0;
      } else {
        out[oo] = clampByte(r / ca);
        out[oo + 1] = clampByte(g / ca);
        out[oo + 2] = clampByte(b / ca);
        out[oo + 3] = alphaByte;
      }
    }
  }

  return out;
}

// 小尺寸（<=64）仅对不透明内部区域做 Alpha 加权 3x3 锐化，保持信封与纸飞机边缘清晰，
// 同时避免透明底外缘把透明像素的 (0,0,0) 混入模糊均值产生过曝白边
function sharpenSmallIcon(rgba, size, amount) {
  if (amount <= 0) return rgba;
  const out = Buffer.from(rgba);
  for (let y = 0; y < size; y++) {
    const ym = y > 0 ? y - 1 : 0;
    const yp = y + 1 < size ? y + 1 : size - 1;
    for (let x = 0; x < size; x++) {
      const o = (y * size + x) * 4;
      const alpha = rgba[o + 3];
      if (alpha <= 200) continue;
      const interior = (alpha - 200) / 55.0;
      const gain = amount * interior;
      const xm = x > 0 ? x - 1 : 0;
      const xp = x + 1 < size ? x + 1 : size - 1;

      const o00 = (ym * size + xm) * 4;
      const o01 = (ym * size + x) * 4;
      const o02 = (ym * size + xp) * 4;
      const o10 = (y * size + xm) * 4;
      const o12 = (y * size + xp) * 4;
      const o20 = (yp * size + xm) * 4;
      const o21 = (yp * size + x) * 4;
      const o22 = (yp * size + xp) * 4;

      const w00 = rgba[o00 + 3] / 255.0;
      const w01 = 2.0 * (rgba[o01 + 3] / 255.0);
      const w02 = rgba[o02 + 3] / 255.0;
      const w10 = 2.0 * (rgba[o10 + 3] / 255.0);
      const w11 = 4.0 * (alpha / 255.0);
      const w12 = 2.0 * (rgba[o12 + 3] / 255.0);
      const w20 = rgba[o20 + 3] / 255.0;
      const w21 = 2.0 * (rgba[o21 + 3] / 255.0);
      const w22 = rgba[o22 + 3] / 255.0;
      const wSum = w00 + w01 + w02 + w10 + w11 + w12 + w20 + w21 + w22;
      if (wSum <= 0.0) continue;

      for (let c = 0; c < 3; c++) {
        const orig = rgba[o + c];
        const blur =
          (w00 * rgba[o00 + c] +
            w01 * rgba[o01 + c] +
            w02 * rgba[o02 + c] +
            w10 * rgba[o10 + c] +
            w11 * orig +
            w12 * rgba[o12 + c] +
            w20 * rgba[o20 + c] +
            w21 * rgba[o21 + c] +
            w22 * rgba[o22 + c]) /
          wSum;
        out[o + c] = clampByte(orig + gain * (orig - blur));
      }
    }
  }
  return out;
}

function sharpenAmountForSize(size) {
  if (size <= 16) return 0.55;
  if (size <= 32) return 0.45;
  if (size <= 48) return 0.35;
  if (size <= 64) return 0.25;
  return 0.0;
}

// ── 极简确定性 PNG 编码器（Paeth 滤波 + 固定 zlib 级别 9，体积紧凑且字节稳定） ──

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
  const bpp = 4;
  const stride = width * bpp;
  const raw = Buffer.alloc((stride + 1) * height);
  for (let y = 0; y < height; y++) {
    const rowStart = y * (stride + 1);
    const srcRow = y * stride;
    const prevRow = (y - 1) * stride;
    raw[rowStart] = 4; // Filter type 4 (Paeth)
    for (let x = 0; x < stride; x++) {
      const cur = rgba[srcRow + x];
      const a = x >= bpp ? rgba[srcRow + x - bpp] : 0;
      const b = y > 0 ? rgba[prevRow + x] : 0;
      const c = y > 0 && x >= bpp ? rgba[prevRow + x - bpp] : 0;
      raw[rowStart + 1 + x] = (cur - paethPredictor(a, b, c)) & 0xff;
    }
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
    PNG_SIGNATURE,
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

// 主图标降采样到 size x size，小尺寸再轻度锐化（ICO 各帧与 Android 图标共用）
function resizedIcon(master, size) {
  const resized = downsampleRgba(master.rgba, MASTER_SIZE, size);
  return sharpenSmallIcon(resized, size, sharpenAmountForSize(size));
}

// ── Android 启动器图标 ──

// 离画布中心最远的不透明像素，到中心距离平方的 4 倍：用像素中心的半像素坐标乘 2，
// (2x+1-size)^2 + (2y+1-size)^2 = 4 * r^2，全程整数
function farthestOpaqueRadius4(rgba, size) {
  let max = 0;
  for (let y = 0; y < size; y++) {
    const dy = 2 * y + 1 - size;
    for (let x = 0; x < size; x++) {
      if (rgba[(y * size + x) * 4 + 3] === 0) continue;
      const dx = 2 * x + 1 - size;
      const d = dx * dx + dy * dy;
      if (d > max) max = d;
    }
  }
  return max;
}

// 主图标缩到多大（边长 px），最远的不透明像素才落在 canvas 画布的安全区里：
// sqrt(r4) / 2 * c / MASTER_SIZE <= canvas * (66 / 2) / 108，两边同乘 2 * 108 * MASTER_SIZE 再平方，
// 变成 2^53 以内的整数比较，不用开方
function adaptiveContentSize(r4, canvas) {
  const limit = ADAPTIVE_SAFE_DIAMETER_DP * canvas * MASTER_SIZE;
  const dp2 = ADAPTIVE_CANVAS_DP * ADAPTIVE_CANVAS_DP;
  let c = canvas;
  while (c > 1 && r4 * c * c * dp2 > limit * limit) c--;
  return c;
}

// 把 size x size 的图放到 canvas x canvas 透明画布正中
function placeCentered(rgba, size, canvas) {
  const out = Buffer.alloc(canvas * canvas * 4);
  const offset = (canvas - size) >> 1;
  for (let y = 0; y < size; y++) {
    const src = y * size * 4;
    rgba.copy(out, ((y + offset) * canvas + offset) * 4, src, src + size * 4);
  }
  return out;
}

function androidIcons(master) {
  const r4 = farthestOpaqueRadius4(master.rgba, MASTER_SIZE);
  const outputs = [];
  for (const [density, legacy, canvas] of ANDROID_DENSITIES) {
    const dir = path.join(ANDROID_RES_DIR, `mipmap-${density}`);
    outputs.push({
      file: path.join(dir, 'ic_launcher.png'),
      data: encodePng(legacy, legacy, resizedIcon(master, legacy)),
    });
    const size = adaptiveContentSize(r4, canvas);
    outputs.push({
      file: path.join(dir, 'ic_launcher_foreground.png'),
      data: encodePng(canvas, canvas, placeCentered(resizedIcon(master, size), size, canvas)),
    });
  }
  return outputs;
}

// ── 主流程 ──

const checkMode = process.argv.includes('--check');

let masterPngBuf;
try {
  masterPngBuf = readFileSync(PNG_PATH);
} catch {
  console.error('缺少主图标文件：resources/icon.png');
  process.exit(1);
}

let master;
try {
  master = decodePngRgba(masterPngBuf);
} catch (err) {
  console.error(`解析 resources/icon.png 失败：${err.message}`);
  process.exit(1);
}

if (master.width !== MASTER_SIZE || master.height !== MASTER_SIZE) {
  console.error(
    `resources/icon.png 尺寸必须为 ${MASTER_SIZE}x${MASTER_SIZE}（实际 ${master.width}x${master.height}）`,
  );
  process.exit(1);
}

const icoBuf = encodeIco(
  ICO_SIZES.map((size) => ({ size, png: encodePng(size, size, resizedIcon(master, size)) })),
);
const outputs = [{ file: ICO_PATH, data: icoBuf }, ...androidIcons(master)];
const androidCount = outputs.length - 1;
const rel = (file) => path.relative(ROOT, file).split(path.sep).join('/');

if (checkMode) {
  const problems = [];
  for (const { file, data } of outputs) {
    let actual;
    try {
      actual = readFileSync(file);
    } catch {
      problems.push(`${rel(file)} 缺失`);
      continue;
    }
    if (!actual.equals(data)) {
      problems.push(`${rel(file)} 与 resources/icon.png 生成结果不一致`);
    }
  }
  if (problems.length > 0) {
    console.error(
      `图标校验失败：\n${problems.map((p) => `- ${p}`).join('\n')}\n请运行: node scripts/generate-icons.mjs`,
    );
    process.exit(1);
  }
  console.log(
    `图标资源校验通过（resources/icon.png 512x512 RGBA, resources/icon.ico, ${androidCount} 个 Android 启动器图标）`,
  );
} else {
  for (const { file, data } of outputs) {
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, data);
  }
  console.log(
    `已从 resources/icon.png (${masterPngBuf.length} bytes) 生成 resources/icon.ico (${icoBuf.length} bytes) 与 ${androidCount} 个 Android 启动器图标`,
  );
}
