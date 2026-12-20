# mail-server 部署

mail-server 是 mini-mail 的邮件中转服务：部署在能直连邮箱服务商的机器上（例如境外 VPS），7×24 收信，经 HTTPS 给桌面端和手机端提供接口。设计见 [`docs/mail-server-design.md`](../docs/mail-server-design.md)。

服务里跑着与桌面端同一套同步引擎（mail-core `SyncEngine`，直连模式）：收件箱 IDLE 实时收信，写进服务器自己的 `mail.db`，客户端经长轮询变更流拿到增量；标记、移动、删除、文件夹管理和发信也由服务器代为执行。

## 下载预编译版本

每个 Release（与桌面端、手机版同一个 `v<版本>`）都带 Linux 的预编译包：

| 架构 | 文件 |
|---|---|
| x86_64 | `mail-server_<版本>_linux-x86_64.tar.gz` |
| aarch64（ARM 服务器） | `mail-server_<版本>_linux-aarch64.tar.gz` |

在 Ubuntu 22.04 上编译，只需要 glibc 2.34 及以上：Ubuntu 22.04 / 24.04、Debian 12、RHEL / Rocky / Alma 9 等都能直接运行。
解开后是同名目录，里面有可执行文件 `mail-server`、systemd 服务单元 `mail-server.service` 和本说明。
同一个 Release 里的 `SHA256SUMS.txt` 可以校验下载是否完整：

```bash
tar -xzf mail-server_<版本>_linux-x86_64.tar.gz
sudo install -m 0755 mail-server_<版本>_linux-x86_64/mail-server /usr/local/bin/mail-server
mail-server --version
```

## 构建

系统更老、或者想自己编译时：

```bash
cargo build --release -p mail-server
# 产物：target/release/mail-server
```

## 数据目录

默认 `/var/lib/mail-server`，可用 `--data-dir` 或环境变量 `MAIL_SERVER_DATA_DIR` 指定：

| 文件 | 内容 |
|---|---|
| `mail.db` | 邮件数据（与桌面端同一格式），另含变更日志和回写失败事件 |
| `vault.bin`、`vault.key` | 加密的邮箱凭据和它的主密钥。`vault.key` 第一次写入凭据时生成（`0600`），之后不再改动；两个文件必须一起备份、一起迁移，缺了 `vault.key` 就解不开 `vault.bin` |
| `server.db` | 已配对的设备、配对码、幂等记录、`server_epoch` |
| `raw-cache/` | 原始邮件磁盘缓存（按账户分目录，超过上限按最近最少使用淘汰，可以随时删） |
| `tls/cert.pem`、`tls/key.pem` | 自签名证书（只在自签名方式下生成） |

整个目录只给 mail-server 用户访问（`0700`）。备份时整个目录一起备份；删掉 `server.db` 会换新的 `server_epoch`，所有设备都要重新配对并全量重同步。`mail.db` 不存在时（新装或被删掉）启动也会换新的 `server_epoch`，已配对的设备自动全量重同步。

删掉 `mail.db` 重建邮件数据要注意：账户会按重新导入的顺序重新编号，同一个账户 id 可能变成另一个邮箱。为此服务器在重建时：

- 清空 `raw-cache/`（缓存按账户 id 分目录）；
- 吊销配对时用 `--accounts` 限定了账户的设备，并作废还没用掉的这类配对码：它们的白名单按旧 id 记，继续生效会看到别人的邮件。这些设备要按新的账户 id（见 `accounts list`）重新生成配对码、重新配对；
- 不限账户的设备不用重新配对。客户端会核对服务器上账户的邮箱，id 错位的账户显示「服务器上的账户已变化」并停止收发，在客户端上移除这个账户、再从服务器重新添加即可；按原来的顺序重新导入时 id 不变，客户端照常同步。

变更日志保留 30 天、最多 20 万条（回写失败事件另外最多 1 万条），每小时裁剪一次；离线超过保留期的设备回来后会自动全量重同步。

## 运行参数

除了下文各部署方式用到的监听地址和证书参数，`serve` 还可以调整：

| 参数 | 默认 | 说明 |
|---|---|---|
| `--initial-fetch <封数>` | 500 | 首次同步每个文件夹最多拉取的信头数（桌面端是 100）。服务器常驻，多拉一些可以让手机首屏和往前翻的前几页直接从服务器本地返回 |
| `--raw-cache-mb <MB>` | 512 | 原始邮件磁盘缓存上限，0 表示不缓存（每次下载正文都现场从邮箱拉） |
| `--folder-sync-minutes <分钟>` | 30 | 每隔多久同步一次收件箱以外、已经同步过的文件夹；0 表示只在客户端翻页时按需同步 |

新邮件到达后，服务器会顺手把 2 MB 以内的原文预取进缓存，手机点开时不必再等服务器回源。

## 导入账户

账户来自桌面端「账号导入导出」导出的 JSON 导入包，**必须带凭据**（服务器要用密码或授权令牌收信）。同一邮箱（不分大小写）已存在时更新它的配置和凭据，账户 id 不变；导入包里同一邮箱出现多次会被拒绝。

