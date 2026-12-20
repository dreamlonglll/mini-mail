# syntax=docker/dockerfile:1
#
# mini-mail 邮件中转服务（mail-server）镜像：多阶段构建，运行层只有一个二进制。
#
# 在仓库根目录构建（构建上下文是整个工作区，mail-server 依赖 crates/mail-core）：
#   docker build -f deploy/Dockerfile -t mini-mail/mail-server .
#
# 运行（数据放在命名卷里；--public-url 换成客户端实际访问的地址）：
#   docker run -d --name mail-server --restart unless-stopped \
#     -p 8443:8443 -v mail-server-data:/var/lib/mail-server \
#     mini-mail/mail-server serve --listen 0.0.0.0:8443 --public-url https://203.0.113.10:8443
#
# 配对：
#   docker exec -it mail-server mail-server pair --name 我的手机 --scopes read,write,send

ARG RUST_VERSION=1.98.1

FROM rust:${RUST_VERSION}-bookworm AS build
# 用镜像自带的工具链，不按 rust-toolchain.toml 再装 clippy / rustfmt。
ARG RUST_VERSION
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p mail-server \
    && install -m 0755 target/release/mail-server /usr/local/bin/mail-server

FROM debian:bookworm-slim
# ca-certificates：连 IMAP / SMTP 时校验服务商证书。
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /var/lib/mail-server \
        --shell /usr/sbin/nologin mail-server \
    && install -d -o mail-server -g mail-server -m 0700 /var/lib/mail-server
COPY --from=build /usr/local/bin/mail-server /usr/local/bin/mail-server

USER mail-server
ENV MAIL_SERVER_DATA_DIR=/var/lib/mail-server \
    RUST_LOG=info
VOLUME ["/var/lib/mail-server"]
EXPOSE 8443
ENTRYPOINT ["mail-server"]
CMD ["serve", "--listen", "0.0.0.0:8443"]
