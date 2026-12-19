#!/usr/bin/env bash
# 在 WSL / Linux 里启动 e2e 用的假邮件服务商（内存 IMAP + SMTP，明文，绝不连接任何真实邮箱）。
#
# 固定参数：
#   IMAP 127.0.0.1:1143，SMTP 127.0.0.1:1025（客户端都配「不加密」）
#   用户 alice@example.test / bob@example.test / carol@example.test，密码见下方（只用于本机测试）
#   每个用户约 30 封示例邮件
#
# 用法：scripts/e2e/start-fake-provider.sh [额外参数...]
#   额外参数原样传给 fake-mail-provider，例如 --seed-count 200（收件箱再加 200 封更早的历史邮件）、--seed=false。
#   需要从 Windows 访问而 localhost 转发不通时，可用 FAKE_IMAP_ADDR / FAKE_SMTP_ADDR 改监听地址（如 0.0.0.0:1143）。
#
# 启动后 stdout 第一行是 JSON：{"imap":"127.0.0.1:1143","smtp":"127.0.0.1:1025","users":[...]}，
# 日志在 stderr；Ctrl+C 或 SIGTERM 退出。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

IMAP_ADDR="${FAKE_IMAP_ADDR:-127.0.0.1:1143}"
SMTP_ADDR="${FAKE_SMTP_ADDR:-127.0.0.1:1025}"
ALICE_PASSWORD="alice-e2e-pass"
BOB_PASSWORD="bob-e2e-pass"
CAROL_PASSWORD="carol-e2e-pass"

# 非登录 shell 里 cargo 可能不在 PATH 上。
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
# 构建产物放在 WSL 自己的文件系统里（/mnt 下的 NTFS 很慢）。
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-testkit}"

cd "$REPO_ROOT"
cargo build -p mail-testkit --bin fake-mail-provider >&2

exec "$CARGO_TARGET_DIR/debug/fake-mail-provider" \
  --imap "$IMAP_ADDR" \
  --smtp "$SMTP_ADDR" \
  --user "alice@example.test:$ALICE_PASSWORD" \
  --user "bob@example.test:$BOB_PASSWORD" \
  --user "carol@example.test:$CAROL_PASSWORD" \
  "$@"