```bash
sudo -u mail-server mail-server accounts import accounts.json
sudo -u mail-server mail-server accounts list
sudo -u mail-server mail-server accounts remove <账户 id>   # 同时删除它的本地邮件、凭据和原文缓存
```

这些命令可以在服务运行时执行：命令直接写 `mail.db`（SQLite WAL，与服务并发安全）和 `vault.bin`（文件锁 + 合并写入），运行中的服务每 30 秒核对一次账户与凭据文件，发现变化后自动重新加载（新账户开始收信、被删账户停止收信、改过配置或凭据的账户重连）。也可以由带 `admin` 权限的设备经 `POST /v1/admin/accounts`、`DELETE /v1/admin/accounts/<id>` 导入和移除，此时立即生效。

导入包含明文凭据，导入后请删除该文件。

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

   命令输出配对码、配对链接，并在终端打印二维码。配对码 12 位，按 4 位一组显示（如 `7K3M-9XQ2-HV4D`），手动输入时不区分大小写、连字符可省略；升级前签发的 8 位配对码不再有效，需要重新生成。链接形如：

   ```
   minimail://pair?url=https%3A%2F%2F203.0.113.10%3A8443&code=7K3M-9XQ2-HV4D&pin=sha256%3A…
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
| `admin` | 导入 / 移除账户、查看 / 吊销设备（只对不带 `--accounts` 配对的设备生效，见下文） |

管理命令务必用运行服务的同一用户执行（上面的 `sudo -u mail-server`）。用 root 执行可能留下 root 所有的数据库临时文件，导致服务读不了库。

## 安全说明

- 只开放一个端口，并配合防火墙；全部接口走 HTTPS（`--plain-http` 只能监听回环地址）。
- 服务器只保存设备令牌和配对码的 SHA-256；令牌是 32 字节随机数，配对码是 12 位 Crockford Base32（60 bit），校验用恒定时间比较。
- 配对码防暴力猜测：
  - 每个来源 IP 每分钟最多输错 5 次（IPv6 按 /64 计），正在比对的请求也占名额，并发发再多请求也绕不过，超限返回 429；
  - 全服务器不分来源每小时最多输错 20 次。用满时作废全部还没用掉的配对码，在日志里记一条「疑似有人在暴力猜测配对码」的警告，并暂停配对（返回 429），直到最早的失败满一小时。看到这条警告时请检查日志里的来源 IP，确认安全后重新执行 `mail-server pair`。
- 令牌错误按来源 IP 限流（每分钟 5 次，IPv6 按 /64 计），超限后这个来源再拿错误令牌请求返回 429。限流只针对令牌错误的请求：先校验令牌，持有效令牌的设备照常放行，同一个出口 IP（运营商 CGNAT、公司网络）后面的设备不会因为别人输错被连带锁住。
- 已配对的设备也有并发上限：每台设备同时最多 4 个变更流长轮询、2 个发信、4 个原文下载，全服务器分别最多 64、4、16 个，超出时立即返回 429 + `Retry-After`（不排队），客户端按 `Retry-After` 稍后重试。发信在读取请求体之前就检查名额，名额要等这封信发完才归还（客户端中途断开也一样）。
- 设备可以随时吊销，吊销后立即失效；客户端收到 401 时会提示重新配对。这台设备正挂着的变更流长轮询也随之结束并返回 401，不会再收到吊销之后的数据：经管理接口吊销时立即生效，用 `mail-server devices revoke` 命令吊销时最迟 5 秒。
- 配对时可以用 `--accounts` 限定设备能看到的账户：账户列表、变更流（含回写失败事件）、下载、回填、搜索、写操作和发信都按它过滤。
- 导入 / 移除账户、查看 / 吊销设备是全局的管理接口，会越过账户范围：用 `--accounts` 限定了账户的设备即使有 `admin` 权限也不能用，返回 403（错误码 `admin_requires_all_accounts`）。需要管理设备时不带 `--accounts` 另外配对一台。
- 图片代理只接受 http / https，拒绝回环、内网、链路本地（含云元数据地址 169.254.169.254）等非公网目标，每一跳重定向都重新检查，只转发 `image/*`，单张上限 10 MB。服务器端按严格模式执行：
  - 不走系统或环境变量里的 HTTP 代理，只直连事先解析并检查过的地址；域名解析失败或解析结果里有任何一个非公网地址都直接拒绝；
  - 不放行 198.18.0.0/15（桌面端为兼容 Clash 等 Fake-IP 代理才放行这个网段），也拒绝 IPv4 兼容地址 `::/96`、内嵌内网 IPv4 的 NAT64（`64:ff9b::/96`）和 6to4 地址等能绕回内网的 IPv6 网段；
  - 被拒绝或取图失败时只回复笼统原因，不透出目标地址、上游状态码或 Content-Type，详情记在服务器日志里。
