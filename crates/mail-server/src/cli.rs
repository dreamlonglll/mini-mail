//! 命令行：`serve`、`pair`、`devices list|revoke`、`accounts list|import|remove`。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use mail_core::model::{AccountId, AuthMethod};
use mail_core::relay::proto::{AccountBundle, DeviceInfo, Scope, Secret};
use mail_core::store::Store;
use mail_core::tls::CertPin;
use zeroize::Zeroizing;

use crate::account_admin;
use crate::api::{DEFAULT_INITIAL_FETCH, ServiceOptions};
use crate::db::{PairingGrant, ServerDb, meta_key};
use crate::pairing;
use crate::paths::{DEFAULT_DATA_DIR, ServerPaths};
use crate::server::{self, ServeOptions, TlsMode};

/// mini-mail 邮件中转服务：常驻收信，经 HTTPS 给桌面端和手机端提供接口。
#[derive(Debug, Parser)]
#[command(name = "mail-server", version)]
pub struct Cli {
    /// 数据目录（mail.db、server.db、vault.bin、tls/）
    #[arg(
        long,
        global = true,
        env = "MAIL_SERVER_DATA_DIR",
        default_value = DEFAULT_DATA_DIR,
        value_name = "目录"
    )]
    pub data_dir: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 启动服务
    Serve(ServeArgs),
    /// 生成一次性配对码和配对链接，并在终端打印二维码
    Pair(PairArgs),
    /// 管理已配对的设备
    #[command(subcommand)]
    Devices(DevicesCommand),
    /// 管理服务器上的邮箱账户
    #[command(subcommand)]
    Accounts(AccountsCommand),
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// 监听地址
    #[arg(long, default_value = "0.0.0.0:8443", value_name = "地址:端口")]
    pub listen: SocketAddr,

    /// 客户端访问的地址，例如 https://1.2.3.4:8443，写进配对链接
    #[arg(long, value_name = "URL")]
    pub public_url: Option<String>,

    /// 自带证书（PEM，可含中间证书）；不带时使用自签名证书
    #[arg(
        long,
        value_name = "文件",
        requires = "tls_key",
        conflicts_with = "plain_http"
    )]
    pub tls_cert: Option<PathBuf>,

    /// 自带证书的私钥（PEM）
    #[arg(
        long,
        value_name = "文件",
        requires = "tls_cert",
        conflicts_with = "plain_http"
    )]
    pub tls_key: Option<PathBuf>,

    /// 不加密，只用于放在 Caddy / Nginx 后面，此时只能监听回环地址
    #[arg(long)]
    pub plain_http: bool,

    /// 服务器名称，客户端显示用（默认沿用上次的，没有则取主机名）
    #[arg(long, value_name = "名称")]
    pub name: Option<String>,

    /// 首次同步每个文件夹最多拉取多少封信头。桌面端默认 100；服务器常驻，多拉一些，
    /// 手机首屏和往前翻的前几页可以直接从服务器本地返回，不必每页现场回源邮箱
    #[arg(
        long,
        default_value_t = DEFAULT_INITIAL_FETCH as u32,
        value_parser = clap::value_parser!(u32).range(1..=10_000),
        value_name = "封数"
    )]
    pub initial_fetch: u32,

    /// 原始邮件磁盘缓存上限（MB），0 表示不缓存
    #[arg(
        long,
        default_value_t = 512,
        value_parser = clap::value_parser!(u64).range(0..=1_048_576),
        value_name = "MB"
    )]
    pub raw_cache_mb: u64,

    /// 每隔多少分钟同步一次收件箱以外、已经同步过的文件夹（收件箱实时推送）；0 表示不定期同步
    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(0..=10_080),
        value_name = "分钟"
    )]
    pub folder_sync_minutes: u64,
}

#[derive(Debug, Args)]
pub struct PairArgs {
    /// 设备名，显示在设备列表里
    #[arg(long, value_name = "设备名")]
    pub name: String,

