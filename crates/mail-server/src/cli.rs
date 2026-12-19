//! 命令行：`serve`、`pair`、`devices list|revoke`、`accounts list|import|remove`。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use mail_core::model::{AccountId, AuthMethod};
use mail_core::relay::proto::{AccountBundle, DeviceInfo, Scope};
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

/// 打开已有的 server.db；不存在时提示先运行 serve（管理命令不负责初始化数据目录）。
fn open_server_db(paths: &ServerPaths) -> Result<ServerDb> {
    let path = paths.server_db();
    if !path.exists() {
        bail!(
            "数据目录里还没有 server.db：{}。请确认 --data-dir，或先运行一次 serve",
            path.display()
        );
    }
    ServerDb::open(&path)
}

fn pair(paths: &ServerPaths, args: PairArgs) -> Result<()> {
    let db = open_server_db(paths)?;
    let public_url = match &args.public_url {
        Some(url) => server::normalize_public_url(url)?,
        None => db.meta(meta_key::PUBLIC_URL)?.context(
            "还不知道客户端访问地址：请加 --public-url，或用 serve --public-url 启动一次",
        )?,
    };
    let pin = db
        .meta(meta_key::TLS_PIN)?
        .map(|text| CertPin::parse(&text))
        .transpose()
        .context("server.db 里记的证书指纹无效，请重启一次 serve")?;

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
    let issued = pairing::issue_code(&db, &grant, args.ttl, crate::now_unix())?;
    let link = pairing::pairing_link(&public_url, &issued.code, pin)?;

    println!(
        "已为「{}」生成配对码（{} 前有效，只能使用一次）：",
        grant.device_name,
        format_time(issued.expires_at)
    );
    println!();
    println!("    {}", issued.code.expose());
    println!();
    println!("权限：{}", Scope::join_list(&grant.scopes));
    println!(
        "账户：{}",
        describe_accounts(grant.allowed_accounts.as_deref())
    );
    println!("服务器：{public_url}");
    match &pin {
        Some(pin) => println!("证书指纹：{pin}"),
        None => println!("证书：按公共 CA 校验"),
    }
    println!();
    println!("配对链接（桌面端粘贴，或手机扫下方二维码）：");
    println!("{link}");
    println!();
    println!("{}", pairing::render_qr(&link)?);
    Ok(())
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
    let db = open_server_db(paths)?;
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
    let db = open_server_db(paths)?;
    let device = db
        .revoke_device(id.trim(), crate::now_unix())?
        .with_context(|| format!("设备 {id} 不存在（用 devices list 查看）"))?;
    println!(
        "已吊销设备 {}（{}），它的令牌立即失效。",
        device.id, device.name
    );
    Ok(())
}

fn list_accounts(paths: &ServerPaths) -> Result<()> {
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
/// 服务可能正在运行，直接写是安全的：`mail.db` 是 WAL 模式加忙等待，与服务的连接互不破坏；
/// vault 写入时加文件锁并在锁内重读合并，不会覆盖服务同时刷新的 OAuth2 令牌。
/// 运行中的服务每 30 秒核对一次账户列表和凭据文件，发现变化后让同步引擎重新加载。
fn import_accounts(paths: &ServerPaths, file: &Path) -> Result<()> {
    open_server_db(paths)?;
    let json = Zeroizing::new(
        std::fs::read_to_string(file)
            .with_context(|| format!("读取账户导入包失败：{}", file.display()))?,
    );
    let bundle = AccountBundle::from_json(&json).map_err(|err| anyhow!("{err}"))?;
    account_admin::check_bundle(&bundle).map_err(|message| anyhow!(message))?;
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
    open_server_db(paths)?;
    let mail_db = paths.mail_db();
    if !mail_db.exists() {
        bail!("服务器上还没有账户");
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

    #[test]
    fn management_commands_need_existing_server_db() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ServerPaths::new(dir.path());
        assert!(list_devices(&paths).is_err());
        assert!(!paths.server_db().exists(), "管理命令不应新建 server.db");

        ServerDb::open(&paths.server_db()).unwrap();
        list_devices(&paths).unwrap();
        assert!(revoke_device(&paths, "missing").is_err());
        list_accounts(&paths).unwrap();
        assert!(!paths.mail_db().exists(), "accounts list 不应新建 mail.db");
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
        let paths = ServerPaths::new(dir.path());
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
        std::fs::write(&bundle_path, bundle.to_json().unwrap().as_bytes()).unwrap();

        // 数据目录还没初始化（没有 server.db）时拒绝。
        assert!(import_accounts(&paths, &bundle_path).is_err());
        ServerDb::open(&paths.server_db()).unwrap();

        import_accounts(&paths, &bundle_path).unwrap();
        let accounts = Store::open(paths.mail_db())
            .unwrap()
            .list_accounts()
            .unwrap();
        assert_eq!(accounts.len(), 1);
        let id = accounts[0].id;
        assert!(Vault::open(paths.vault()).unwrap().has(id));

        // 再导入一次：更新而不是重复添加。
        import_accounts(&paths, &bundle_path).unwrap();
        assert_eq!(
            Store::open(paths.mail_db())
                .unwrap()
                .list_accounts()
                .unwrap()
                .len(),
            1
        );

        // 不是导入包的文件给出清楚的错误。
        std::fs::write(&bundle_path, "{\"hello\": 1}").unwrap();
        let err = import_accounts(&paths, &bundle_path).unwrap_err();
        assert!(err.to_string().contains("不是 mini-mail 账户导入包"));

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
