//! `serve`：准备数据目录、`server.db`、`mail.db`、TLS，启动同步引擎，然后监听并处理请求，
//! 收到 Ctrl+C / SIGTERM 时优雅退出。
//!
//! 数据目录与两个库的初始化（[`open_data_dir`]、[`ensure_mail_db`]）、自签名证书
//! （[`ensure_self_signed_cert`]）与命令行的管理命令共用：首次 `serve` 之前也能先导入账户、
//! 生成配对码，之后 `serve` 原样接着用。
//!
//! 三种 TLS 方式：
//! - 默认：自签名证书（数据目录 `tls/` 下，首次启动或首次 `pair` 时生成），配对链接带证书指纹；
//! - `--tls-cert` / `--tls-key`：自带公共 CA 证书，配对链接不带指纹；
//! - `--plain-http`：明文 HTTP，只能监听回环地址，放在 Caddy / Nginx 后面由它们提供 HTTPS。
//!
//! 后台任务：
//! - 每小时：裁剪变更日志（保留 30 天、最多 20 万条）与服务器事件、清理过期配对码、
//!   7 天前的幂等记录、限流计数、过期的写操作跟踪记录；
//! - 每 30 秒：核对账户列表与凭据文件（发现命令行导入 / 移除的账户）、关闭空闲的 IMAP 连接；
//!   按 `--folder-sync-minutes` 定期同步收件箱以外的文件夹。

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mail_core::relay::pair_link::normalize_base_url;
use mail_core::tls::CertPin;
use rustls::ServerConfig;
use tokio::net::TcpListener;

use crate::api::{self, AppConfig, AppState, PeerAddr, ServiceOptions};
use crate::db::{ServerDb, meta_key};
use crate::engine;
use crate::maildb::MailDb;
use crate::paths::ServerPaths;
use crate::tls::{self, TlsListener};

/// 幂等记录保留 7 天。
pub const IDEMPOTENCY_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
/// 变更日志（以及与它共用序号的服务器事件）保留 30 天。
pub const CHANGE_LOG_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
/// 变更日志最多保留的条数。
pub const CHANGE_LOG_MAX_ROWS: usize = 200_000;
/// 服务器事件最多保留的条数。
pub const SERVER_EVENTS_MAX_ROWS: usize = 10_000;
/// 后台清理（变更日志、过期配对码、幂等记录、限流计数）的间隔。
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// TLS 方式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// 自签名证书，客户端固定指纹。
    SelfSigned,
    /// 自带证书（PEM），按公共 CA 校验。
    Provided { cert: PathBuf, key: PathBuf },
    /// 明文 HTTP，只用于反向代理后面。
    PlainHttp,
}

/// 记在 `server.db` 里（[`meta_key::TLS_MODE`]）的 TLS 方式。
const TLS_MODE_SELF_SIGNED: &str = "self_signed";
const TLS_MODE_PROVIDED: &str = "provided";
const TLS_MODE_PLAIN_HTTP: &str = "plain_http";

impl TlsMode {
    fn meta_value(&self) -> &'static str {
        match self {
            TlsMode::SelfSigned => TLS_MODE_SELF_SIGNED,
            TlsMode::Provided { .. } => TLS_MODE_PROVIDED,
            TlsMode::PlainHttp => TLS_MODE_PLAIN_HTTP,
        }
    }
}

/// `serve` 的参数。
#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub listen: SocketAddr,
    /// 客户端访问的地址；不给时按监听地址推断（监听 0.0.0.0 时推断不出）。
    pub public_url: Option<String>,
    pub tls: TlsMode,
    /// 服务器名称；不给时沿用上次的，再没有就用主机名。
    pub server_name: Option<String>,
    /// 同步深度、原始邮件缓存等运行参数。
    pub service: ServiceOptions,
}