    /// 授予的权限，逗号分隔：read、write、send、admin
    #[arg(long, value_delimiter = ',', required = true, value_name = "权限")]
    pub scopes: Vec<Scope>,

    /// 只允许访问这些账户（逗号分隔的账户 id）；不给时可访问全部账户
    #[arg(long, value_delimiter = ',', value_name = "账户 id")]
    pub accounts: Option<Vec<AccountId>>,

    /// 配对码有效期，例如 30s、10m、1h
    #[arg(long, default_value = "10m", value_parser = pairing::parse_ttl, value_name = "时长")]
    pub ttl: Duration,

    /// 客户端访问的地址；不给时用 serve 记下的地址
    #[arg(long, value_name = "URL")]
    pub public_url: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum DevicesCommand {
    /// 列出全部设备（含已吊销的）
    List,
    /// 吊销设备，令牌立即失效
    Revoke {
        /// 设备 id（见 devices list）
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// 列出服务器上的账户
    List,
    /// 从账户导入包（桌面端「账号导入导出」导出的 JSON，须带凭据）导入账户；
    /// 已有同一邮箱时更新它的配置和凭据
    Import {
        /// 账户导入包（JSON）
        file: PathBuf,
    },
    /// 移除账户及其本地邮件数据和凭据
    Remove {
        /// 账户 id（见 accounts list）
        id: AccountId,
    },
}

/// 执行命令。
pub fn run(cli: Cli) -> Result<()> {
    let paths = ServerPaths::new(&cli.data_dir);
    match cli.command {
        Command::Serve(args) => server::serve(&paths, serve_options(args)),
        Command::Pair(args) => pair(&paths, args),
        Command::Devices(DevicesCommand::List) => list_devices(&paths),
        Command::Devices(DevicesCommand::Revoke { id }) => revoke_device(&paths, &id),
        Command::Accounts(AccountsCommand::List) => list_accounts(&paths),
        Command::Accounts(AccountsCommand::Import { file }) => import_accounts(&paths, &file),
        Command::Accounts(AccountsCommand::Remove { id }) => remove_account(&paths, id),
    }
}

fn serve_options(args: ServeArgs) -> ServeOptions {
    let tls = match (args.plain_http, args.tls_cert, args.tls_key) {
        (true, _, _) => TlsMode::PlainHttp,
        (false, Some(cert), Some(key)) => TlsMode::Provided { cert, key },
        _ => TlsMode::SelfSigned,
    };
    let mut service = ServiceOptions::default();
    service.sync.initial_fetch_limit = args.initial_fetch as usize;
    service.raw_cache_bytes = args.raw_cache_mb.saturating_mul(1024 * 1024);
    service.folder_sweep_interval =
        (args.folder_sync_minutes > 0).then(|| Duration::from_secs(args.folder_sync_minutes * 60));
    ServeOptions {
        listen: args.listen,
        public_url: args.public_url,
        tls,
        server_name: args.name,
        service,
    }
}

/// 打开数据目录和 `server.db`，与 `serve` 同一套初始化（见 [`server::open_data_dir`]）：
/// 首次 `serve` 之前也能用，目录不存在就创建。这次新建的就提示一下，`--data-dir` 写错时一眼能看出来。
fn open_data_dir(paths: &ServerPaths) -> Result<ServerDb> {
    let existed = paths.server_db().exists();
    let db = server::open_data_dir(paths)?;
    if !existed {
        eprintln!("提示：已初始化数据目录 {}", paths.data_dir().display());
    }
    Ok(db)
}

/// `pair` 签发的配对码与配对链接。
#[derive(Debug)]
pub struct IssuedPairing {
    pub grant: PairingGrant,
    pub code: Secret,
    /// Unix 秒（UTC）。
    pub expires_at: i64,
    pub public_url: String,
    /// 自签名证书的指纹；自带证书或明文 HTTP 时没有。
    pub pin: Option<CertPin>,
    /// 这次是否新生成了自签名证书（首次 `serve` 之前配对）。
    pub cert_created: bool,
    pub link: String,
}

/// `pair` 的主体：签发配对码、拼好配对链接（不打印）。
///
/// 首次 `serve` 之前也能用：数据目录和 `server.db` 按 `serve` 的同一套逻辑初始化；还不知道客户端
/// 访问地址时必须给 `--public-url`，第一次给的会记下来，之后的 `serve`、`pair` 沿用；
/// 证书指纹见 [`server::pairing_pin`]（还没有自签名证书时按 `serve` 的同一套逻辑先生成）。
pub fn issue_pairing(paths: &ServerPaths, args: PairArgs) -> Result<IssuedPairing> {
    let db = open_data_dir(paths)?;
    let stored_url = db.meta(meta_key::PUBLIC_URL)?;
    let public_url = match &args.public_url {
        Some(url) => {
            let url = server::normalize_public_url(url)?;
            if stored_url.is_none() {
                db.set_meta(meta_key::PUBLIC_URL, Some(&url))?;
            }
            url
        }
        None => stored_url.context(
            "还不知道客户端访问地址：请加 --public-url，写客户端连服务器用的地址，\
             例如 --public-url https://1.2.3.4:8443（或先用 serve --public-url 启动一次）",
        )?,
    };

    let mut scopes = args.scopes;
    scopes.sort();
    scopes.dedup();
    let allowed_accounts = args.accounts.map(|mut ids| {
        ids.sort_unstable();
        ids.dedup();
        ids
    });
    if let Some(ids) = &allowed_accounts {
        warn_unknown_accounts(paths, ids);
    }
    let grant = PairingGrant {
        device_name: args.name.trim().to_owned(),
        scopes,
        allowed_accounts,
    };
    let (pin, cert_created) = server::pairing_pin(paths, &db, &public_url)?;
    let issued = pairing::issue_code(&db, &grant, args.ttl, crate::now_unix())?;
    let link = pairing::pairing_link(&public_url, &issued.code, pin)?;
    Ok(IssuedPairing {
        grant,
        code: issued.code,
        expires_at: issued.expires_at,
        public_url,
        pin,
        cert_created,
        link,
    })
}

fn pair(paths: &ServerPaths, args: PairArgs) -> Result<()> {
    let issued = issue_pairing(paths, args)?;
    if issued.cert_created {
        println!(
            "已生成自签名证书：{}。serve 默认沿用这张证书；如果改用 --tls-cert 或 --plain-http 启动，\
             这个配对码里的证书指纹对不上，需要在 serve 启动后重新生成配对码。",
            paths.self_signed_cert().display()
        );
        println!();
    }
    print!("{}", pairing_summary(&issued)?);
    Ok(())
}

/// `pair` 的输出：配对码（12 位，4 位一组）、授予的内容、配对链接和二维码。
///
/// 配对链接单独占一行、原样输出（`scripts/e2e/wsl-up.sh` 按 `minimail://pair?` 抓取）。
fn pairing_summary(issued: &IssuedPairing) -> Result<String> {
    use std::fmt::Write as _;

    let mut out = String::new();
    writeln!(
        out,
        "已为「{}」生成配对码（{} 前有效，只能使用一次）：",
        issued.grant.device_name,
        format_time(issued.expires_at)
    )?;
    writeln!(out)?;
    writeln!(out, "    {}", issued.code.expose())?;
    writeln!(out)?;
    writeln!(
        out,
        "手动输入时不区分大小写，连字符可省略。服务器上配对码输错太多次时会作废全部未使用的配对码，届时请重新生成。"
    )?;
    writeln!(out)?;
    writeln!(out, "权限：{}", Scope::join_list(&issued.grant.scopes))?;
    writeln!(
        out,
        "账户：{}",
        describe_accounts(issued.grant.allowed_accounts.as_deref())
    )?;
    writeln!(out, "服务器：{}", issued.public_url)?;
    match &issued.pin {
        Some(pin) => writeln!(out, "证书指纹：{pin}")?,
        None => writeln!(out, "证书：按公共 CA 校验")?,
    }
    writeln!(out)?;
    writeln!(out, "配对链接（桌面端粘贴，或手机扫下方二维码）：")?;
    writeln!(out, "{}", issued.link)?;
    writeln!(out)?;
    writeln!(out, "{}", pairing::render_qr(&issued.link)?)?;
    Ok(out)
}

/// 指定了 mail.db 里没有的账户时提醒一下（允许先配对、后导入账户）。
fn warn_unknown_accounts(paths: &ServerPaths, ids: &[AccountId]) {
    let mail_db = paths.mail_db();
    let known: Vec<AccountId> = if mail_db.exists() {
        match Store::open(&mail_db).and_then(|store| store.list_accounts()) {
            Ok(accounts) => accounts.iter().map(|a| a.id).collect(),
            Err(err) => {
                eprintln!("提示：读取账户列表失败（{err:#}），没有核对账户 id");
                return;
            }
        }
    } else {
        Vec::new()
    };
    let unknown: Vec<String> = ids
        .iter()
        .filter(|id| !known.contains(id))
        .map(ToString::to_string)
        .collect();
    if !unknown.is_empty() {
        eprintln!(
            "提示：服务器上还没有账户 {}，导入后该设备才能看到",
            unknown.join("、")
        );
    }
}

fn list_devices(paths: &ServerPaths) -> Result<()> {
    let db = open_data_dir(paths)?;
    let devices = db.list_devices()?;
    if devices.is_empty() {
        println!("还没有已配对的设备。用 mail-server pair 生成配对码。");
        return Ok(());
    }
    for device in &devices {
        print_device(device);
    }
    Ok(())
}

fn print_device(device: &DeviceInfo) {
    let platform = if device.platform.is_empty() {
        String::new()
    } else {
        format!("（{}）", device.platform)
    };
    println!("{}  {}{platform}", device.id, device.name);
    println!(
        "    权限：{}    账户：{}",
        Scope::join_list(&device.scopes),
        describe_accounts(device.allowed_accounts.as_deref())
    );
    let last_seen = device
        .last_seen_at
        .map(format_time)
        .unwrap_or_else(|| "从未".to_owned());
    let status = match device.revoked_at {
        Some(at) => format!("已吊销（{}）", format_time(at)),
        None => "正常".to_owned(),
    };
    println!(
        "    配对：{}    最近使用：{last_seen}    状态：{status}",
        format_time(device.created_at)
    );
}

fn revoke_device(paths: &ServerPaths, id: &str) -> Result<()> {
    let db = open_data_dir(paths)?;
    let device = db
        .revoke_device(id.trim(), crate::now_unix())?
        .with_context(|| format!("设备 {id} 不存在（用 devices list 查看）"))?;
    println!(
        "已吊销设备 {}（{}），它的令牌立即失效。",
        device.id, device.name
    );
    Ok(())
}

/// `accounts list`：只读，`mail.db` 还不存在（还没导入过账户）时不创建。
fn list_accounts(paths: &ServerPaths) -> Result<()> {
    open_data_dir(paths)?;
    let mail_db = paths.mail_db();
    if !mail_db.exists() {
        println!("服务器上还没有账户。");
        return Ok(());
    }
    let accounts = Store::open(&mail_db)?.list_accounts()?;
    if accounts.is_empty() {
        println!("服务器上还没有账户。");
        return Ok(());
    }
    for account in &accounts {
        let auth = match account.auth {
            AuthMethod::Password => "密码 / 授权码".to_owned(),
            AuthMethod::OAuth2(provider) => format!("OAuth2（{provider:?}）"),
        };
        println!(
            "{}  {}  {}",
            account.id,
            account.email,
            account.display_name.trim()
        );
        println!(
            "    收信：{}:{}    发信：{}:{}    登录方式：{auth}",
            account.imap.host, account.imap.port, account.smtp.host, account.smtp.port
        );
    }
    Ok(())
}

/// 运行中的服务发现账户变化后自动重新加载，这里提示一下需要等多久。
const RELOAD_HINT: &str = "提示：正在运行的服务会在 30 秒内自动发现这一变化并重新加载账户；服务没在运行时，下次启动生效。";

/// `accounts import`：直接写 `mail.db` 和 vault。
///
/// 首次 `serve` 之前也能用：数据目录、`server.db`、`mail.db` 按 `serve` 的同一套逻辑初始化
/// （[`server::open_data_dir`]、[`server::ensure_mail_db`]：新建 `mail.db` 时轮换 epoch、启用变更日志），
/// 之后 `serve` 原样接着用。
///
/// 服务可能正在运行，直接写是安全的：`mail.db` 是 WAL 模式加忙等待，与服务的连接互不破坏；
/// vault 写入时加文件锁并在锁内重读合并，不会覆盖服务同时刷新的 OAuth2 令牌。
/// 运行中的服务每 30 秒核对一次账户列表和凭据文件，发现变化后让同步引擎重新加载。
fn import_accounts(paths: &ServerPaths, file: &Path) -> Result<()> {
    // 先读、校验导入包：导入包有问题时不动数据目录。
    let json = Zeroizing::new(
        std::fs::read_to_string(file)
            .with_context(|| format!("读取账户导入包失败：{}", file.display()))?,
    );
    let bundle = AccountBundle::from_json(&json).map_err(|err| anyhow!("{err}"))?;
    account_admin::check_bundle(&bundle).map_err(|message| anyhow!(message))?;
    let db = open_data_dir(paths)?;
    server::ensure_mail_db(paths, &db)?;
    let mut store = Store::open(paths.mail_db())?;
    let imported = account_admin::import_bundle(&mut store, &paths.vault(), &bundle)?;
    for result in &imported {
        println!(
            "{}账户 {}（id {}）",
            if result.replaced {
                "已更新"
            } else {
                "已导入"
            },
            result.account.email,
            result.account.id
        );
    }
    println!("{RELOAD_HINT}");
    Ok(())
}

/// `accounts remove`：直接删 `mail.db` 里的账户和 vault 里的凭据，原因同 [`import_accounts`]。
/// 原始邮件缓存由运行中的服务在发现账户被移除后清理（服务没在运行时，下次启动后清理）。
fn remove_account(paths: &ServerPaths, id: AccountId) -> Result<()> {
    open_data_dir(paths)?;
    let mail_db = paths.mail_db();
    if !mail_db.exists() {
        bail!("账户 {id} 不存在：服务器上还没有账户");
    }
    let mut store = Store::open(&mail_db)?;
    let account = account_admin::remove_account(&mut store, &paths.vault(), id)?
        .with_context(|| format!("账户 {id} 不存在（用 accounts list 查看）"))?;
    // 服务没在运行时也把原始邮件缓存清掉。
    let cache = paths.raw_cache_dir().join(id.to_string());
    if cache.exists()
        && let Err(err) = std::fs::remove_dir_all(&cache)
    {
        eprintln!(
            "提示：删除原始邮件缓存失败（{err}），可手动删除 {}",
            cache.display()
        );
    }
    println!(
        "已移除账户 {}（id {}）及其邮件数据和凭据。",
        account.email, account.id
    );
    println!("{RELOAD_HINT}");
    Ok(())
}

fn describe_accounts(accounts: Option<&[AccountId]>) -> String {
    match accounts {
        None => "全部".to_owned(),
        Some([]) => "无".to_owned(),
        Some(ids) => ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// 本地时间 `YYYY-MM-DD HH:MM`。
fn format_time(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| unix.to_string())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    use mail_core::relay::pair_link::PairLink;

    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn pair_arguments_parse() {
        let cli = Cli::try_parse_from([
            "mail-server",
            "--data-dir",
            "/tmp/ms",
            "pair",
            "--name",
            "我的手机",
            "--scopes",
            "read,write,send",
            "--accounts",
            "1,2",
            "--ttl",
            "5m",
        ])
        .unwrap();
        assert_eq!(cli.data_dir, PathBuf::from("/tmp/ms"));
        let Command::Pair(args) = cli.command else {
            panic!("应解析为 pair");
        };
        assert_eq!(args.scopes, vec![Scope::Read, Scope::Write, Scope::Send]);
        assert_eq!(args.accounts, Some(vec![1, 2]));
        assert_eq!(args.ttl, Duration::from_secs(300));

        assert!(
            Cli::try_parse_from(["mail-server", "pair", "--name", "x", "--scopes", "root"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["mail-server", "pair", "--name", "x"]).is_err());
    }

    #[test]
    fn serve_arguments_pick_tls_mode() {
        let parse = |args: &[&str]| {
            let mut full = vec!["mail-server", "serve"];
            full.extend_from_slice(args);
            match Cli::try_parse_from(full).map(|cli| cli.command) {
                Ok(Command::Serve(args)) => Ok(serve_options(args).tls),
                Ok(_) => panic!("应解析为 serve"),
                Err(err) => Err(err),
            }
        };
        assert_eq!(parse(&[]).unwrap(), TlsMode::SelfSigned);
        assert_eq!(
            parse(&["--plain-http", "--listen", "127.0.0.1:8080"]).unwrap(),
            TlsMode::PlainHttp
        );
        assert_eq!(
            parse(&["--tls-cert", "c.pem", "--tls-key", "k.pem"]).unwrap(),
            TlsMode::Provided {
                cert: "c.pem".into(),
                key: "k.pem".into()
            }
        );
        assert!(parse(&["--tls-cert", "c.pem"]).is_err());
        assert!(parse(&["--plain-http", "--tls-cert", "c.pem", "--tls-key", "k.pem"]).is_err());
    }

    fn pair_args(extra: &[&str]) -> PairArgs {
        let mut argv = vec![
            "mail-server",
            "pair",
            "--name",
            "我的手机",
            "--scopes",
            "read,write",
        ];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Pair(args) => args,
            _ => panic!("应解析为 pair"),
        }
    }

    fn serve_options_for_test(tls: TlsMode) -> ServeOptions {
        ServeOptions {
            listen: "0.0.0.0:8443".parse().unwrap(),
            public_url: None,
            tls,
            server_name: None,
            service: ServiceOptions::default(),
        }
    }

    /// 首次 serve 之前（数据目录还不存在）管理命令也能用：按 serve 的规则初始化数据目录和 server.db。
    #[test]
    fn management_commands_work_before_first_serve() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path().join("data"));
        list_devices(&paths).unwrap();
        assert!(
            paths.server_db().exists(),
            "应按 serve 的规则建好 server.db"
        );
        ServerDb::open(&paths.server_db())
            .unwrap()
            .server_epoch()
            .unwrap();
        assert!(revoke_device(&paths, "missing").is_err());
        list_accounts(&paths).unwrap();
        assert!(!paths.mail_db().exists(), "accounts list 不应新建 mail.db");
        let err = remove_account(&paths, 1).unwrap_err();
        assert!(err.to_string().contains("不存在"), "{err:#}");
        assert!(
            !paths.mail_db().exists(),
            "accounts remove 不应新建 mail.db"
        );
    }

    /// 首次 serve 之前配对：没有访问地址时报错；有了就按 serve 的规则生成自签名证书、记下地址，
    /// 之后 serve 原样沿用这张证书（指纹不变）和地址；改用自带证书后配对链接不再带指纹。
    #[test]
    fn pair_before_first_serve_creates_cert_that_serve_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path().join("data"));

