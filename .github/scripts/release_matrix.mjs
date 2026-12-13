// 计算 release.yml 与 cache-warm.yml 的四平台矩阵（strategy.matrix.include）。
//
//   EVENT_NAME=push node .github/scripts/release_matrix.mjs
//   EVENT_NAME=workflow_dispatch PLATFORMS="macos-x64, linux" node .github/scripts/release_matrix.mjs
//
// push（推 v* tag 发版）输出全量四平台；workflow_dispatch（给已有版本补建产物）
// 仅保留 PLATFORMS 指定的平台，key 写错立即报错退出，避免静默遗漏。

import { appendFileSync } from 'node:fs';

const ALL = [
  { key: 'windows', platform: 'windows-latest', target: 'x86_64-pc-windows-msvc' },
  { key: 'macos-arm64', platform: 'macos-latest', target: 'aarch64-apple-darwin', arch: 'aarch64' },
  { key: 'macos-x64', platform: 'macos-15-intel', target: 'x86_64-apple-darwin', arch: 'x64' },
  { key: 'linux', platform: 'ubuntu-22.04', target: 'x86_64-unknown-linux-gnu' },
];

function planMatrix(eventName, platforms) {
  if (eventName === 'push') return ALL;
  const keys = (platforms ?? '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  const known = ALL.map((e) => e.key);
  const unknown = keys.filter((k) => !known.includes(k));
  if (unknown.length) {
    throw new Error(`未知平台 key: ${unknown.join(', ')}（可选 ${known.join(' / ')}）`);
  }
  const picked = ALL.filter((e) => keys.includes(e.key));
  if (!picked.length) {
    throw new Error(`platforms 为空，没有要构建的平台（可选 ${known.join(' / ')}）`);
  }
  return picked;
}

let include;
try {
  include = planMatrix(process.env.EVENT_NAME, process.env.PLATFORMS);
} catch (e) {
  console.error(`::error::${e.message}`);
  process.exit(1);
}
const json = JSON.stringify(include);
console.log(`matrix include: ${json}`);
if (process.env.GITHUB_OUTPUT) {
  appendFileSync(process.env.GITHUB_OUTPUT, `include=${json}\n`);
}