/// 启动前准备好的服务：共享状态、TLS 配置与客户端访问信息。还没有监听端口，也没有启动同步引擎。
pub struct PreparedService {
    pub state: AppState,
    /// HTTPS 的服务端配置；`--plain-http` 时为 `None`。
    pub tls: Option<Arc<ServerConfig>>,
    /// 自签名证书的指纹（写进配对链接）；自带证书或明文 HTTP 时为 `None`。
    pub pin: Option<CertPin>,
    /// 记在 `server.db` 里的客户端访问地址（这次给的，或以前记下的）。
    pub public_url: Option<String>,
    pub server_name: String,
    pub epoch: String,
}

/// `serve` 的准备阶段：数据目录、`server.db`、`mail.db`、TLS 证书、对外地址与服务器名称，
/// 最后构造共享状态。
///
/// - `mail.db` 还不存在（首次启动，或邮件数据被删掉重建）时轮换 `server_epoch`（见 [`ensure_mail_db`]）；
/// - 自签名证书已存在时原样沿用（包括首次 `serve` 之前 `pair` 生成的），指纹不变，已配对的客户端不受影响。
///
/// 与 [`serve`] 分开，集成测试可以在进程内按同样的规则启动、重启服务。
pub fn prepare(paths: &ServerPaths, options: &ServeOptions) -> Result<PreparedService> {
    if options.tls == TlsMode::PlainHttp && !is_loopback(options.listen.ip()) {
        bail!(
            "--plain-http 只能监听回环地址（如 127.0.0.1:8080），用于放在 Caddy / Nginx 后面；\
             直接对外请去掉 --plain-http 使用 HTTPS"
        );
    }
    let db = open_data_dir(paths)?;

    let public_url = match &options.public_url {
        Some(url) => Some(normalize_public_url(url)?),
        None => derive_public_url(options),
    };
    let (tls_config, pin) = prepare_tls(paths, options, public_url.as_deref())?;
    ensure_mail_db(paths, &db)?;

    // 记下来给 `pair` 命令拼链接。
    if let Some(url) = &public_url {
        db.set_meta(meta_key::PUBLIC_URL, Some(url))?;
    }
    db.set_meta(meta_key::TLS_MODE, Some(options.tls.meta_value()))?;
    db.set_meta(meta_key::TLS_PIN, pin.map(|pin| pin.to_string()).as_deref())?;
    let server_name = match options.server_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => {
            db.set_meta(meta_key::SERVER_NAME, Some(name))?;
            name.to_owned()
        }
        _ => db
            .meta(meta_key::SERVER_NAME)?
            .unwrap_or_else(default_server_name),
    };
    let stored_url = db.meta(meta_key::PUBLIC_URL)?;
    let epoch = db.server_epoch()?;

    let state = AppState::with_options(
        AppConfig {
            paths: paths.clone(),
            server_name: server_name.clone(),
            trust_forwarded: options.tls == TlsMode::PlainHttp,
        },
        db,
        options.service.clone(),
    )?;
    Ok(PreparedService {
        state,
        tls: tls_config,
        pin,
        public_url: stored_url,
        server_name,
        epoch,
    })
}