        let err = issue_pairing(&paths, pair_args(&[])).unwrap_err();
        assert!(err.to_string().contains("--public-url"), "{err:#}");
        assert!(!paths.self_signed_cert().exists());

        let first = issue_pairing(
            &paths,
            pair_args(&["--public-url", "https://127.0.0.1:8443/"]),
        )
        .unwrap();
        assert!(first.cert_created);
        assert_eq!(first.public_url, "https://127.0.0.1:8443");
        let pin = first.pin.expect("自签名证书的配对链接应带指纹");
        let link = PairLink::parse(&first.link).unwrap();
        assert_eq!(link.base_url, "https://127.0.0.1:8443");
        assert_eq!(link.pin, Some(pin));

        // 再生成一个：沿用记下的地址和同一张证书。
        let second = issue_pairing(&paths, pair_args(&[])).unwrap();
        assert!(!second.cert_created);
        assert_eq!(second.public_url, first.public_url);
        assert_eq!(second.pin, Some(pin));

        // serve（监听 0.0.0.0 推断不出地址）：沿用证书和记下的地址。
        let prepared =
            server::prepare(&paths, &serve_options_for_test(TlsMode::SelfSigned)).unwrap();
        assert_eq!(prepared.pin, Some(pin), "serve 应沿用 pair 生成的证书");
        assert_eq!(
            prepared.public_url.as_deref(),
            Some("https://127.0.0.1:8443")
        );
        drop(prepared);
        assert_eq!(
            issue_pairing(&paths, pair_args(&[])).unwrap().pin,
            Some(pin)
        );

