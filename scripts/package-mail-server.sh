#!/usr/bin/env bash
# 把已编译好的 mail-server 打成发布用的压缩包（release.yml 发版、ci.yml 试编共用）。
#
#   bash scripts/package-mail-server.sh <输出目录>
#
# 前提：在仓库根目录、本机架构上已执行 `cargo build --locked --release -p mail-server`（设了 CARGO_TARGET_DIR 时从那里取）。
# 产物：<输出目录>/mail-server_<版本>_linux-<架构>.tar.gz，解开是同名目录，里面有：
#   mail-server          可执行文件
#   mail-server.service  systemd 服务单元（deploy/mail-server.service）
#   README.md            部署说明（deploy/README.md）
#   LICENSE
# 版本号取根目录 Cargo.toml 的 [workspace.package] version（与 PC、手机版同一个 v<版本> tag）。
# 打包前在本机跑一次 `mail-server --version` 确认能启动，并打印它需要的最高 glibc 版本（部署到老系统前可以对照）。
set -euo pipefail

out_dir="${1:?用法：package-mail-server.sh <输出目录>}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

version="$(cargo pkgid -p mail-server | sed 's/.*[#@]//')"
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) echo "不支持的架构：$(uname -m)" >&2; exit 1 ;;
esac
bin="${CARGO_TARGET_DIR:-target}/release/mail-server"
if [ ! -x "$bin" ]; then
  echo "没有 $bin：先执行 cargo build --locked --release -p mail-server" >&2
  exit 1
fi

"$bin" --version
glibc="$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1 || true)"
echo "需要的最高 glibc：${glibc:-（未检出）}"

name="mail-server_${version}_linux-${arch}"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name"
install -m 0755 "$bin" "$stage/$name/mail-server"
install -m 0644 deploy/mail-server.service "$stage/$name/mail-server.service"
install -m 0644 deploy/README.md "$stage/$name/README.md"
install -m 0644 LICENSE "$stage/$name/LICENSE"

mkdir -p "$out_dir"
archive="$(cd "$out_dir" && pwd)/$name.tar.gz"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$archive" "$name"
tar -tzvf "$archive"
sha256sum "$archive"
