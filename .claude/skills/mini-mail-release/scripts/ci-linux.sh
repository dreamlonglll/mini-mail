#!/usr/bin/env bash
# 在 WSL（Ubuntu）里按 .github/workflows/ci.yml 的 Linux 任务跑一遍检查，可选再跑发布流水线的 release 构建
# （桌面端，以及 mail-server 的编译与打包）。
#
# 用法（在 Windows 侧执行）：
#   wsl.exe -d Ubuntu-24.04 -- bash /mnt/d/Git/mini-mail/.claude/skills/mini-mail-release/scripts/ci-linux.sh [--release-build]
#
# 为什么写成脚本文件：经 wsl.exe 直接传 `bash -lc '...'` 时，部分 $VAR / ${PIPESTATUS} 会被展开成空值，
# 退出码和路径都不可靠；把命令放进文件里执行就没有这个问题。
# 不需要 libfontconfig-dev 等开发包：cpui / winit / fontconfig 在 Linux 上都是运行时 dlopen。
set -uo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck disable=SC1091
source "$HOME/.cargo/env" 2>/dev/null || true
# 单独的 target 目录：不和 Windows 侧的 target/ 混用，也避开 /mnt/d 上的慢速 IO。
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/mini-mail-target}"
export CARGO_TERM_COLOR=never
cd "$repo" || exit 2

logdir="/tmp/mini-mail-ci"
mkdir -p "$logdir"
echo "仓库: $repo"
echo "工具链: $(rustc --version 2>&1)"

step() {
    local name="$1"
    shift
    echo "== $name: $*"
    if "$@" >"$logdir/$name.log" 2>&1; then
        echo "   通过"
    else
        echo "   失败，日志在 $logdir/$name.log，末尾 40 行："
        tail -n 40 "$logdir/$name.log" | sed 's/^/   | /'
        echo "结果: 失败（$name）"
        exit 1
    fi
}

step fmt cargo fmt --all -- --check
step check cargo check --locked --workspace --all-targets
step clippy cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings
step test cargo test --locked --workspace
if [[ "${1:-}" == "--release-build" ]]; then
    step release cargo build --locked --release -p mini-mail
    ls -la "$CARGO_TARGET_DIR/release/mini-mail"
    # mail-server：同发布流水线的 build-mail-server，编译后用同一个脚本打包（产物放 /tmp，只为确认能打出来）
    step release-server cargo build --locked --release -p mail-server
    step package-server bash scripts/package-mail-server.sh "$logdir/dist"
    ls -la "$logdir/dist"
fi
echo "结果: 全部通过"