        // 改用自带证书启动过：配对链接不带指纹，客户端按公共 CA 校验。
        let provided = TlsMode::Provided {
            cert: paths.self_signed_cert(),
            key: paths.self_signed_key(),
        };
        drop(server::prepare(&paths, &serve_options_for_test(provided)).unwrap());
        let issued = issue_pairing(&paths, pair_args(&[])).unwrap();
        assert_eq!(issued.pin, None);
        assert_eq!(PairLink::parse(&issued.link).unwrap().pin, None);
    }

    /// `pair` 的输出：12 位配对码按 4 位一组单独占一行；配对链接原样单独占一行（e2e 脚本按前缀抓取），
    /// 客户端解析出的配对码与显示的一致。
    #[test]
    fn pair_output_shows_grouped_code_and_link_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path().join("data"));
        let issued = issue_pairing(
            &paths,
            pair_args(&["--public-url", "https://127.0.0.1:8443"]),
        )
        .unwrap();
        let code = issued.code.expose().to_owned();
        let groups: Vec<&str> = code.split('-').collect();
        assert_eq!(groups.len(), 3, "{code}");
        assert!(groups.iter().all(|group| group.len() == 4), "{code}");

        let text = pairing_summary(&issued).unwrap();
        assert!(
            text.lines().any(|line| line == format!("    {code}")),
            "{text}"
        );
        assert!(text.contains("不区分大小写"));
        let link_lines: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("minimail://pair?"))
            .collect();
        assert_eq!(link_lines, vec![issued.link.as_str()]);
        assert_eq!(PairLink::parse(link_lines[0]).unwrap().code, code);
    }

    #[test]
    fn serve_arguments_carry_sync_depth_and_cache_size() {
        let cli = Cli::try_parse_from([
            "mail-server",
            "serve",
            "--initial-fetch",
            "800",
            "--raw-cache-mb",
            "64",
            "--folder-sync-minutes",
            "0",
        ])
        .unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("应解析为 serve");
        };
        let options = serve_options(args);
        assert_eq!(options.service.sync.initial_fetch_limit, 800);
        assert_eq!(options.service.raw_cache_bytes, 64 * 1024 * 1024);
        assert_eq!(options.service.folder_sweep_interval, None);

        let Command::Serve(defaults) = Cli::try_parse_from(["mail-server", "serve"])
            .unwrap()
            .command
        else {
            panic!("应解析为 serve");
        };
        let defaults = serve_options(defaults);
        assert_eq!(
            defaults.service.sync.initial_fetch_limit,
            DEFAULT_INITIAL_FETCH
        );
        assert!(defaults.service.folder_sweep_interval.is_some());
        assert!(Cli::try_parse_from(["mail-server", "serve", "--initial-fetch", "0"]).is_err());
    }

    #[test]
    fn accounts_import_and_remove_write_mail_db_and_vault() {
        use mail_core::model::{Security, ServerConfig};
        use mail_core::relay::proto::BundledAccount;
        use mail_core::vault::{Credential, Vault};

        let dir = tempfile::tempdir().unwrap();
        // 数据目录还不存在：首次 serve 之前先导入账户。
        let paths = ServerPaths::new(dir.path().join("data"));
        let bundle_path = dir.path().join("bundle.json");
        let server = ServerConfig {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        let bundle = AccountBundle::new(vec![BundledAccount {
            display_name: "我".into(),
            email: "me@example.com".into(),
            login: "me@example.com".into(),
            imap: server.clone(),
            smtp: server,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            credential: Some(Credential::Password {
                secret: "授权码".into(),
            }),
        }]);
        // 导入包有问题时不动数据目录。
        let bad_path = dir.path().join("bad.json");
        std::fs::write(&bad_path, "{\"hello\": 1}").unwrap();
        let err = import_accounts(&paths, &bad_path).unwrap_err();
        assert!(err.to_string().contains("不是 mini-mail 账户导入包"));
        assert!(!paths.data_dir().exists());

        std::fs::write(&bundle_path, bundle.to_json().unwrap().as_bytes()).unwrap();
        // 先有 server.db（例如先配对过设备），再导入账户。
        list_devices(&paths).unwrap();
        let epoch = || {
            ServerDb::open(&paths.server_db())
                .unwrap()
                .server_epoch()
                .unwrap()
        };
        let epoch_before = epoch();

        // 首次 serve 之前导入：mail.db 按 serve 的规则新建（变更日志已启用、序号从 1 起，epoch 换新）。
        import_accounts(&paths, &bundle_path).unwrap();
        let store = Store::open(paths.mail_db()).unwrap();
        let (first_seq, head) = store.change_log_bounds().unwrap();
        assert_eq!(first_seq, 1, "变更序号应从 1 起");
        assert!(head > 1, "导入时建的文件夹应记进变更日志");
        let accounts = store.list_accounts().unwrap();
        drop(store);
        assert_eq!(accounts.len(), 1);
        let id = accounts[0].id;
        assert!(Vault::open(paths.vault()).unwrap().has(id));
        let epoch_imported = epoch();
        assert_ne!(epoch_imported, epoch_before, "新建 mail.db 时应换 epoch");

        // 再导入一次：更新而不是重复添加，epoch 不变。
        import_accounts(&paths, &bundle_path).unwrap();
        assert_eq!(
            Store::open(paths.mail_db())
                .unwrap()
                .list_accounts()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(epoch(), epoch_imported);

        // 之后 serve 接着用导入时建好的 mail.db，不再换 epoch。
        let prepared =
            server::prepare(&paths, &serve_options_for_test(TlsMode::SelfSigned)).unwrap();
        assert_eq!(prepared.epoch, epoch_imported);
        drop(prepared);

        remove_account(&paths, id).unwrap();
        assert!(
            Store::open(paths.mail_db())
                .unwrap()
                .list_accounts()
                .unwrap()
                .is_empty()
        );
        assert!(!Vault::open(paths.vault()).unwrap().has(id));
        assert!(remove_account(&paths, id).is_err());
    }
}
