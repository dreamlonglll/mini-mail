# mail-server 部署

mail-server 是 mini-mail 的邮件中转服务：部署在能直连邮箱服务商的机器上（例如境外 VPS），7×24 收信，经 HTTPS 给桌面端和手机端提供接口。设计见 [`docs/mail-server-design.md`](../docs/mail-server-design.md)。

> 当前是服务端骨架：配对、设备管理、服务器信息和账户列表可用；变更流、收发信、账户导入等接口还在开发中，调用时返回 501。

## 构建

```bash
cargo build --release -p mail-server
# 产物：target/release/mail-server
```

## 数据目录

默认 `/var/lib/mail-server`，可用 `--data-dir` 或环境变量 `MAIL_SERVER_DATA_DIR` 指定：

| 文件 | 内容 |
|---|---|
| `mail.db` | 邮件数据（与桌面端同一格式） |
| `vault.bin`、`vault.key` | 加密的邮箱凭据和它的主密钥 |
| `server.db` | 已配对的设备、配对码、幂等记录、`server_epoch` |
| `tls/cert.pem`、`tls/key.pem` | 自签名证书（只在自签名方式下生成） |

整个目录只给 mail-server 用户访问（`0700`）。备份时整个目录一起备份；删掉 `server.db` 会换新的 `server_epoch`，所有设备都要重新配对并全量重同步。

## 方式一：只有 IP（自签名证书）

mail-server 首次启动时在 `tls/` 下生成自签名证书，客户端配对时记下证书指纹，以后只认这张证书。证书文件不要删：删了会生成新证书，已配对的设备都要重新配对。

```bash
# 1. 安装二进制并创建专用用户
sudo install -m 0755 target/release/mail-server /usr/local/bin/mail-server
sudo useradd --system --home-dir /var/lib/mail-server --shell /usr/sbin/nologin mail-server

# 2. 安装服务单元，把 ExecStart 里的 --public-url 改成 https://<服务器 IP>:8443
sudo install -m 0644 deploy/mail-server.service /etc/systemd/system/mail-server.service
sudo systemctl edit --full mail-server
sudo systemctl daemon-reload
sudo systemctl enable --now mail-server

# 3. 防火墙只放行这一个端口
sudo ufw allow 8443/tcp

# 4. 查看日志，里面有证书指纹
journalctl -u mail-server -f
```

## 方式二：有域名（反向代理或自带证书）

### Caddy / Nginx 反向代理

由 Caddy 或 Nginx 申请证书并对外提供 HTTPS，mail-server 只在本机回环地址上跑明文 HTTP（`--plain-http` 只允许监听回环地址）：

```bash
mail-server serve --plain-http --listen 127.0.0.1:8080 --public-url https://mail.example.com
```

此时配对链接不带证书指纹，客户端按公共 CA 校验。限流按反向代理写入的 `X-Forwarded-For`（最后一项）区分来源，代理必须设置这个头。

Caddy（默认会设置 `X-Forwarded-For`，也不会掐断长轮询）：

```caddy
mail.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Nginx：

```nginx
server {
    listen 443 ssl;
    server_name mail.example.com;
    # ssl_certificate / ssl_certificate_key 按 certbot 等工具的输出填写

    client_max_body_size 64m;            # 发信接口带整封邮件
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_read_timeout 90s;          # 变更流长轮询最多挂 60 秒
    }
}
```

### 自带证书

也可以不用反向代理，直接给 mail-server 公共 CA 签发的证书（PEM，证书文件可含中间证书）：

```bash
mail-server serve --listen 0.0.0.0:443 --public-url https://mail.example.com \
    --tls-cert /etc/mail-server/fullchain.pem --tls-key /etc/mail-server/privkey.pem
```

证书只在启动时读取，续期后需要重启服务。监听 443 等低端口时，按服务单元里的注释打开 `CAP_NET_BIND_SERVICE`。

## Docker

在仓库根目录构建（多阶段构建，运行层是 `debian:bookworm-slim` 加一个二进制）：

```bash
docker build -f deploy/Dockerfile -t mini-mail/mail-server .
docker run -d --name mail-server --restart unless-stopped \
    -p 8443:8443 -v mail-server-data:/var/lib/mail-server \
    mini-mail/mail-server serve --listen 0.0.0.0:8443 --public-url https://203.0.113.10:8443
docker exec -it mail-server mail-server pair --name 我的手机 --scopes read,write,send
```

容器里以 uid 10001 运行；改用宿主机目录挂载时，先把目录属主改成 10001。

## 配对流程

1. 在服务器上生成一次性配对码（默认 10 分钟有效，只能用一次）：

   ```bash
   sudo -u mail-server mail-server pair --name 我的手机 --scopes read,write,send
   # 只让这台设备看到部分账户：--accounts 1,2（账户 id 见 accounts list）
   # 修改有效期：--ttl 30m
   ```

   命令输出配对码、配对链接，并在终端打印二维码。链接形如：

   ```
   minimail://pair?url=https%3A%2F%2F203.0.113.10%3A8443&code=7K3M-9XQ2&pin=sha256%3A…
   ```

   自签名证书时带 `pin`（证书指纹），公共证书时不带。

2. 手机扫二维码，或在桌面端「连接邮件服务器」里粘贴链接。客户端调用 `POST /v1/pair` 换取设备令牌并存进本机凭据库。

3. 管理设备：

   ```bash
   sudo -u mail-server mail-server devices list
   sudo -u mail-server mail-server devices revoke <设备 id>   # 令牌立即失效
   ```

权限说明：

| 权限 | 允许的操作 |
|---|---|
| `read` | 服务器信息、账户列表、变更流、下载邮件、回填、搜索、图片代理 |
| `write` | 标记、移动、删除、文件夹管理 |
| `send` | 发信 |
| `admin` | 导入 / 移除账户、查看 / 吊销设备 |

管理命令务必用运行服务的同一用户执行（上面的 `sudo -u mail-server`）。用 root 执行可能留下 root 所有的数据库临时文件，导致服务读不了库。

## 安全说明

- 只开放一个端口，并配合防火墙；全部接口走 HTTPS（`--plain-http` 只能监听回环地址）。
- 服务器只保存设备令牌和配对码的 SHA-256；令牌是 32 字节随机数，校验用恒定时间比较。
- 配对码错误、令牌错误都按来源 IP 限流（每分钟 5 次，IPv6 按 /64 计），超限返回 429。
- 设备可以随时吊销，吊销后立即失效；客户端收到 401 时会提示重新配对。