/// 运行服务直到收到退出信号。
pub fn serve(paths: &ServerPaths, options: ServeOptions) -> Result<()> {
    let PreparedService {
        state,
        tls,
        pin,
        public_url,
        server_name,
        epoch,
    } = prepare(paths, &options)?;

    log::info!("mail-server {} 启动", env!("CARGO_PKG_VERSION"));
    log::info!("数据目录：{}", paths.data_dir().display());
    log::info!("服务器名称：{server_name}；epoch：{epoch}");
    let scheme = if tls.is_some() { "https" } else { "http" };
    log::info!("监听：{scheme}://{}", options.listen);
    match &public_url {
        Some(url) => log::info!("客户端访问地址：{url}"),
        None => log::warn!(
            "还不知道客户端访问地址：配对前请加 --public-url 重启，或在 pair 时加 --public-url"
        ),
    }
    if let Some(pin) = &pin {
        log::info!("自签名证书指纹：{pin}");
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("mail-server")
        .build()
        .context("启动异步运行时失败")?;
    runtime.block_on(async move {
        let tcp = TcpListener::bind(options.listen)
            .await
            .with_context(|| format!("监听 {} 失败", options.listen))?;
        state.start_engine()?;
        run_on(tcp, state, tls, shutdown_signal()).await
    })
}

/// 在已绑定的端口上提供服务，`shutdown` 完成后不再接新连接，等进行中的请求处理完再返回。
///
/// 收到 `shutdown` 时先让挂着的长轮询立即返回；服务结束后停止同步引擎（如果启动过）。
pub async fn run_on(
    tcp: TcpListener,
    state: AppState,
    tls: Option<Arc<ServerConfig>>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let maintenance = tokio::spawn(maintenance(state.clone()));
    let housekeeping = tokio::spawn(housekeeping(state.clone()));
    let notify = state.clone();
    let shutdown = async move {
        shutdown.await;
        notify.begin_shutdown();
    };
    let app = api::router(state.clone()).into_make_service_with_connect_info::<PeerAddr>();
    let result = match tls {
        Some(config) => {
            axum::serve(TlsListener::new(tcp, config)?, app)
                .with_graceful_shutdown(shutdown)
                .await
        }
        None => axum::serve(tcp, app).with_graceful_shutdown(shutdown).await,
    };
    maintenance.abort();
    housekeeping.abort();
    state.stop_engine().await;
    result.context("HTTP 服务异常退出")
}

/// 打开数据目录：目录不存在就创建（Unix 下只有属主可访问），打开 `server.db`（不存在时创建、
/// 迁移并生成 `server_epoch`）。`serve` 与各管理命令共用，首次 `serve` 之前也能先管理账户和设备。
pub fn open_data_dir(paths: &ServerPaths) -> Result<ServerDb> {
    paths.ensure_data_dir()?;
    ServerDb::open(&paths.server_db())
}

/// 确保邮件数据 `mail.db` 存在，并按同步引擎启动时的同一套逻辑初始化（[`MailDb::init`]：
/// 变更日志、服务器事件表、变更序号从 1 起）。返回这次是否新建了 `mail.db`。
///
/// 新建（首次启动，或邮件数据被删掉重建）时先轮换 `server_epoch`：变更序号从头开始，让手里还有
/// 旧游标的客户端全量重同步，而不是把新库里同号的变更当成自己已经见过的。`serve` 与
/// `accounts import` 都经过这里，谁先建库结果都一样。
///
/// 重建（以前建过 `mail.db`，见 [`MAIL_DB_CREATED_KEY`]）时账户会按重新导入的顺序重新编号，
/// 按旧 id 记的东西都不能再用：清空原始邮件缓存（按账户 id 分目录），吊销限定了账户的设备、
/// 删掉限定了账户的配对码（[`ServerDb::revoke_account_scoped_grants`]），免得它们按旧 id 看到别人的邮件。
/// 这些都在新建 `mail.db` 之前做，中途退出的话下次启动会再做一遍。
pub fn ensure_mail_db(paths: &ServerPaths, db: &ServerDb) -> Result<bool> {
    let mail_db = paths.mail_db();
    if mail_db.exists() {
        // 老版本建的库没有这个记录：补上，之后它被删掉重建时才认得出是重建。
        if db.meta(MAIL_DB_CREATED_KEY)?.is_none() {
            db.set_meta(MAIL_DB_CREATED_KEY, Some(&crate::now_unix().to_string()))?;
        }
        return Ok(false);
    }
    let raw_cache = paths.raw_cache_dir();
    if raw_cache.exists() {
        std::fs::remove_dir_all(&raw_cache).with_context(|| {
            format!(
                "邮件数据重建，清空原始邮件缓存失败，请手动删除 {} 后再启动",
                raw_cache.display()
            )
        })?;
    }
    if db.meta(MAIL_DB_CREATED_KEY)?.is_some() {
        let revoked = db.revoke_account_scoped_grants(crate::now_unix())?;
        for device in &revoked {
            log::warn!(
                "邮件数据重建后账户 id 会重新分配，已吊销限定了账户的设备 {}（{}），需要重新配对",
                device.id,
                device.name
            );
        }
    }
    db.rotate_server_epoch()?;
    MailDb::new(mail_db).init()?;
    db.set_meta(MAIL_DB_CREATED_KEY, Some(&crate::now_unix().to_string()))?;
    Ok(true)
}

/// `server.db` 元数据：建过 `mail.db` 的时间。有它而 `mail.db` 不存在，说明邮件数据被删掉重建了。
pub const MAIL_DB_CREATED_KEY: &str = "mail_db_created_at";

/// 确保自签名证书存在：已有则原样沿用（指纹不变），没有则生成。返回指纹，以及这次是否新生成。
///
/// `listen`、`public_url` 只决定新证书里写的名称（见 [`certificate_names`]）；`serve` 与首次
/// `serve` 之前的 `pair` 共用，`pair` 先生成的证书之后由 `serve` 原样沿用。
pub fn ensure_self_signed_cert(
    paths: &ServerPaths,
    listen: Option<SocketAddr>,
    public_url: Option<&str>,
) -> Result<(CertPin, bool)> {
    let cert_path = paths.self_signed_cert();
    let key_path = paths.self_signed_key();
    let names = certificate_names(listen, public_url);
    let (pin, created) = tls::ensure_self_signed(&cert_path, &key_path, &names)?;
    if created {
        log::info!(
            "已生成自签名证书：{}（名称：{}）",
            cert_path.display(),
            names.join("、")
        );
    }
    Ok((pin, created))
}

/// 配对链接里的证书指纹，按 `serve` 记下的 TLS 方式（[`meta_key::TLS_MODE`]）决定：
///
/// - 自带证书或明文 HTTP（由反向代理提供 HTTPS）：不带指纹，客户端按公共 CA 校验；
/// - 自签名证书：用 `serve` 记下的指纹（与运行中的服务加载的证书一致）；
/// - 还没 `serve` 过：按 `serve` 默认的自签名方式，用数据目录里的自签名证书的指纹，证书还没有时
///   按 `serve` 的同一套逻辑先生成，之后 `serve` 原样沿用，指纹不变。
///
/// 返回指纹，以及这次是否新生成了证书。
pub fn pairing_pin(
    paths: &ServerPaths,
    db: &ServerDb,
    public_url: &str,
) -> Result<(Option<CertPin>, bool)> {
    match db.meta(meta_key::TLS_MODE)?.as_deref() {
        Some(TLS_MODE_PROVIDED | TLS_MODE_PLAIN_HTTP) => return Ok((None, false)),
        Some(_) => {
            if let Some(text) = db.meta(meta_key::TLS_PIN)? {
                let pin = CertPin::parse(&text)
                    .context("server.db 里记的证书指纹无效，请重启一次 serve")?;
                return Ok((Some(pin), false));
            }
        }
        None => {}
    }
    let (pin, created) = ensure_self_signed_cert(paths, None, Some(public_url))?;
    db.set_meta(meta_key::TLS_PIN, Some(&pin.to_string()))?;
    Ok((Some(pin), created))
}

fn prepare_tls(
    paths: &ServerPaths,
    options: &ServeOptions,
    public_url: Option<&str>,
) -> Result<(Option<Arc<ServerConfig>>, Option<CertPin>)> {
    match &options.tls {
        TlsMode::PlainHttp => Ok((None, None)),
        TlsMode::Provided { cert, key } => {
            let (chain, key) = tls::load_pem_files(cert, key)?;
            Ok((Some(tls::server_config(chain, key)?), None))
        }
        TlsMode::SelfSigned => {
            let (pin, _) = ensure_self_signed_cert(paths, Some(options.listen), public_url)?;
            let (chain, key) =
                tls::load_pem_files(&paths.self_signed_cert(), &paths.self_signed_key())?;
            Ok((Some(tls::server_config(chain, key)?), Some(pin)))
        }
    }
}

/// 自签名证书里写的名称：本机名称、监听地址（知道时）、对外地址的主机名。
/// 客户端靠指纹校验，不靠名称；写上只是方便浏览器等工具排查。
fn certificate_names(listen: Option<SocketAddr>, public_url: Option<&str>) -> Vec<String> {
    let mut names = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    if let Some(listen) = listen
        && !listen.ip().is_unspecified()
    {
        names.push(listen.ip().to_string());
    }
    if let Some(host) = public_url
        .and_then(|url| url::Url::parse(url).ok())
        .and_then(|url| {
            url.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_owned())
        })
    {
        names.push(host);
    }
    let mut seen = std::collections::HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

/// 规整 `--public-url`：与客户端解析配对链接用同一套规则（`pair_link::normalize_base_url`），
/// 服务器记下的地址写进链接后客户端一定认。
pub fn normalize_public_url(raw: &str) -> Result<String> {
    normalize_base_url(raw).with_context(|| format!("--public-url 无效：{}", raw.trim()))
}

/// 没给 `--public-url` 时按监听地址推断；监听 0.0.0.0 / :: 或明文 HTTP 时推断不出。
fn derive_public_url(options: &ServeOptions) -> Option<String> {
    if options.tls == TlsMode::PlainHttp || options.listen.ip().is_unspecified() {
        return None;
    }
    Some(format!("https://{}", options.listen))
}

/// 默认服务器名称：主机名，取不到时用 `mail-server`。
fn default_server_name() -> String {
    let from_env = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|key| std::env::var(key).ok());
    let from_file = || {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
    };
    from_env
        .or_else(from_file)
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "mail-server".to_owned())
}

