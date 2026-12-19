#!/usr/bin/env bash
# 在 WSL 里拉起完整的 e2e 环境（绝不连接任何真实邮箱）：
#   - 假邮件服务商 fake-mail-provider：IMAP 127.0.0.1:1143、SMTP 127.0.0.1:1025，用户 alice / bob / carol / dave
#   - mail-server A：https://127.0.0.1:8443，导入 alice、bob
#   - mail-server B：https://127.0.0.1:8444，导入 carol
#   - dave 留给客户端直连（验证「直连 + 经服务器」混用）
# 两台服务器都用自签名证书，配对链接里带证书指纹。WSL 是镜像网络，Windows 上直接访问 127.0.0.1 即可。
#
# 用法：scripts/e2e/wsl-up.sh
#   环境变量：E2E_ROOT（数据根目录，默认 ~/mini-mail-e2e，每次启动都会清空重建）
#             CARGO_TARGET_DIR（默认 ~/target-e2e）
#             E2E_EXPORT_DIR（可选，把配对链接等结果另存一份到这里，方便 Windows 侧读取）
# 结束后 stdout 最后一行打印 JSON：{"pair_a":"minimail://…","pair_b":"minimail://…",...}
# 停止：scripts/e2e/wsl-down.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-e2e}"
E2E="${E2E_ROOT:-$HOME/mini-mail-e2e}"
BIN="$CARGO_TARGET_DIR/debug"

"$SCRIPT_DIR/wsl-down.sh" >/dev/null 2>&1 || true
rm -rf "$E2E"
mkdir -p "$E2E/server-a" "$E2E/server-b"

(cd "$REPO_ROOT" && cargo build -p mail-server -p mail-testkit >&2)

wait_port() { # 等端口可连，最多 $2 秒
  local port="$1" limit="${2:-20}" i=0
  until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge $((limit * 5)) ]; then echo "端口 $port 在 ${limit} 秒内没有就绪" >&2; return 1; fi
    sleep 0.2
  done
}

# 1. 假邮件服务商。UIDVALIDITY 固定，重启后客户端缓存仍然有效；收件箱额外 60 封更早的邮件用来测回填。
nohup "$BIN/fake-mail-provider" \
  --imap 127.0.0.1:1143 --smtp 127.0.0.1:1025 \
  --uidvalidity 20261220 --seed-count 60 \
  --user alice@example.test:alice-e2e-pass \
  --user bob@example.test:bob-e2e-pass \
  --user carol@example.test:carol-e2e-pass \
  --user dave@example.test:dave-e2e-pass \
  >"$E2E/provider.out" 2>"$E2E/provider.log" &
echo $! >"$E2E/provider.pid"
wait_port 1143
wait_port 1025

# 2. 账户导入包（mini-mail.account/v1，凭据为明文密码，只用于本机测试）。
account_json() { # 邮箱 显示名 密码
  cat <<EOF
{"display_name":"$2","email":"$1","login":"$1",
 "imap":{"host":"127.0.0.1","port":1143,"security":"None"},
 "smtp":{"host":"127.0.0.1","port":1025,"security":"None"},
 "auth":"Password","credential":{"Password":{"secret":"$3"}}}
EOF
}
{
  echo '{"format":"mini-mail.account/v1","generator":"scripts/e2e/wsl-up.sh","accounts":['
  account_json alice@example.test "Alice（e2e）" alice-e2e-pass
  echo ','
  account_json bob@example.test "Bob（e2e）" bob-e2e-pass
  echo ']}'
} >"$E2E/server-a.json"
{
  echo '{"format":"mini-mail.account/v1","generator":"scripts/e2e/wsl-up.sh","accounts":['
  account_json carol@example.test "Carol（e2e）" carol-e2e-pass
  echo ']}'
} >"$E2E/server-b.json"

# 3. 两台 mail-server：导入账户 → 启动 → 生成配对链接（含 admin 权限，桌面端可以推送直连账户）。
start_server() { # 名称 目录 端口 导入包
  local name="$1" dir="$2" port="$3" bundle="$4"
  # 先启动再导入：服务运行中每 30 秒核对一次账户，命令行导入的账户会被自动接手；
  # 这样不依赖「导入前必须先 serve 过一次」的限制，新旧版本的 mail-server 都适用。
  nohup "$BIN/mail-server" serve --data-dir "$dir" \
    --listen "127.0.0.1:$port" --public-url "https://127.0.0.1:$port" \
    --name "$name" --initial-fetch 200 \
    >"$dir.out" 2>"$dir.log" &
  echo $! >"$dir.pid"
  wait_port "$port" 30
  "$BIN/mail-server" accounts import --data-dir "$dir" "$bundle" >&2
}
pair_link() { # 目录 设备名
  "$BIN/mail-server" pair --data-dir "$1" --name "$2" --scopes read,write,send,admin --ttl 2h \
    | grep -oE 'minimail://pair\?[^[:space:]]+' | head -1
}

start_server "e2e 服务器 A" "$E2E/server-a" 8443 "$E2E/server-a.json"
start_server "e2e 服务器 B" "$E2E/server-b" 8444 "$E2E/server-b.json"

PAIR_A="$(pair_link "$E2E/server-a" "e2e 桌面端")"
PAIR_B="$(pair_link "$E2E/server-b" "e2e 桌面端")"
PAIR_A_MOBILE="$(pair_link "$E2E/server-a" "e2e 手机端")"
PAIR_B_MOBILE="$(pair_link "$E2E/server-b" "e2e 手机端")"
if [ -z "$PAIR_A" ] || [ -z "$PAIR_B" ]; then
  echo "没有拿到配对链接，请看 $E2E/server-*.log" >&2
  exit 1
fi

SUMMARY="$(printf '{"pair_a":"%s","pair_b":"%s","pair_a_mobile":"%s","pair_b_mobile":"%s","imap":"127.0.0.1:1143","smtp":"127.0.0.1:1025","direct_user":"dave@example.test","direct_password":"dave-e2e-pass","root":"%s"}' \
  "$PAIR_A" "$PAIR_B" "$PAIR_A_MOBILE" "$PAIR_B_MOBILE" "$E2E")"
echo "$SUMMARY" >"$E2E/summary.json"
if [ -n "${E2E_EXPORT_DIR:-}" ]; then
  mkdir -p "$E2E_EXPORT_DIR"
  echo "$SUMMARY" >"$E2E_EXPORT_DIR/summary.json"
fi
echo "$SUMMARY"
