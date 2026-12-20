// 计算 release.yml 与 cache-warm.yml 的四平台矩阵（strategy.matrix.include）。
//
//   EVENT_NAME=push node .github/scripts/release_matrix.mjs
//   EVENT_NAME=workflow_dispatch PLATFORMS="macos-x64, linux" node .github/scripts/release_matrix.mjs
//
// push（推 v* tag 发版）输出全量四平台；workflow_dispatch（给已有版本补建产物）
// 仅保留 PLATFORMS 指定的平台，key 写错立即报错退出，避免静默遗漏。
// release.yml 另外用到 desktop / server / android 三个输出：本次要不要构建桌面端、mail-server、手机版
// （PLATFORMS 里可以写 mail-server、android；只写这两个时桌面端矩阵为空，build-desktop / package-release 跳过）。

import { appendFileSync } from 'node:fs';

const ALL = [
  { key: 'windows', platform: 'windows-latest', target: 'x86_64-pc-windows-msvc' },
  { key: 'macos-arm64', platform: 'macos-latest', target: 'aarch64-apple-darwin', arch: 'aarch64' },
  { key: 'macos-x64', platform: 'macos-15-intel', target: 'x86_64-apple-darwin', arch: 'x64' },
  { key: 'linux', platform: 'ubuntu-22.04', target: 'x86_64-unknown-linux-gnu' },
];

// 桌面端矩阵以外、同一个 release 里的另外两类产物（release.yml 的 build-mail-server、build-android / sign-android）
const EXTRA = ['mail-server', 'android'];

function planMatrix(eventName, platforms) {
  if (eventName === 'push') return { include: ALL, server: true, android: true };
  const keys = (platforms ?? '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  const known = [...ALL.map((e) => e.key), ...EXTRA];
  const unknown = keys.filter((k) => !known.includes(k));
  if (unknown.length) {
    throw new Error(`未知平台 key: ${unknown.join(', ')}（可选 ${known.join(' / ')}）`);
  }
  if (!keys.length) {
    throw new Error(`platforms 为空，没有要构建的平台（可选 ${known.join(' / ')}）`);
  }
  return {
    include: ALL.filter((e) => keys.includes(e.key)),
    server: keys.includes('mail-server'),
    android: keys.includes('android'),
  };
}

let plan;
try {
  plan = planMatrix(process.env.EVENT_NAME, process.env.PLATFORMS);
} catch (e) {
  console.error(`::error::${e.message}`);
  process.exit(1);
}
const json = JSON.stringify(plan.include);
const desktop = plan.include.length > 0;
console.log(`matrix include: ${json}`);
console.log(`desktop: ${desktop}, mail-server: ${plan.server}, android: ${plan.android}`);
if (process.env.GITHUB_OUTPUT) {
  appendFileSync(
    process.env.GITHUB_OUTPUT,
    `include=${json}\ndesktop=${desktop}\nserver=${plan.server}\nandroid=${plan.android}\n`,
  );
}