/// 等 Ctrl+C 或 SIGTERM（systemd 停止服务时发送）。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            log::warn!("监听 Ctrl+C 失败：{err}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                log::warn!("监听 SIGTERM 失败：{err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    log::info!("收到退出信号，等进行中的请求处理完后退出");
}

/// 定期清理：变更日志与服务器事件、过期配对码、旧幂等记录、限流计数、写操作跟踪记录。
async fn maintenance(state: AppState) {
    let mut ticker = tokio::time::interval(MAINTENANCE_INTERVAL);
    loop {
        ticker.tick().await;
        let now = crate::now_unix();
        let purged = state
            .with_db(move |db| {
                let codes = db.purge_expired_pairing_codes(now)?;
                let records = db.purge_idempotency(now - IDEMPOTENCY_RETENTION_SECS)?;
                Ok((codes, records))
            })
            .await;
        // 出错时 ApiError::internal 已写过日志。
        if let Ok((codes, records)) = purged
            && codes + records > 0
        {
            log::debug!("已清理 {codes} 个过期配对码、{records} 条旧幂等记录");
        }
        let pruned = state
            .with_mail_blocking_existing(move |store| {
                let changes =
                    store.prune_change_log(now - CHANGE_LOG_RETENTION_SECS, CHANGE_LOG_MAX_ROWS)?;
                let events = store.prune_server_events(SERVER_EVENTS_MAX_ROWS)?;
                Ok((changes, events))
            })
            .await;
        match pruned {
            Ok(Some((changes, events))) if changes + events > 0 => {
                log::debug!("已裁剪 {changes} 条变更日志、{events} 条服务器事件");
            }
            Ok(_) => {}
            Err(err) => log::warn!("裁剪变更日志失败：{err:#}"),
        }
        state.pair_limiter.prune();
        state.auth_limiter.prune();
        state.ops.prune();
    }
}

