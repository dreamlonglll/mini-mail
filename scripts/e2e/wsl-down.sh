#!/usr/bin/env bash
# 停掉 wsl-up.sh 拉起的假邮件服务商和两台 mail-server（按 pid 文件，只结束自己启动的进程）。
# 用法：scripts/e2e/wsl-down.sh [server-a|server-b|provider]   不带参数时全部停止。
set -uo pipefail
E2E="${E2E_ROOT:-$HOME/mini-mail-e2e}"

stop_one() { # pid 文件
  local pid_file="$1"
  [ -f "$pid_file" ] || return 0
  local pid
  pid="$(cat "$pid_file")"
  if kill -0 "$pid" 2>/dev/null; then
    kill -TERM "$pid" 2>/dev/null
    for _ in $(seq 1 50); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" 2>/dev/null
  fi
  rm -f "$pid_file"
  echo "已停止 $(basename "$pid_file" .pid)（pid $pid）"
}

case "${1:-all}" in
  server-a) stop_one "$E2E/server-a.pid" ;;
  server-b) stop_one "$E2E/server-b.pid" ;;
  provider) stop_one "$E2E/provider.pid" ;;
  all)
    stop_one "$E2E/server-a.pid"
    stop_one "$E2E/server-b.pid"
    stop_one "$E2E/provider.pid"
    ;;
  *) echo "用法：$0 [server-a|server-b|provider]" >&2; exit 2 ;;
esac
