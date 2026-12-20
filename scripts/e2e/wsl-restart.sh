#!/usr/bin/env bash
# 重启 wsl-up.sh 拉起的某一个服务，沿用原来的数据目录（不清空、不重新导入账户、不生成配对码），
# 用来验证客户端在服务器停机又恢复后能否自动重连、补收停机期间的邮件。
# 用法：scripts/e2e/wsl-restart.sh server-a|server-b
#   只想停机不重启时用 wsl-down.sh <名称>；之后再用本脚本把它起回来（已停止时只做启动）。
#   环境变量与 wsl-up.sh 相同：E2E_ROOT（默认 ~/mini-mail-e2e）、CARGO_TARGET_DIR（默认 ~/target-e2e）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-e2e}"
E2E="${E2E_ROOT:-$HOME/mini-mail-e2e}"
BIN="$CARGO_TARGET_DIR/debug"

wait_port() { # 等端口可连，最多 $2 秒
  local port="$1" limit="${2:-20}" i=0
  until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge $((limit * 5)) ]; then echo "端口 $port 在 ${limit} 秒内没有就绪" >&2; return 1; fi
    sleep 0.2
  done
}

start_server() { # 名称 目录 端口（参数与 wsl-up.sh 的 start_server 一致，但不再导入账户）
  local name="$1" dir="$2" port="$3"
  [ -d "$dir" ] || { echo "数据目录 $dir 不存在，请先运行 wsl-up.sh" >&2; exit 1; }
  nohup "$BIN/mail-server" serve --data-dir "$dir" \
    --listen "127.0.0.1:$port" --public-url "https://127.0.0.1:$port" \
    --name "$name" --initial-fetch 200 \
    >>"$dir.out" 2>>"$dir.log" &
  echo $! >"$dir.pid"
  wait_port "$port" 30
  echo "已启动 $(basename "$dir")（pid $(cat "$dir.pid")）"
}

target="${1:-}"
case "$target" in
  server-a) "$SCRIPT_DIR/wsl-down.sh" server-a; start_server "e2e 服务器 A" "$E2E/server-a" 8443 ;;
  server-b) "$SCRIPT_DIR/wsl-down.sh" server-b; start_server "e2e 服务器 B" "$E2E/server-b" 8444 ;;
  *) echo "用法：$0 server-a|server-b" >&2; exit 2 ;;
esac