/// 高频后台任务：核对账户与凭据文件、关闭空闲 IMAP 连接、定期同步非收件箱文件夹。
async fn housekeeping(state: AppState) {
    let period = state
        .options
        .account_scan_interval
        .max(Duration::from_millis(100));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_sweep = Instant::now();
    loop {
        ticker.tick().await;
        engine::scan_accounts(&state).await;
        state.imap.close_idle().await;
        if let Some(every) = state.options.folder_sweep_interval
            && last_sweep.elapsed() >= every
        {
            last_sweep = Instant::now();
            engine::sweep_folders(&state).await;
        }
    }
}

/// 监听地址是否只对本机开放（`--plain-http` 用）。
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 首次建 `mail.db` 不动设备；邮件数据被删掉重建时清空原始邮件缓存、吊销限定了账户的设备、
    /// 删掉限定了账户的配对码（账户 id 会被重新分配），不限账户的设备和配对码保留。
    /// 老版本建的库没有记录，启动时补记，之后的重建照样认得出。
    #[test]
    fn rebuilding_mail_db_drops_grants_by_old_account_ids() {
        use crate::db::{NewDevice, PairingGrant};
        use mail_core::relay::proto::Scope;

        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path().join("data"));
        let mut db = open_data_dir(&paths).unwrap();
        let add_device = |db: &mut ServerDb, id: &str, accounts: Option<Vec<i64>>| {
            let code = [id.as_bytes()[0]; 32];
            let grant = PairingGrant {
                device_name: id.into(),
                scopes: vec![Scope::Read],
                allowed_accounts: accounts,
            };
            db.insert_pairing_code(&code, &grant, 0, i64::MAX).unwrap();
            let token = [id.as_bytes()[0].wrapping_add(1); 32];
            db.redeem_pairing_code(
                &code,
                &NewDevice {
                    id,
                    requested_name: "",
                    platform: "test",
                    token_hash: &token,
                },
                1,
            )
            .unwrap()
            .unwrap();
        };
        let revoked =
            |db: &ServerDb, id: &str| db.device(id).unwrap().unwrap().revoked_at.is_some();

        // 首次建库之前配对的限定设备：不受影响。
        add_device(&mut db, "a", Some(vec![1]));
        assert!(ensure_mail_db(&paths, &db).unwrap());
        assert!(!revoked(&db, "a"), "首次建库不是重建，不吊销");
        assert!(!ensure_mail_db(&paths, &db).unwrap());

        add_device(&mut db, "b", None);
        let pending_scoped = PairingGrant {
            device_name: "待配对".into(),
            scopes: vec![Scope::Read],
            allowed_accounts: Some(vec![2]),
        };
        db.insert_pairing_code(&[9; 32], &pending_scoped, 0, i64::MAX)
            .unwrap();
        let pending_all = PairingGrant {
            allowed_accounts: None,
            ..pending_scoped.clone()
        };
        db.insert_pairing_code(&[8; 32], &pending_all, 0, i64::MAX)
            .unwrap();
        let cached = paths.raw_cache_dir().join("1");
        std::fs::create_dir_all(&cached).unwrap();
        std::fs::write(cached.join("x.eml"), b"alice").unwrap();
        let epoch = db.server_epoch().unwrap();

        // 删掉邮件数据后重建。
        std::fs::remove_file(paths.mail_db()).unwrap();
        assert!(ensure_mail_db(&paths, &db).unwrap());
        assert!(revoked(&db, "a"), "限定了账户的设备应被吊销");
        assert!(!revoked(&db, "b"), "不限账户的设备保留");
        assert!(!paths.raw_cache_dir().exists(), "原始邮件缓存应清空");
        assert_ne!(db.server_epoch().unwrap(), epoch);
        let redeem = |db: &mut ServerDb, code: [u8; 32], id: &str| {
            db.redeem_pairing_code(
                &code,
                &NewDevice {
                    id,
                    requested_name: "",
                    platform: "test",
                    token_hash: &[code[0].wrapping_add(100); 32],
                },
                2,
            )
            .unwrap()
        };
        assert!(
            redeem(&mut db, [9; 32], "c").is_none(),
            "限定了账户的配对码应作废"
        );
        assert!(
            redeem(&mut db, [8; 32], "e").is_some(),
            "不限账户的配对码保留"
        );

        // 老版本建的库（没有记录）：启动时补记，之后删掉重建照样吊销。
        add_device(&mut db, "d", Some(vec![3]));
        db.set_meta(MAIL_DB_CREATED_KEY, None).unwrap();
        assert!(!ensure_mail_db(&paths, &db).unwrap());
        assert!(db.meta(MAIL_DB_CREATED_KEY).unwrap().is_some());
        std::fs::remove_file(paths.mail_db()).unwrap();
        assert!(ensure_mail_db(&paths, &db).unwrap());
        assert!(revoked(&db, "d"));
    }

    /// 规则与客户端解析配对链接一致：https（回环地址可 http），可带反向代理的路径前缀。
    #[test]
    fn public_url_follows_client_rules() {
        assert_eq!(
            normalize_public_url("https://1.2.3.4:8443/").unwrap(),
            "https://1.2.3.4:8443"
        );
        assert_eq!(
            normalize_public_url(" https://Mail.Example.com ").unwrap(),
            "https://mail.example.com"
        );
        assert_eq!(
            normalize_public_url("https://[2001:db8::1]:8443").unwrap(),
            "https://[2001:db8::1]:8443"
        );
        assert_eq!(
            normalize_public_url("1.2.3.4:8443").unwrap(),
            "https://1.2.3.4:8443"
        );
        assert_eq!(
            normalize_public_url("https://example.com/mail/").unwrap(),
            "https://example.com/mail"
        );
        assert!(normalize_public_url("http://1.2.3.4:8443").is_err());
        assert!(normalize_public_url("https://host/?a=1").is_err());
        assert!(normalize_public_url("ftp://host").is_err());
    }

    #[test]
    fn public_url_is_derived_only_from_specific_listen_address() {
        let mut options = ServeOptions {
            listen: "0.0.0.0:8443".parse().unwrap(),
            public_url: None,
            tls: TlsMode::SelfSigned,
            server_name: None,
            service: ServiceOptions::default(),
        };
        assert_eq!(derive_public_url(&options), None);
        options.listen = "198.51.100.3:8443".parse().unwrap();
        assert_eq!(
            derive_public_url(&options).as_deref(),
            Some("https://198.51.100.3:8443")
        );
        options.tls = TlsMode::PlainHttp;
        assert_eq!(derive_public_url(&options), None);
    }

    #[test]
    fn certificate_names_cover_listen_and_public_host() {
        let names = certificate_names(
            Some("198.51.100.3:8443".parse().unwrap()),
            Some("https://[2001:db8::1]:8443"),
        );
        assert_eq!(
            names,
            [
                "localhost",
                "127.0.0.1",
                "::1",
                "198.51.100.3",
                "2001:db8::1"
            ]
        );
        let names = certificate_names(Some("127.0.0.1:8443".parse().unwrap()), None);
        assert_eq!(names, ["localhost", "127.0.0.1", "::1"]);
        // 首次 serve 之前由 pair 生成：还不知道监听地址。
        let names = certificate_names(None, Some("https://mail.example.com:8443"));
        assert_eq!(names, ["localhost", "127.0.0.1", "::1", "mail.example.com"]);
    }

    #[test]
    fn plain_http_refuses_public_listen_address() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path());
        let err = serve(
            &paths,
            ServeOptions {
                listen: "0.0.0.0:8080".parse().unwrap(),
                public_url: None,
                tls: TlsMode::PlainHttp,
                server_name: None,
                service: ServiceOptions::default(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("回环地址"));
        assert!(is_loopback("::ffff:127.0.0.1".parse().unwrap()));
    }
}
