//! 全链路集成测试：真实的客户端同步引擎（mail-core 的 `SyncEngine` + server_worker）经真实的
//! mail-server 收发，上游是假邮件服务商（mail-testkit 的 `FakeProvider`）。
//!
//! 全部在进程内、只连 127.0.0.1：
//! - 假服务商：alice、bob、carol、dave 四个用户，带种子邮件，收件箱另有 [`HISTORY`] 封更早的历史邮件；
//! - 两台 mail-server：各自的临时数据目录、随机端口、自签名 TLS，按 `server::prepare` 的规则启动、
//!   重启和重建；A 上有 alice、bob，B 上有 carol（账户指向假服务商，明文 IMAP / SMTP，密码凭据）；
//! - 一个客户端：临时数据目录、真实 `SyncEngine`，用服务器签发的配对码经 `relay::setup` 配对两台服务器、
//!   添加服务器上的账户，另有一个直连假服务商的账户 dave。
//!
//! 断言同时看客户端本地库和假服务商两边；等待一律「轮询直到条件满足，超时报错」。

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser as _;
use mail_core::model::{
    Account, AccountId, AccountSource, Address, AuthMethod, Folder, FolderId, FolderRole,
    MailServer, MessageBody, MessageId, Security, ServerConfig,
};
use mail_core::relay::client::RelayClient;
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::proto::{AccountBundle, AccountInfo, BundledAccount, Scope};
use mail_core::relay::send::{RelaySendTarget, send_outgoing_via_server_blocking};
use mail_core::relay::setup::{
    RemoteAccountState, add_relay_accounts, list_remote_accounts_blocking, pair_server_blocking,
    request_pairing,
};
use mail_core::relay::transport::RelayTransport;
use mail_core::smtp::{OutgoingAttachment, OutgoingMessage};
use mail_core::store::Store;
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::tls::CertPin;
use mail_core::vault::{Credential, Vault};
use mail_server::api::{AppState, ServiceOptions};
use mail_server::cli::{Cli, Command};
use mail_server::db::{PairingGrant, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::server::{self, ServeOptions, TlsMode};
use mail_server::{cli, now_unix, pairing};
use mail_testkit::{FakeProvider, FakeProviderConfig, FakeProviderHandle, MailboxSnapshot};
use tokio::sync::oneshot;

const ALICE: &str = "alice@example.test";
const BOB: &str = "bob@example.test";
const CAROL: &str = "carol@example.test";
const DAVE: &str = "dave@example.test";
const PASSWORD: &str = "relay-it-pass-1";
/// 收件箱里额外的历史邮件（加载更早邮件、服务器端搜索用）。
const HISTORY: usize = 60;
/// 服务器首次同步一个文件夹时拉的信头数。
const SERVER_INITIAL_FETCH: usize = 40;
/// 客户端首次同步一个文件夹时拉的信头数，也是加载更早邮件每页的封数。
const CLIENT_PAGE: usize = 30;
/// 一般操作的等待上限。
const WAIT: Duration = Duration::from_secs(30);
/// 新邮件提醒的时限（从服务商收下邮件算起）。
const NEW_MAIL_WITHIN: Duration = Duration::from_secs(5);
/// 轮询间隔。
const POLL: Duration = Duration::from_millis(25);
/// 本地占位行的 UID 下限（与 mail-core 的 `LOCAL_UID_BASE` 一致）。
const LOCAL_UID_BASE: u32 = 2_000_000_000;

// ---------------------------------------------------------------------------
// 通用小工具
// ---------------------------------------------------------------------------

fn runtime(name: &str) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(name)
        .enable_all()
        .build()
        .expect("创建运行时失败")
}

/// 轮询直到条件成立，超时报错。
fn wait_until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return;
        }
        assert!(Instant::now() < deadline, "等待超时（{timeout:?}）：{what}");
        std::thread::sleep(POLL);
    }
}

/// 一封纯文本邮件（UTF-8，base64）。
fn plain_mail(message_id: &str, to: &str, subject: &str, body: &str) -> Vec<u8> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        "From: =?UTF-8?B?{}?= <zhang.wei@corp.example.cn>\r\n\
         To: {to}\r\n\
         Subject: =?UTF-8?B?{}?=\r\n\
         Date: {}\r\n\
         Message-ID: <{message_id}>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {}\r\n",
        b64.encode("张伟"),
        b64.encode(subject),
        chrono::Utc::now().to_rfc2822(),
        b64.encode(body),
    )
    .into_bytes()
}

fn display_name(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    let mut chars = local.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// 删文件；Windows 上刚关闭的数据库文件可能还被占用一会儿，轮询重试。
fn remove_file_eventually(path: &Path) {
    wait_until(
        &format!("删除 {}", path.display()),
        WAIT,
        || match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        },
    );
}

// ---------------------------------------------------------------------------
// 假服务商
// ---------------------------------------------------------------------------

/// 假邮件服务商，跑在自己的运行时上。
struct Provider {
    handle: Option<FakeProviderHandle>,
    rt: Option<tokio::runtime::Runtime>,
}

impl Provider {
    fn start() -> Provider {
        let rt = runtime("fake-provider");
        let config = FakeProviderConfig::default()
            .with_user(ALICE, PASSWORD)
            .with_user(BOB, PASSWORD)
            .with_user(CAROL, PASSWORD)
            .with_user(DAVE, PASSWORD)
            .with_seed_count(HISTORY);
        let handle = rt
            .block_on(FakeProvider::start(config))
            .expect("启动假邮件服务商失败");
        Provider {
            handle: Some(handle),
            rt: Some(rt),
        }
    }

    fn snapshot(&self, user: &str, mailbox: &str) -> MailboxSnapshot {
        self.mailbox(user, mailbox)
            .unwrap_or_else(|| panic!("假服务商上没有 {user} 的「{mailbox}」"))
    }

    fn server_config(&self, smtp: bool) -> ServerConfig {
        let addr = if smtp {
            self.smtp_addr()
        } else {
            self.imap_addr()
        };
        ServerConfig {
            host: "127.0.0.1".into(),
            port: addr.port(),
            security: Security::None,
        }
    }

    /// 导入包里的一个账户（指向假服务商，密码凭据）。
    fn bundled(&self, email: &str, password: &str) -> BundledAccount {
        BundledAccount {
            display_name: display_name(email),
            email: email.into(),
            login: email.into(),
            imap: self.server_config(false),
            smtp: self.server_config(true),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            credential: Some(Credential::Password {
                secret: password.into(),
            }),
        }
    }
}

impl Deref for Provider {
    type Target = FakeProviderHandle;

    fn deref(&self) -> &FakeProviderHandle {
        self.handle.as_ref().expect("假服务商已停止")
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        let Some(rt) = self.rt.take() else {
            return;
        };
        if let Some(handle) = self.handle.take() {
            rt.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(5), handle.stop()).await;
            });
        }
        rt.shutdown_timeout(Duration::from_secs(2));
    }
}

// ---------------------------------------------------------------------------
// mail-server
// ---------------------------------------------------------------------------

/// 一台在进程内运行的 mail-server：固定数据目录和端口，可停止、重启、删掉邮件数据重建。
struct Server {
    name: &'static str,
    /// 调用 `/v1/folders/older` 时最多等同步引擎多久。
    older_wait: Duration,
    paths: ServerPaths,
    addr: SocketAddr,
    /// 还没启动过的服务器先占住端口，第一次启动时用。
    reserved: Option<std::net::TcpListener>,
    running: Option<Running>,
    /// 测试用的管理端设备令牌（导入账户）。
    admin_token: Option<String>,
    /// 数据目录的上级（临时目录），命令行的导入包放这里。
    dir: tempfile::TempDir,
}

struct Running {
    rt: Option<tokio::runtime::Runtime>,
    state: Option<AppState>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    pin: Option<CertPin>,
    public_url: String,
}

impl Server {
    fn start(name: &'static str, older_wait: Duration) -> Server {
        let mut server = Server::fresh(name, older_wait);
        server.launch();
        server
    }

    /// 还没 `serve` 过的服务器：数据目录还不存在，端口先占住（运维先导入账户、生成配对码，再启动服务）。
    fn fresh(name: &'static str, older_wait: Duration) -> Server {
        let dir = tempfile::tempdir().expect("创建服务器临时目录失败");
        let paths = ServerPaths::new(dir.path().join("data"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口失败");
        let addr = listener.local_addr().unwrap();
        Server {
            name,
            older_wait,
            paths,
            addr,
            reserved: Some(listener),
            running: None,
            admin_token: None,
            dir,
        }
    }

    fn service_options(&self) -> ServiceOptions {
        let mut options = ServiceOptions::default();
        options.sync.io_timeout = Duration::from_secs(10);
        options.sync.poll_interval = Duration::from_secs(60);
        options.sync.idle_renew = Duration::from_secs(60);
        options.sync.backoff_initial = Duration::from_millis(200);
        options.sync.backoff_max = Duration::from_secs(1);
        options.sync.backoff_reset_after = Duration::from_millis(100);
        options.sync.initial_fetch_limit = SERVER_INITIAL_FETCH;
        options.older_wait = self.older_wait;
        options.search_wait = Duration::from_secs(15);
        options.account_scan_interval = Duration::from_millis(200);
        options.folder_sweep_interval = None;
        options.smtp_timeout = Duration::from_secs(10);
        options
    }

    /// 按 `serve` 的规则准备并启动（同一数据目录、同一端口）。
    fn launch(&mut self) {
        assert!(self.running.is_none(), "服务 {} 已在运行", self.name);
        let listener = self.reserved.take();
        let options = ServeOptions {
            listen: self.addr,
            public_url: None,
            tls: TlsMode::SelfSigned,
            server_name: Some(self.name.to_owned()),
            service: self.service_options(),
        };
        let prepared = server::prepare(&self.paths, &options).expect("准备服务失败");
        let public_url = prepared
            .public_url
            .clone()
            .expect("监听回环地址时应能推断出访问地址");
        let listener = listener.unwrap_or_else(|| rebind(self.addr));
        listener.set_nonblocking(true).unwrap();
        let rt = runtime("mail-server-test");
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let state = prepared.state.clone();
        let task = {
            let _guard = rt.enter();
            let tcp = tokio::net::TcpListener::from_std(listener).expect("接管监听端口失败");
            prepared.state.start_engine().expect("启动同步引擎失败");
            rt.spawn(server::run_on(
                tcp,
                prepared.state,
                prepared.tls,
                async move {
                    let _ = stop_rx.await;
                },
            ))
        };
        self.running = Some(Running {
            rt: Some(rt),
            state: Some(state),
            stop: Some(stop_tx),
            task: Some(task),
            pin: prepared.pin,
            public_url,
        });
    }

    /// 优雅退出（等进行中的请求处理完、同步引擎停下）。
    fn stop(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let rt = running.rt.take().unwrap();
        if let Some(stop) = running.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = running.task.take() {
            let joined = rt.block_on(async { tokio::time::timeout(WAIT, task).await });
            match joined {
                Ok(Ok(Ok(()))) => {}
                other => eprintln!("服务 {} 没有正常退出：{other:?}", self.name),
            }
        }
        if let Some(state) = running.state.take() {
            rt.block_on(state.stop_engine());
            drop(state);
        }
        rt.shutdown_timeout(Duration::from_secs(5));
    }

    /// 删掉邮件数据（`mail.db` 及其 WAL、原始邮件缓存），保留 `server.db`、凭据与证书。
    fn wipe_mail_data(&self) {
        assert!(self.running.is_none(), "删邮件数据前先停服务");
        let dir = self.paths.data_dir();
        for name in ["mail.db", "mail.db-wal", "mail.db-shm"] {
            remove_file_eventually(&dir.join(name));
        }
        let cache = self.paths.raw_cache_dir();
        if cache.exists() {
            std::fs::remove_dir_all(&cache).expect("删除原始邮件缓存失败");
        }
    }

    fn running(&self) -> &Running {
        self.running
            .as_ref()
            .unwrap_or_else(|| panic!("服务 {} 没在运行", self.name))
    }

    fn state(&self) -> &AppState {
        self.running().state.as_ref().unwrap()
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.running().rt.as_ref().unwrap().block_on(future)
    }

    /// 读写服务器的 `mail.db`。
    fn mail<T, F>(&self, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    {
        let state = self.state().clone();
        self.block_on(state.with_mail_blocking(f))
            .expect("读写服务器 mail.db 失败")
    }

    fn epoch(&self) -> String {
        self.state().server_epoch.clone()
    }

    /// 签发一次性配对码，返回配对链接（与 `mail-server pair` 相同）。
    fn pairing_link(&self, scopes: &[Scope], device_name: &str) -> String {
        let running = self.running();
        let grant = PairingGrant {
            device_name: device_name.into(),
            scopes: scopes.to_vec(),
            allowed_accounts: None,
        };
        let issued = pairing::issue_code(
            &self.state().lock_db(),
            &grant,
            pairing::DEFAULT_TTL,
            now_unix(),
        )
        .expect("签发配对码失败");
        pairing::pairing_link(&running.public_url, &issued.code, running.pin)
            .expect("生成配对链接失败")
    }

    /// 测试用的管理端（admin 权限），第一次用时配对。
    fn admin(&mut self) -> RelayClient {
        if self.admin_token.is_none() {
            let link = PairLink::parse(&self.pairing_link(&[Scope::Admin], "集成测试管理端"))
                .expect("解析配对链接失败");
            let paired = self
                .block_on(request_pairing(&link, "集成测试管理端", "test"))
                .expect("管理端配对失败");
            self.admin_token = Some(paired.token.expose().to_owned());
        }
        let running = self.running();
        let transport =
            RelayTransport::new(&running.public_url, running.pin, self.admin_token.clone())
                .expect("创建管理端客户端失败");
        RelayClient::new(transport)
    }

    /// 经管理接口（`POST /v1/admin/accounts`）导入账户，返回服务器上的账户 id。
    fn import_via_api(&mut self, provider: &Provider, emails: &[&str]) -> Vec<AccountId> {
        let admin = self.admin();
        let bundle = AccountBundle::new(
            emails
                .iter()
                .map(|email| provider.bundled(email, PASSWORD))
                .collect(),
        );
        let response = self
            .block_on(admin.admin_import_accounts(&bundle))
            .expect("经管理接口导入账户失败");
        response.imported.iter().map(|i| i.account.id).collect()
    }

    /// 解析 `mail-server` 命令行（与运维在服务器上执行的相同，带上这台服务器的数据目录）。
    fn parse_cli(&self, args: &[&str]) -> Cli {
        let mut argv: Vec<OsString> = vec![
            "mail-server".into(),
            "--data-dir".into(),
            self.paths.data_dir().as_os_str().to_owned(),
        ];
        argv.extend(args.iter().map(OsString::from));
        Cli::parse_from(argv)
    }

    /// 运行 `mail-server` 命令行。
    fn cli(&self, args: &[&str]) {
        cli::run(self.parse_cli(args)).unwrap_or_else(|err| {
            panic!("命令行 {args:?} 执行失败：{err:#}");
        });
    }

    /// 用命令行 `mail-server pair` 签发配对码（服务运行与否都可以），返回配对链接。
    fn pair_via_cli(&self, args: &[&str]) -> String {
        let mut full = vec!["pair"];
        full.extend_from_slice(args);
        let Command::Pair(pair) = self.parse_cli(&full).command else {
            unreachable!("应解析为 pair");
        };
        cli::issue_pairing(&self.paths, pair)
            .unwrap_or_else(|err| panic!("命令行 pair {args:?} 执行失败：{err:#}"))
            .link
    }

    /// 用命令行 `accounts import` 导入账户（服务运行与否都可以）。
    fn import_via_cli(&self, provider: &Provider, accounts: &[(&str, &str)]) {
        let bundle = AccountBundle::new(
            accounts
                .iter()
                .map(|(email, password)| provider.bundled(email, password))
                .collect(),
        );
        let file = self.dir.path().join("import-bundle.json");
        std::fs::write(&file, bundle.to_json().unwrap().as_bytes()).unwrap();
        self.cli(&["accounts", "import", file.to_str().unwrap()]);
        std::fs::remove_file(&file).unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 重新绑定原来的端口（刚关掉的端口可能还要等一会儿才能再绑）。
fn rebind(addr: SocketAddr) -> std::net::TcpListener {
    let deadline = Instant::now() + WAIT;
    loop {
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => return listener,
            Err(err) => {
                assert!(Instant::now() < deadline, "重新绑定 {addr} 失败：{err}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 客户端
// ---------------------------------------------------------------------------

/// 本地库里的一封邮件（直接读表，带 UIDVALIDITY）。
#[derive(Clone, Debug)]
struct LocalRow {
    id: MessageId,
    uid: u32,
    uidvalidity: Option<u32>,
    message_id: Option<String>,
    subject: String,
    seen: bool,
    flagged: bool,
    answered: bool,
}

/// 桌面端：自己的数据目录、本地库和真实的同步引擎。
struct Client {
    engine: Option<SyncEngine>,
    store: Store,
    events: Vec<(Instant, SyncEvent)>,
    dir: tempfile::TempDir,
}

impl Client {
    fn new() -> Client {
        let dir = tempfile::tempdir().expect("创建客户端数据目录失败");
        let store = Store::open(dir.path().join("mail.db")).expect("打开客户端本地库失败");
        Client {
            engine: None,
            store,
            events: Vec::new(),
            dir,
        }
    }

    fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    fn vault(&self) -> Vault {
        Vault::open(self.data_dir().join("vault.bin")).expect("打开客户端凭据库失败")
    }

    fn config(&self) -> SyncConfig {
        let mut cfg = SyncConfig::new(self.data_dir());
        cfg.io_timeout = Duration::from_secs(10);
        cfg.poll_interval = Duration::from_secs(60);
        cfg.idle_renew = Duration::from_secs(60);
        cfg.backoff_initial = Duration::from_millis(200);
        cfg.backoff_max = Duration::from_secs(1);
        cfg.backoff_reset_after = Duration::from_millis(100);
        cfg.initial_fetch_limit = CLIENT_PAGE;
        cfg.relay_poll_wait = Duration::from_secs(3);
        cfg
    }

    fn start_engine(&mut self) {
        assert!(self.engine.is_none());
        let engine = SyncEngine::start_with_config(self.config(), Arc::new(|| {}))
            .expect("启动客户端同步引擎失败");
        self.engine = Some(engine);
    }

    fn stop_engine(&mut self) {
        self.pump();
        self.engine = None;
    }

    fn engine(&self) -> &SyncEngine {
        self.engine.as_ref().expect("客户端同步引擎没在运行")
    }

    /// 把引擎发出的事件收进 `events`。
    fn pump(&mut self) {
        if let Some(engine) = &self.engine {
            let now = Instant::now();
            self.events
                .extend(engine.drain_events().into_iter().map(|ev| (now, ev)));
        }
    }

    /// 当前事件位置，之后用 [`Client::wait_event`] 等这之后的事件。
    fn mark(&mut self) -> usize {
        self.pump();
        self.events.len()
    }

    fn events_since(&self, mark: usize) -> impl Iterator<Item = &SyncEvent> {
        self.events[mark..].iter().map(|(_, ev)| ev)
    }

    /// 等 `since` 之后第一个满足条件的事件，超时报错（附上期间收到的事件）。
    fn wait_event(
        &mut self,
        what: &str,
        since: usize,
        timeout: Duration,
        mut pred: impl FnMut(&SyncEvent) -> bool,
    ) -> SyncEvent {
        let deadline = Instant::now() + timeout;
        let mut next = since;
        loop {
            self.pump();
            while next < self.events.len() {
                let event = &self.events[next].1;
                next += 1;
                if pred(event) {
                    return event.clone();
                }
            }
            if Instant::now() >= deadline {
                panic!(
                    "等待事件超时（{timeout:?}）：{what}\n期间收到的事件：{:#?}",
                    self.events_since(since).collect::<Vec<_>>()
                );
            }
            std::thread::sleep(POLL);
        }
    }

    /// 轮询直到条件成立（期间照常收事件），超时报错；`describe` 给出超时时的现状。
    fn wait_until(
        &mut self,
        what: &str,
        timeout: Duration,
        mut cond: impl FnMut(&mut Client) -> bool,
        describe: impl Fn(&Client) -> String,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            if cond(self) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("等待超时（{timeout:?}）：{what}\n现状：{}", describe(self));
            }
            std::thread::sleep(POLL);
        }
    }

    /// `account` 最近一次的同步状态。
    fn account_state(&self, account: AccountId) -> Option<AccountSyncState> {
        self.events.iter().rev().find_map(|(_, ev)| match ev {
            SyncEvent::AccountState { account_id, state } if *account_id == account => {
                Some(state.clone())
            }
            _ => None,
        })
    }

    /// `since` 之后 `accounts` 的出错状态（Error / AuthFailed）。
    fn errors_since(&self, since: usize, accounts: &[AccountId]) -> Vec<(AccountId, String)> {
        self.events_since(since)
            .filter_map(|ev| match ev {
                SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::Error(msg) | AccountSyncState::AuthFailed(msg),
                } if accounts.contains(account_id) => Some((*account_id, msg.clone())),
                _ => None,
            })
            .collect()
    }

    /// 用服务器签发的配对码配对（与桌面端粘贴配对链接相同）。
    fn pair(&mut self, server: &Server) -> MailServer {
        let link = PairLink::parse(
            &server.pairing_link(&[Scope::Read, Scope::Write, Scope::Send], "集成测试桌面端"),
        )
        .expect("解析配对链接失败");
        let mut vault = self.vault();
        pair_server_blocking(
            &mut self.store,
            &mut vault,
            &link,
            "集成测试桌面端",
            "windows",
        )
        .expect("配对失败")
    }

    /// 服务器上本设备可见的账户（带本机状态）。
    fn remote_accounts(&self, server: &MailServer) -> Vec<(AccountInfo, RemoteAccountState)> {
        list_remote_accounts_blocking(&self.store, &self.vault(), server.id)
            .expect("读取服务器上的账户失败")
            .into_iter()
            .map(|r| (r.info, r.state))
            .collect()
    }

    /// 把服务器上的账户加到本机（与桌面端「添加服务器上的账户」相同）。
    fn add_relay(&mut self, server: &MailServer, emails: &[&str]) -> Vec<Account> {
        let remote = self.remote_accounts(server);
        let chosen: Vec<AccountInfo> = emails
            .iter()
            .map(|email| {
                let (info, state) = remote
                    .iter()
                    .find(|(info, _)| info.email == *email)
                    .unwrap_or_else(|| panic!("服务器「{}」上没有 {email}", server.name));
                assert_eq!(*state, RemoteAccountState::NotAdded);
                info.clone()
            })
            .collect();
        add_relay_accounts(&mut self.store, server.id, &chosen).expect("添加服务器上的账户失败")
    }

    /// 直连假服务商的账户。
    fn direct_account(provider: &Provider, email: &str) -> Account {
        Account {
            id: 0,
            display_name: display_name(email),
            email: email.into(),
            login: email.into(),
            imap: provider.server_config(false),
            smtp: provider.server_config(true),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    fn add_direct(&mut self, provider: &Provider, email: &str) -> Account {
        let account = self
            .store
            .add_account(&Client::direct_account(provider, email))
            .expect("添加直连账户失败");
        self.vault()
            .set(
                account.id,
                Credential::Password {
                    secret: PASSWORD.into(),
                },
            )
            .expect("保存直连账户密码失败");
        account
    }

    fn folder(&self, account: AccountId, path: &str) -> Folder {
        self.store
            .folder_by_path(account, path)
            .unwrap()
            .unwrap_or_else(|| panic!("本地没有账户 {account} 的文件夹「{path}」"))
    }

    fn folder_paths(&self, account: AccountId) -> BTreeSet<String> {
        self.store
            .folders_of(account)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect()
    }

    fn folder_uidvalidity(&self, folder: FolderId) -> Option<u32> {
        self.store
            .folder_sync_state(folder)
            .unwrap()
            .and_then(|s| s.uidvalidity)
    }

    /// 只读打开本地库，查 `Store` 没有直接给出的字段（UIDVALIDITY、待回写操作数）。
    fn sql(&self) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_with_flags(
            self.data_dir().join("mail.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("只读打开客户端本地库失败");
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn
    }

    fn rows(&self, folder: FolderId) -> Vec<LocalRow> {
        let conn = self.sql();
        let mut stmt = conn
            .prepare(
                "SELECT id, uid, uidvalidity, message_id, subject, seen, flagged, answered
                   FROM messages WHERE folder_id = ?1 ORDER BY uid ASC",
            )
            .unwrap();
        stmt.query_map([folder], |r| {
            Ok(LocalRow {
                id: r.get(0)?,
                uid: r.get(1)?,
                uidvalidity: r.get(2)?,
                message_id: r.get(3)?,
                subject: r.get(4)?,
                seen: r.get::<_, i64>(5)? != 0,
                flagged: r.get::<_, i64>(6)? != 0,
                answered: r.get::<_, i64>(7)? != 0,
            })
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    fn row_by_subject(&self, folder: FolderId, subject: &str) -> LocalRow {
        self.rows(folder)
            .into_iter()
            .find(|r| r.subject == subject)
            .unwrap_or_else(|| panic!("本地文件夹 {folder} 里没有「{subject}」"))
    }

    fn rows_by_mid(&self, folder: FolderId, message_id: &str) -> Vec<LocalRow> {
        self.rows(folder)
            .into_iter()
            .filter(|r| r.message_id.as_deref() == Some(message_id))
            .collect()
    }

    /// 文件夹里 Message-ID 为 `message_id` 的真实行（不是占位行）。
    fn real_row(&self, folder: FolderId, message_id: &str) -> Option<LocalRow> {
        self.rows_by_mid(folder, message_id)
            .into_iter()
            .find(|r| r.uidvalidity.is_some())
    }

    /// 账户的全部本地占位行（等服务器确认新位置的乐观移动、删除、已发送）。
    fn placeholders(&self, account: AccountId) -> Vec<String> {
        let conn = self.sql();
        let mut stmt = conn
            .prepare(
                "SELECT f.path, m.uid, m.subject FROM messages m JOIN folders f ON f.id = m.folder_id
                  WHERE m.account_id = ?1 AND m.uidvalidity IS NULL",
            )
            .unwrap();
        stmt.query_map([account], |r| {
            Ok(format!(
                "{}/{}「{}」",
                r.get::<_, String>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, String>(2)?
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    /// 账户还没提交完的写操作条数（含文件夹操作）。
    fn pending_ops(&self, account: AccountId) -> usize {
        self.sql()
            .query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1",
                [account],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as usize
    }

    fn server_record(&self, server: &MailServer) -> MailServer {
        self.store
            .mail_server(server.id)
            .unwrap()
            .expect("本地没有这台服务器")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.engine = None;
    }
}

/// 客户端某文件夹与服务商对应文件夹的差异（空表示一致）：
/// - 本地没有占位行、没有重复的 Message-ID；本地记下的 UIDVALIDITY 与服务商一致；
/// - 本地每封真实邮件在服务商上都有（UID、Message-ID、已读 / 星标 / 已回复一致）；
/// - 服务商上 UID 不小于本地最早一封的邮件本地都有；`whole` 时服务商上的全部邮件本地都要有。
fn folder_diff(
    client: &Client,
    provider: &Provider,
    account: AccountId,
    user: &str,
    path: &str,
    whole: bool,
) -> Vec<String> {
    let mut diffs = Vec::new();
    let Some(folder) = client.store.folder_by_path(account, path).unwrap() else {
        return vec![format!("本地没有文件夹「{path}」")];
    };
    let Some(remote) = provider.mailbox(user, path) else {
        return vec![format!("服务商上没有文件夹「{path}」")];
    };
    let local_uv = client.folder_uidvalidity(folder.id);
    if let Some(uv) = local_uv
        && uv != remote.uidvalidity
    {
        diffs.push(format!(
            "本地 UIDVALIDITY {uv} ≠ 服务商 {}",
            remote.uidvalidity
        ));
    }
    let rows = client.rows(folder.id);
    let mut by_mid: HashMap<&str, usize> = HashMap::new();
    for row in &rows {
        if row.uidvalidity.is_none() || row.uid >= LOCAL_UID_BASE {
            diffs.push(format!("占位行 UID {}「{}」", row.uid, row.subject));
        }
        if let Some(mid) = row.message_id.as_deref() {
            *by_mid.entry(mid).or_default() += 1;
        }
    }
    for (mid, count) in by_mid {
        if count > 1 {
            diffs.push(format!("Message-ID {mid} 在本地有 {count} 行"));
        }
    }
    let real: Vec<&LocalRow> = rows.iter().filter(|r| r.uidvalidity.is_some()).collect();
    for row in &real {
        let Some(remote_msg) = remote.by_uid(row.uid) else {
            diffs.push(format!("本地多出 UID {}「{}」", row.uid, row.subject));
            continue;
        };
        if remote_msg.message_id != row.message_id {
            diffs.push(format!(
                "UID {} 的 Message-ID 不一致：本地 {:?}，服务商 {:?}",
                row.uid, row.message_id, remote_msg.message_id
            ));
        }
        let remote_flags = (
            remote_msg.seen(),
            remote_msg.flagged(),
            remote_msg.has_flag(r"\Answered"),
        );
        if (row.seen, row.flagged, row.answered) != remote_flags {
            diffs.push(format!(
                "UID {}「{}」标记不一致：本地 (已读, 星标, 已回复) = {:?}，服务商 {:?}",
                row.uid,
                row.subject,
                (row.seen, row.flagged, row.answered),
                remote_flags
            ));
        }
    }
    if local_uv.is_some() && real.is_empty() && !remote.messages.is_empty() {
        diffs.push(format!(
            "本地已同步却一封都没有，服务商上有 {} 封",
            remote.messages.len()
        ));
    }
    let min_local = real.iter().map(|r| r.uid).min();
    for msg in &remote.messages {
        let expected = whole || min_local.is_some_and(|min| msg.uid >= min);
        if expected && !real.iter().any(|r| r.uid == msg.uid) {
            diffs.push(format!("本地缺少 UID {}「{}」", msg.uid, msg.subject));
        }
    }
    diffs
}

// ---------------------------------------------------------------------------
// 整套环境
// ---------------------------------------------------------------------------

/// 假服务商 + 两台服务器 + 一个客户端。字段按停止顺序排列：先停客户端，再停服务器，最后停服务商。
struct World {
    client: Client,
    a: Server,
    b: Server,
    provider: Provider,
    server_a: MailServer,
    server_b: MailServer,
    alice: Account,
    bob: Account,
    carol: Account,
    dave: Account,
    /// alice 在服务器 A 上的账户 id。
    remote_alice: AccountId,
}

impl World {
    /// `b_older_wait`：服务器 B 调用 `/v1/folders/older` 时最多等它的同步引擎多久。
    fn new(b_older_wait: Duration) -> World {
        let provider = Provider::start();
        let mut a = Server::start("中转 A", Duration::from_secs(15));
        let mut b = Server::start("中转 B", b_older_wait);
        let ids_a = a.import_via_api(&provider, &[ALICE, BOB]);
        let ids_b = b.import_via_api(&provider, &[CAROL]);
        assert_eq!(ids_a.len(), 2);
        assert_eq!(ids_b.len(), 1);

        let mut client = Client::new();
        let server_a = client.pair(&a);
        let server_b = client.pair(&b);
        assert_eq!(server_a.server_epoch, a.epoch());
        assert_eq!(server_b.server_epoch, b.epoch());
        assert_eq!(server_a.name, "中转 A");
        let relay_a = client.add_relay(&server_a, &[ALICE, BOB]);
        let relay_b = client.add_relay(&server_b, &[CAROL]);
        let dave = client.add_direct(&provider, DAVE);

        // 同一个邮箱只能有一个来源：经服务器添加过的不能再直连，也不能再经另一台服务器添加。
        assert!(
            client
                .store
                .add_account(&Client::direct_account(&provider, ALICE))
                .is_err(),
            "经服务器添加过的邮箱不能再作为直连账户添加"
        );
        let alice_info = client
            .remote_accounts(&server_a)
            .into_iter()
            .find(|(info, _)| info.email == ALICE)
            .map(|(info, state)| {
                assert!(matches!(state, RemoteAccountState::Added { .. }));
                info
            })
            .unwrap();
        let err = add_relay_accounts(&mut client.store, server_b.id, &[alice_info]).unwrap_err();
        assert!(
            err.to_string().contains("同一邮箱只能有一个来源"),
            "意外的错误：{err:#}"
        );

        client.start_engine();
        let mut world = World {
            client,
            a,
            b,
            provider,
            server_a,
            server_b,
            alice: relay_a[0].clone(),
            bob: relay_a[1].clone(),
            carol: relay_b[0].clone(),
            dave,
            remote_alice: ids_a[0],
        };
        world.wait_initial_sync();
        world
    }

    fn relay_accounts(&self) -> [(AccountId, &'static str); 3] {
        [
            (self.alice.id, ALICE),
            (self.bob.id, BOB),
            (self.carol.id, CAROL),
        ]
    }

    fn all_accounts(&self) -> [(AccountId, &'static str); 4] {
        [
            (self.alice.id, ALICE),
            (self.bob.id, BOB),
            (self.carol.id, CAROL),
            (self.dave.id, DAVE),
        ]
    }

    /// 等各账户的收件箱完成首次同步：最新的 [`CLIENT_PAGE`] 封与服务商一致。
    fn wait_initial_sync(&mut self) {
        for (account, user) in self.all_accounts() {
            self.wait_inbox_window(account, user, "首次同步收件箱");
            let inbox = self.client.folder(account, "INBOX");
            let rows = self.client.rows(inbox.id);
            let remote = self.provider.snapshot(user, "INBOX");
            assert_eq!(
                rows.len(),
                CLIENT_PAGE.min(remote.messages.len()),
                "{user} 首次同步应只拉最新的 {CLIENT_PAGE} 封"
            );
        }
    }

    /// 等账户收件箱（本地窗口内）与服务商一致。
    fn wait_inbox_window(&mut self, account: AccountId, user: &str, what: &str) {
        self.wait_folder(account, user, "INBOX", false, what);
    }

    fn wait_folder(&mut self, account: AccountId, user: &str, path: &str, whole: bool, what: &str) {
        let provider = &self.provider;
        self.client.wait_until(
            &format!("{user} 的「{path}」与服务商一致（{what}）"),
            WAIT,
            |c| {
                c.store
                    .folder_by_path(account, path)
                    .unwrap()
                    .is_some_and(|f| c.folder_uidvalidity(f.id).is_some())
                    && folder_diff(c, provider, account, user, path, whole).is_empty()
            },
            |c| {
                format!(
                    "{:#?}",
                    folder_diff(c, provider, account, user, path, whole)
                )
            },
        );
    }

    /// 投递一封新邮件给 `user`，等客户端发出新邮件提醒（[`NEW_MAIL_WITHIN`] 内），返回 (UID, 本地 id)。
    fn deliver_expect_new_mail(
        &mut self,
        user: &str,
        account: AccountId,
        tag: &str,
    ) -> (u32, MessageId) {
        let mid = format!("{tag}@relay-it.test");
        let mark = self.client.mark();
        let started = Instant::now();
        let uid = self
            .provider
            .deliver(
                user,
                plain_mail(&mid, user, &format!("新邮件 {tag}"), "新邮件正文"),
            )
            .unwrap();
        let event = self.client.wait_event(
            &format!("{user} 的新邮件提醒（{tag}）"),
            mark,
            NEW_MAIL_WITHIN,
            |ev| matches!(ev, SyncEvent::NewMail { account_id, .. } if *account_id == account),
        );
        let elapsed = started.elapsed();
        let SyncEvent::NewMail {
            folder_id,
            message_ids,
            ..
        } = event
        else {
            unreachable!()
        };
        let inbox = self.client.folder(account, "INBOX");
        assert_eq!(folder_id, inbox.id, "新邮件提醒应指向收件箱");
        let row = self
            .client
            .real_row(inbox.id, &mid)
            .expect("新邮件应已写进本地收件箱");
        assert_eq!(row.uid, uid);
        assert!(
            message_ids.contains(&row.id),
            "新邮件提醒应包含这封信：{message_ids:?} / {}",
            row.id
        );
        assert!(elapsed <= NEW_MAIL_WITHIN, "新邮件提醒用了 {elapsed:?}");
        (uid, row.id)
    }

    /// 打开一封邮件的正文（与界面点开邮件相同），等下载完成。
    fn open_body(&mut self, account: AccountId, folder: FolderId, row: &LocalRow) -> MessageBody {
        let mark = self.client.mark();
        self.client
            .engine()
            .fetch_body(account, folder, row.id, row.uid);
        let id = row.id;
        let event = self.client.wait_event(
            &format!("下载「{}」的正文", row.subject),
            mark,
            WAIT,
            |ev| {
                matches!(ev,
                    SyncEvent::BodyReady { message_id } | SyncEvent::BodyFailed { message_id, .. }
                        if *message_id == id)
            },
        );
        if let SyncEvent::BodyFailed { error, .. } = event {
            panic!("下载「{}」的正文失败：{error}", row.subject);
        }
        self.client.store.body(id).unwrap().expect("正文应已入库")
    }
}

// ---------------------------------------------------------------------------
// 场景一：经两台服务器和直连账户的完整收发
// ---------------------------------------------------------------------------

#[test]
fn relay_and_direct_accounts_work_end_to_end() {
    let mut w = World::new(Duration::from_secs(15));
    check_initial_sync(&mut w);
    check_new_mail(&mut w);
    check_bodies(&mut w);
    check_write_ops(&mut w);
    check_folder_ops(&mut w);
    check_send(&mut w);
    check_load_older(&mut w);
    check_remote_search(&mut w);

    // 整个过程中没有账户报过错。
    let accounts: Vec<AccountId> = w.all_accounts().iter().map(|(id, _)| *id).collect();
    w.client.pump();
    assert_eq!(w.client.errors_since(0, &accounts), Vec::new());
}

/// 初始同步：文件夹（层级、角色、计数）与服务商一致，收件箱只拉最新一页，不发新邮件提醒。
fn check_initial_sync(w: &mut World) {
    for (account, user) in w.relay_accounts() {
        let mut expected: BTreeSet<String> = w.provider.mailbox_names(user).into_iter().collect();
        expected.insert("项目".into());
        let provider = &w.provider;
        w.client.wait_until(
            &format!("{user} 的文件夹列表与服务商一致"),
            WAIT,
            |c| {
                c.folder_paths(account) == expected
                    && ["Sent", "Junk", "Archive", "项目/2026"].iter().all(|path| {
                        c.folder(account, path).total as usize
                            == provider.snapshot(user, path).messages.len()
                    })
            },
            |c| {
                let counts: Vec<(String, u32, usize)> = ["Sent", "Junk", "Archive", "项目/2026"]
                    .iter()
                    .filter_map(|path| {
                        let folder = c.store.folder_by_path(account, path).unwrap()?;
                        Some((
                            path.to_string(),
                            folder.total,
                            provider.snapshot(user, path).messages.len(),
                        ))
                    })
                    .collect();
                format!("本地 {:?}，计数 {counts:?}", c.folder_paths(account))
            },
        );
        let role = |path: &str| w.client.folder(account, path).role;
        assert_eq!(role("INBOX"), FolderRole::Inbox);
        assert_eq!(role("Sent"), FolderRole::Sent);
        assert_eq!(role("Drafts"), FolderRole::Drafts);
        assert_eq!(role("Trash"), FolderRole::Trash);
        assert_eq!(role("Junk"), FolderRole::Junk);
        assert_eq!(role("Archive"), FolderRole::Archive);
        assert!(!w.client.folder(account, "项目").selectable);
        assert!(w.client.folder(account, "项目/2026").selectable);
    }
    let new_mail: Vec<&SyncEvent> = w
        .client
        .events_since(0)
        .filter(|ev| matches!(ev, SyncEvent::NewMail { .. }))
        .collect();
    assert!(
        new_mail.is_empty(),
        "首次同步不应发新邮件提醒：{new_mail:?}"
    );
}

/// 新邮件：经服务器的账户（两台服务器各一个）与直连账户都在 5 秒内收到提醒。
fn check_new_mail(w: &mut World) {
    let (alice, carol, dave) = (w.alice.id, w.carol.id, w.dave.id);
    w.deliver_expect_new_mail(ALICE, alice, "new-alice-1");
    w.deliver_expect_new_mail(CAROL, carol, "new-carol-1");
    let (dave_uid, dave_msg) = w.deliver_expect_new_mail(DAVE, dave, "new-dave-1");

    // 直连账户与经服务器的账户同时工作：直连账户标已读照常回写服务商。
    assert!(w.client.store.queue_set_seen(dave_msg, true).unwrap());
    w.client.engine().flush_pending_ops(dave);
    wait_until("直连账户标已读回写到服务商", WAIT, || {
        w.provider
            .snapshot(DAVE, "INBOX")
            .by_uid(dave_uid)
            .is_some_and(|m| m.seen())
    });
    for (account, user) in w.all_accounts() {
        w.wait_inbox_window(account, user, "收到新邮件后");
    }
}

/// 打开正文：经 `/v1/messages/raw` 下载，HTML、附件、内嵌图片、GBK 正确入库，服务商上的未读状态不变。
fn check_bodies(w: &mut World) {
    let alice = w.alice.id;
    let inbox = w.client.folder(alice, "INBOX");

    let html_row = w
        .client
        .row_by_subject(inbox.id, "本周精选：冬季新品 5 折起");
    let body = w.open_body(alice, inbox.id, &html_row);
    let html = body.html.expect("应有 HTML 正文");
    assert!(html.contains("冬季新品 5 折起") && html.contains("<img"));
    assert!(body.text.unwrap_or_default().contains("满 199 包邮"));

    let contract = w
        .client
        .row_by_subject(inbox.id, "合同草案与报价单，请审阅");
    assert!(!contract.seen);
    let body = w.open_body(alice, inbox.id, &contract);
    let names: Vec<&str> = body
        .attachments
        .iter()
        .map(|a| a.filename.as_str())
        .collect();
    assert!(
        names.contains(&"报价单-2026Q4.pdf") && names.contains(&"明细.csv"),
        "附件：{names:?}"
    );
    let pdf = body
        .attachments
        .iter()
        .find(|a| a.filename == "报价单-2026Q4.pdf")
        .unwrap();
    let data = w
        .client
        .store
        .attachment_data(contract.id, pdf.index)
        .unwrap()
        .expect("PDF 附件内容应已入库");
    assert!(data.data.starts_with(b"%PDF"));
    let csv = body
        .attachments
        .iter()
        .find(|a| a.filename == "明细.csv")
        .unwrap();
    let csv = w
        .client
        .store
        .attachment_data(contract.id, csv.index)
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&csv.data).contains("服务器租赁"));

    let logo = w
        .client
        .row_by_subject(inbox.id, "新版 Logo 设计稿（内嵌图片）");
    let body = w.open_body(alice, inbox.id, &logo);
    assert!(body.html.unwrap_or_default().contains("cid:"));
    let image = body
        .attachments
        .iter()
        .find(|a| {
            a.content_id.as_deref().map(|c| c.trim_matches(['<', '>']))
                == Some("logo-2026-alice@fake-mail-provider.test")
        })
        .expect("应有 cid 内嵌图片");
    assert!(image.inline);
    let png = w
        .client
        .store
        .attachment_data(logo.id, image.index)
        .unwrap()
        .unwrap();
    assert!(png.data.starts_with(b"\x89PNG"));

    let gbk = w
        .client
        .row_by_subject(inbox.id, "【通知】年终总结提交截止时间");
    let body = w.open_body(alice, inbox.id, &gbk);
    assert!(
        body.text
            .unwrap_or_default()
            .contains("年终总结请于 12 月 28 日"),
        "GBK 正文应正确解码"
    );

    // 下载正文用 BODY.PEEK：服务商和本地都还是未读。
    let remote = w.provider.snapshot(ALICE, "INBOX");
    for row in [&contract, &gbk] {
        assert!(
            !remote.by_uid(row.uid).unwrap().seen(),
            "「{}」下载正文后服务商上不应变成已读",
            row.subject
        );
        assert!(!w.client.store.message(row.id).unwrap().unwrap().flags.seen);
    }
}

/// 写操作：标已读、加星、移到归档、删除（再从已删除里彻底删除），服务商上都能看到；
/// 客户端最终与服务商一致：没有残留的占位行、没有重复行、没有没提交完的写操作。
fn check_write_ops(w: &mut World) {
    let alice = w.alice.id;
    let inbox = w.client.folder(alice, "INBOX");
    let archive = w.client.folder(alice, "Archive");
    let trash = w.client.folder(alice, "Trash");
    let weekly = w.client.row_by_subject(inbox.id, "周会纪要（第 51 周）");
    let budget = w.client.row_by_subject(inbox.id, "Q1 预算分配讨论");
    let schedule = w.client.row_by_subject(inbox.id, "项目排期确认");
    let xmas = w.client.row_by_subject(inbox.id, "🎄 圣诞假期出行提醒");
    let mid = |row: &LocalRow| row.message_id.clone().unwrap();
    let (weekly_mid, budget_mid, schedule_mid, xmas_mid) =
        (mid(&weekly), mid(&budget), mid(&schedule), mid(&xmas));
    assert!(!weekly.seen && !budget.flagged);

    // 与界面相同：先改本地库并排进 pending_ops，再通知引擎提交。
    let store = &mut w.client.store;
    assert!(store.queue_set_seen(weekly.id, true).unwrap());
    assert_eq!(
        store.queue_toggle_flagged(budget.id).unwrap(),
        Some((true, true))
    );
    assert!(store.queue_move_message(schedule.id, archive.id).unwrap());
    assert!(store.queue_delete_message(xmas.id).unwrap());
    w.client.engine().flush_pending_ops(alice);

    wait_until(
        "标已读、加星、移动、删除都回写到服务商",
        WAIT,
        || {
            let inbox = w.provider.snapshot(ALICE, "INBOX");
            let archive = w.provider.snapshot(ALICE, "Archive");
            let trash = w.provider.snapshot(ALICE, "Trash");
            inbox.by_message_id(&weekly_mid).is_some_and(|m| m.seen())
                && inbox
                    .by_message_id(&budget_mid)
                    .is_some_and(|m| m.flagged())
                && inbox.by_message_id(&schedule_mid).is_none()
                && archive.by_message_id(&schedule_mid).is_some()
                && inbox.by_message_id(&xmas_mid).is_none()
                && trash.by_message_id(&xmas_mid).is_some()
        },
    );
    // 移到归档、已删除的邮件在本地升级成真实行（服务器上的新 UID），写操作都已提交。
    w.client.wait_until(
        "移走的邮件在本地升级成真实行",
        WAIT,
        |c| {
            c.real_row(archive.id, &schedule_mid).is_some()
                && c.real_row(trash.id, &xmas_mid).is_some()
                && c.pending_ops(alice) == 0
        },
        |c| {
            format!(
                "归档 {:?}；已删除 {:?}；待提交 {}；占位行 {:?}",
                c.rows_by_mid(archive.id, &schedule_mid),
                c.rows_by_mid(trash.id, &xmas_mid),
                c.pending_ops(alice),
                c.placeholders(alice)
            )
        },
    );
    let archived = w.client.real_row(archive.id, &schedule_mid).unwrap();
    assert_eq!(
        archived.uid,
        w.provider
            .snapshot(ALICE, "Archive")
            .by_message_id(&schedule_mid)
            .unwrap()
            .uid
    );
    assert_eq!(archived.id, schedule.id, "占位行应就地升级，不产生新行");

    // 打开归档里这封信（服务器上没同步过「归档」）。
    let body = w.open_body(alice, archive.id, &archived);
    assert!(body.text.unwrap_or_default().contains("联调定在 1 月 8 日"));

    // 从已删除里彻底删除。
    let trashed = w.client.real_row(trash.id, &xmas_mid).unwrap();
    assert!(w.client.store.queue_delete_message(trashed.id).unwrap());
    w.client.engine().flush_pending_ops(alice);
    wait_until("彻底删除回写到服务商", WAIT, || {
        w.provider
            .snapshot(ALICE, "Trash")
            .by_message_id(&xmas_mid)
            .is_none()
    });
    w.client.wait_until(
        "彻底删除在本地完成",
        WAIT,
        |c| c.pending_ops(alice) == 0 && c.rows_by_mid(trash.id, &xmas_mid).is_empty(),
        |c| format!("已删除 {:?}", c.rows_by_mid(trash.id, &xmas_mid)),
    );
    let failures: Vec<&SyncEvent> = w
        .client
        .events_since(0)
        .filter(|ev| matches!(ev, SyncEvent::OperationFailed { .. }))
        .collect();
    assert!(failures.is_empty(), "写操作不应失败：{failures:?}");

    // 服务器那边也已回写完，没有积压。
    let remote_alice = w.remote_alice;
    wait_until("服务器 A 的回写队列清空", WAIT, || {
        w.a.mail(move |s| Ok(s.list_pending_ops(remote_alice)?.is_empty()))
    });

    // 别的客户端直接在服务商上改了标记：服务器经 IDLE 得知，客户端随后看到。
    let long = w
        .client
        .row_by_subject(inbox.id, "2026 年第四季度工作总结（长文）");
    assert!(!long.flagged);
    w.provider
        .set_flags(ALICE, "INBOX", long.uid, &[r"\Seen", r"\Flagged"])
        .unwrap();
    w.client.wait_until(
        "服务商上改的标记同步到客户端",
        WAIT,
        |c| c.store.message(long.id).unwrap().unwrap().flags.flagged,
        |c| format!("{:?}", c.store.message(long.id).unwrap().map(|m| m.flags)),
    );

    w.wait_inbox_window(alice, ALICE, "写操作之后");
    for path in ["Archive", "Trash"] {
        let folder = w.client.folder(alice, path);
        let rows = w.client.rows(folder.id);
        let remote = w.provider.snapshot(ALICE, path);
        for row in rows {
            assert!(row.uidvalidity.is_some(), "{path} 里残留占位行：{row:?}");
            let remote_msg = remote.by_uid(row.uid).expect("本地行在服务商上应存在");
            assert_eq!(remote_msg.message_id, row.message_id);
        }
    }
    assert_eq!(w.client.placeholders(alice), Vec::<String>::new());
}

/// 新建、重命名、删除文件夹（bob），服务商与客户端都看到结果。
fn check_folder_ops(w: &mut World) {
    let bob = w.bob.id;
    let expect_folders = |w: &mut World, present: &str, absent: Option<&str>, what: &str| {
        let provider = &w.provider;
        wait_until(&format!("服务商上{what}"), WAIT, || {
            let names = provider.mailbox_names(BOB);
            names.iter().any(|n| n == present)
                && absent.is_none_or(|a| !names.iter().any(|n| n == a))
        });
        w.client.wait_until(
            &format!("客户端{what}"),
            WAIT,
            |c| {
                let mut expected: BTreeSet<String> =
                    provider.mailbox_names(BOB).into_iter().collect();
                expected.insert("项目".into());
                c.folder_paths(bob) == expected && c.pending_ops(bob) == 0
            },
            |c| {
                format!(
                    "本地 {:?}；服务商 {:?}",
                    c.folder_paths(bob),
                    provider.mailbox_names(BOB)
                )
            },
        );
    };

    let created = w
        .client
        .store
        .create_folder(bob, "客户资料", Some('/'), FolderRole::Other)
        .unwrap();
    w.client.engine().create_folder(bob, "客户资料".into());
    expect_folders(w, "客户资料", None, "新建了「客户资料」");

    let renamed = w
        .client
        .store
        .rename_folder(created.id, "客户资料-2027")
        .unwrap();
    w.client
        .engine()
        .rename_folder(bob, "客户资料".into(), "客户资料-2027".into());
    expect_folders(
        w,
        "客户资料-2027",
        Some("客户资料"),
        "改名为「客户资料-2027」",
    );

    let path = w.client.store.delete_folder(renamed.id).unwrap();
    w.client.engine().delete_folder(bob, path);
    let provider = &w.provider;
    wait_until("服务商上删除了「客户资料-2027」", WAIT, || {
        !provider
            .mailbox_names(BOB)
            .iter()
            .any(|n| n == "客户资料-2027")
    });
    w.client.wait_until(
        "客户端删除了「客户资料-2027」",
        WAIT,
        |c| {
            let mut expected: BTreeSet<String> = provider.mailbox_names(BOB).into_iter().collect();
            expected.insert("项目".into());
            c.folder_paths(bob) == expected && c.pending_ops(bob) == 0
        },
        |c| format!("本地 {:?}", c.folder_paths(bob)),
    );
}

/// 经服务器发信：收件人和密送都收到，发件人「已发送」里恰好一封（不重复 APPEND），
/// 客户端的「已发送」最终也是这一封（本地记下的那一行升级成真实行，密送还在）。
fn check_send(w: &mut World) {
    let (alice, bob, carol) = (w.alice.id, w.bob.id, w.carol.id);
    let account = w.client.store.account(alice).unwrap().unwrap();
    let target = RelaySendTarget::resolve(&w.client.store, &w.client.vault(), &account)
        .expect("取发信目标失败");
    let outgoing = OutgoingMessage {
        from: Address::new("Alice", ALICE),
        to: vec![Address::new("Bob", BOB)],
        bcc: vec![Address::new("Carol", CAROL)],
        subject: "经中转发出的评审材料".into(),
        body_text: "附件是评审要点，请查收。".into(),
        body_html: Some("<p>附件是<b>评审要点</b>，请查收。</p>".into()),
        attachments: vec![OutgoingAttachment {
            filename: "评审要点.txt".into(),
            mime_type: "text/plain".into(),
            data: "1. 进度\n2. 风险".as_bytes().to_vec(),
            content_id: None,
        }],
        ..Default::default()
    };
    let mark = w.client.mark();
    let receipt = send_outgoing_via_server_blocking(&target, &outgoing).expect("经服务器发信失败");
    // 与界面相同：发出后写本地「已发送」（记下密送），不排 AppendSent。
    let sent_id = w
        .client
        .store
        .record_sent_message(alice, &outgoing, &receipt.message_id)
        .unwrap();
    let mid = receipt.message_id.clone();

    for (account, user) in [(bob, BOB), (carol, CAROL)] {
        let mid = mid.clone();
        let event = w.client.wait_event(
            &format!("{user} 收到经服务器发出的信"),
            mark,
            WAIT,
            |ev| matches!(ev, SyncEvent::NewMail { account_id, .. } if *account_id == account),
        );
        let SyncEvent::NewMail { message_ids, .. } = event else {
            unreachable!()
        };
        let inbox = w.client.folder(account, "INBOX");
        let row = w
            .client
            .real_row(inbox.id, &mid)
            .expect("收件人本地应有这封信");
        assert!(message_ids.contains(&row.id));
        assert!(
            w.provider
                .snapshot(user, "INBOX")
                .by_message_id(&mid)
                .is_some()
        );
    }

    // 服务器回写完「已发送」：服务商上恰好一封。
    let remote_alice = w.remote_alice;
    wait_until(
        "服务器把这封信追加到 alice 的「已发送」",
        WAIT,
        || {
            w.provider
                .snapshot(ALICE, "Sent")
                .by_message_id(&mid)
                .is_some()
                && w.a
                    .mail(move |s| Ok(s.list_pending_ops(remote_alice)?.is_empty()))
        },
    );
    let copies = w
        .provider
        .snapshot(ALICE, "Sent")
        .messages
        .iter()
        .filter(|m| m.message_id.as_deref() == Some(mid.as_str()))
        .count();
    assert_eq!(copies, 1, "「已发送」里应恰好一封");

    // 投递的信封含密送，原文里没有 Bcc 头。
    let record = w
        .provider
        .smtp_log()
        .into_iter()
        .rev()
        .find(|r| String::from_utf8_lossy(&r.raw).contains(mid.as_str()))
        .expect("服务商应收到这封信");
    assert_eq!(record.auth_user.as_deref(), Some(ALICE));
    assert!(record.local_recipients.iter().any(|r| r == BOB));
    assert!(record.local_recipients.iter().any(|r| r == CAROL));
    assert!(
        !String::from_utf8_lossy(&record.raw)
            .to_ascii_lowercase()
            .contains("\nbcc:")
    );

    // 客户端「已发送」：记下的那一行就地升级成服务器上的真实行，密送还在，没有重复。
    let sent = w.client.folder(alice, "Sent");
    w.client.wait_until(
        "客户端「已发送」里的这封信升级成真实行",
        WAIT,
        |c| {
            let rows = c.rows_by_mid(sent.id, &mid);
            rows.len() == 1 && rows[0].uidvalidity.is_some()
        },
        |c| format!("{:?}", c.rows_by_mid(sent.id, &mid)),
    );
    let row = w.client.real_row(sent.id, &mid).unwrap();
    assert_eq!(row.id, sent_id, "应就地升级本地记下的那一行");
    assert_eq!(
        row.uid,
        w.provider
            .snapshot(ALICE, "Sent")
            .by_message_id(&mid)
            .unwrap()
            .uid
    );
    let bcc = w.client.store.message_bcc(sent_id).unwrap();
    assert!(bcc.iter().any(|a| a.email == CAROL), "密送应保留：{bcc:?}");
    assert!(w.client.store.has_body(sent_id).unwrap());
    assert_eq!(w.client.placeholders(alice), Vec::<String>::new());
}

/// 加载更早邮件：一页页翻到底，客户端收件箱与服务商完全一致（服务器自己也要从 IMAP 回填）。
fn check_load_older(w: &mut World) {
    let alice = w.alice.id;
    let inbox = w.client.folder(alice, "INBOX");
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 8, "翻了 {rounds} 页还没到底");
        let mark = w.client.mark();
        w.client.engine().load_older(alice, inbox.id, CLIENT_PAGE);
        let event = w.client.wait_event("加载更早邮件", mark, WAIT, |ev| {
            matches!(ev, SyncEvent::OlderLoaded { account_id, folder_id, .. }
                if *account_id == alice && *folder_id == inbox.id)
        });
        let SyncEvent::OlderLoaded {
            added, has_more, ..
        } = event
        else {
            unreachable!()
        };
        assert!(added > 0 || !has_more, "还有更早的邮件却一封都没加载到");
        if !has_more {
            break;
        }
    }
    w.wait_folder(alice, ALICE, "INBOX", true, "翻到底之后");
}

/// 服务器端搜索：命中服务器和客户端都没缓存的旧邮件，写进本地并回报命中的本地 id。
fn check_remote_search(w: &mut World) {
    let bob = w.bob.id;
    let inbox = w.client.folder(bob, "INBOX");
    let expected: BTreeSet<String> = w
        .provider
        .snapshot(BOB, "INBOX")
        .messages
        .iter()
        .filter(|m| m.subject.contains("例行周报"))
        .filter_map(|m| m.message_id.clone())
        .collect();
    assert_eq!(expected.len(), HISTORY.div_ceil(6));
    let mark = w.client.mark();
    w.client
        .engine()
        .search_remote(bob, inbox.id, "例行周报".into());
    let event = w.client.wait_event(
        "服务器端搜索",
        mark,
        WAIT,
        |ev| matches!(ev, SyncEvent::RemoteSearchDone { account_id, .. } if *account_id == bob),
    );
    let SyncEvent::RemoteSearchDone {
        matched,
        matched_ids,
        error,
        ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(error, None);
    assert_eq!(matched, expected.len());
    let rows = w.client.rows(inbox.id);
    let found: BTreeSet<String> = matched_ids
        .iter()
        .map(|id| {
            rows.iter()
                .find(|r| r.id == *id)
                .and_then(|r| r.message_id.clone())
                .expect("命中的邮件应已写进本地")
        })
        .collect();
    assert_eq!(found, expected);
}

// ---------------------------------------------------------------------------
// 场景二：服务器停机、重启与删数据重建
// ---------------------------------------------------------------------------

#[test]
fn server_outage_restart_and_rebuild() {
    // B 的 `/v1/folders/older` 最多等 3 秒，服务器同步不了的文件夹很快返回「UIDVALIDITY 未知」。
    let mut w = World::new(Duration::from_secs(3));
    let (alice, carol) = (w.alice.id, w.carol.id);
    let inbox = w.client.folder(carol, "INBOX");
    // 先下载一封正文：之后服务器怎么重建，本地已下载的正文都应保留。
    let contract = w
        .client
        .row_by_subject(inbox.id, "合同草案与报价单，请审阅");
    w.open_body(carol, inbox.id, &contract);
    let epoch = w.b.epoch();

    // 1. B 停掉：carol 显示错误（写明是哪台服务器、会自动重试，不带 os error 之类的底层原因），
    //    A 上的账户照常收信。
    let mark = w.client.mark();
    w.b.stop();
    w.client
        .wait_event("B 停掉后 carol 显示错误", mark, WAIT, |ev| {
            matches!(ev, SyncEvent::AccountState { account_id, state: AccountSyncState::Error(msg) }
            if *account_id == carol
                && msg.starts_with("连不上邮件服务器「中转 B」：")
                && msg.ends_with("稍后会自动重试。")
                && !msg.contains("os error"))
        });
    w.deliver_expect_new_mail(ALICE, alice, "alice-during-b-outage");
    let down_mid = "carol-while-b-down@relay-it.test";
    w.provider
        .deliver(
            CAROL,
            plain_mail(down_mid, CAROL, "B 停机期间的来信", "停机期间"),
        )
        .unwrap();

    // 2. B 用同一数据目录重启：epoch 不变，客户端自动重连，增量补上停机期间的变化。
    let cursor_before = w.client.server_record(&w.server_b).change_cursor;
    let mark = w.client.mark();
    w.b.launch();
    assert_eq!(w.b.epoch(), epoch, "同一数据目录重启 epoch 不应变");
    let event = w.client.wait_event(
        "B 重启后补上停机期间的来信",
        mark,
        WAIT,
        |ev| matches!(ev, SyncEvent::NewMail { account_id, .. } if *account_id == carol),
    );
    let SyncEvent::NewMail { message_ids, .. } = event else {
        unreachable!()
    };
    let row = w
        .client
        .real_row(inbox.id, down_mid)
        .expect("停机期间的来信应已同步");
    assert!(message_ids.contains(&row.id));
    w.wait_inbox_window(carol, CAROL, "B 重启后");
    let record = w.client.server_record(&w.server_b);
    assert_eq!(record.server_epoch, epoch);
    assert!(
        record.change_cursor > cursor_before,
        "应从原游标继续增量同步"
    );
    w.client.wait_until(
        "carol 恢复正常",
        WAIT,
        |c| c.account_state(carol) == Some(AccountSyncState::Listening),
        |c| format!("{:?}", c.account_state(carol)),
    );

    // 3. 删掉 B 的邮件数据后启动（epoch 改变），客户端全量重同步；运维随后用命令行重新导入 carol。
    w.b.stop();
    w.b.wipe_mail_data();
    let rebuilt_mid = "carol-during-rebuild-1@relay-it.test";
    w.provider
        .deliver(
            CAROL,
            plain_mail(rebuilt_mid, CAROL, "第一次重建期间的来信", "重建"),
        )
        .unwrap();
    let mark = w.client.mark();
    w.b.launch();
    let epoch2 = w.b.epoch();
    assert_ne!(epoch2, epoch, "删掉邮件数据重建后 epoch 应改变");
    let server_b = w.server_b.clone();
    w.client.wait_until(
        "客户端发现 B 的 epoch 变了并重同步",
        WAIT,
        |c| c.server_record(&server_b).server_epoch == epoch2,
        |c| format!("{:?}", c.server_record(&server_b)),
    );
    w.client
        .wait_event("B 上没有 carol 时显示错误", mark, WAIT, |ev| {
            matches!(ev, SyncEvent::AccountState { account_id, state: AccountSyncState::Error(msg) }
            if *account_id == carol && msg.contains("服务器上已没有这个账户"))
        });
    w.b.import_via_cli(&w.provider, &[(CAROL, PASSWORD)]);
    let provider = &w.provider;
    w.client.wait_until(
        "重新导入后 carol 恢复且与服务商一致",
        WAIT,
        |c| {
            c.real_row(inbox.id, rebuilt_mid).is_some()
                && c.account_state(carol) == Some(AccountSyncState::Listening)
                && folder_diff(c, provider, carol, CAROL, "INBOX", false).is_empty()
        },
        |c| {
            format!(
                "状态 {:?}；差异 {:#?}",
                c.account_state(carol),
                folder_diff(c, provider, carol, CAROL, "INBOX", false)
            )
        },
    );
    check_rebuild_kept_local_data(&mut w, &contract, mark, &[rebuilt_mid]);

    // 4. 再重建一次：运维先停服务、删数据、用命令行导入（旧导入包里的密码已经过期）再启动。
    //    epoch 照样要变；服务器收不了 carol 的信，客户端显示服务器报告的错误，本地数据不受影响；
    //    运维再用命令行导入正确的密码，服务器恢复收信，客户端随之恢复。
    w.b.stop();
    w.b.wipe_mail_data();
    w.b.import_via_cli(&w.provider, &[(CAROL, "outdated-password")]);
    let rebuilt2_mid = "carol-during-rebuild-2@relay-it.test";
    w.provider
        .deliver(
            CAROL,
            plain_mail(rebuilt2_mid, CAROL, "第二次重建期间的来信", "重建"),
        )
        .unwrap();
    let mark = w.client.mark();
    w.b.launch();
    let epoch3 = w.b.epoch();
    assert_ne!(epoch3, epoch2, "命令行导入新建邮件数据后 epoch 应改变");
    w.client.wait_until(
        "客户端发现 B 的 epoch 又变了",
        WAIT,
        |c| c.server_record(&server_b).server_epoch == epoch3,
        |c| format!("{:?}", c.server_record(&server_b)),
    );
    w.client.wait_event(
        "服务器收不了 carol 的信时客户端显示错误",
        mark,
        WAIT,
        |ev| {
            matches!(ev, SyncEvent::AccountState { account_id, state: AccountSyncState::Error(msg) }
            if *account_id == carol && msg.contains("授权已失效"))
        },
    );
    // 本地收件箱原样保留（UIDVALIDITY 未知不能当成新值，也不能因此清空本地邮件）。
    assert_eq!(
        w.client.folder_uidvalidity(inbox.id),
        Some(w.provider.snapshot(CAROL, "INBOX").uidvalidity)
    );
    assert!(w.client.real_row(inbox.id, rebuilt_mid).is_some());
    assert!(w.client.store.has_body(contract.id).unwrap());

    w.b.import_via_cli(&w.provider, &[(CAROL, PASSWORD)]);
    let provider = &w.provider;
    w.client.wait_until(
        "改对密码后 carol 恢复且与服务商一致",
        WAIT,
        |c| {
            c.real_row(inbox.id, rebuilt2_mid).is_some()
                && c.account_state(carol) == Some(AccountSyncState::Listening)
                && folder_diff(c, provider, carol, CAROL, "INBOX", false).is_empty()
        },
        |c| {
            format!(
                "状态 {:?}；差异 {:#?}",
                c.account_state(carol),
                folder_diff(c, provider, carol, CAROL, "INBOX", false)
            )
        },
    );
    check_rebuild_kept_local_data(&mut w, &contract, mark, &[rebuilt2_mid]);

    // A 上的账户全程不受影响。
    w.deliver_expect_new_mail(ALICE, alice, "alice-after-b-rebuild");
    let accounts = [w.alice.id, w.bob.id, w.dave.id];
    assert_eq!(w.client.errors_since(0, &accounts), Vec::new());
}

/// 重建之后：已下载的正文还在（同一行），只对重建期间真正的新邮件发过提醒，没有占位行。
fn check_rebuild_kept_local_data(
    w: &mut World,
    contract: &LocalRow,
    since: usize,
    new_mids: &[&str],
) {
    let carol = w.carol.id;
    let inbox = w.client.folder(carol, "INBOX");
    assert!(
        w.client.store.has_body(contract.id).unwrap(),
        "重建后本地已下载的正文应保留"
    );
    let allowed: Vec<MessageId> = new_mids
        .iter()
        .filter_map(|mid| w.client.real_row(inbox.id, mid).map(|r| r.id))
        .collect();
    let notified: Vec<MessageId> = w
        .client
        .events_since(since)
        .filter_map(|ev| match ev {
            SyncEvent::NewMail {
                account_id,
                message_ids,
                ..
            } if *account_id == carol => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        notified.iter().all(|id| allowed.contains(id)),
        "重建后只应提醒真正的新邮件：提醒了 {notified:?}，新邮件 {allowed:?}"
    );
    assert_eq!(w.client.placeholders(carol), Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// 场景三：游标过期与吊销设备
// ---------------------------------------------------------------------------

#[test]
fn cursor_expiry_and_device_revocation() {
    let mut w = World::new(Duration::from_secs(15));
    let (alice, bob, carol) = (w.alice.id, w.bob.id, w.carol.id);
    let remote_alice = w.remote_alice;

    // 1. 客户端离线期间，服务商上来了新信、别的客户端改了标记、删了信；服务器都已同步到。
    w.client.stop_engine();
    let inbox = w.provider.snapshot(ALICE, "INBOX");
    let flagged = inbox
        .by_subject("Re: 周会纪要（第 51 周）")
        .expect("种子邮件")
        .clone();
    let expunged = inbox
        .by_subject("Re: Re: 服务器迁移方案")
        .expect("种子邮件")
        .clone();
    let new_uid = w
        .provider
        .deliver(
            ALICE,
            plain_mail("offline-1@relay-it.test", ALICE, "离线期间的来信", "离线"),
        )
        .unwrap();
    w.provider
        .set_flags(ALICE, "INBOX", flagged.uid, &[r"\Seen", r"\Flagged"])
        .unwrap();
    w.provider.expunge(ALICE, "INBOX", expunged.uid).unwrap();
    let (flagged_uid, expunged_uid) = (flagged.uid, expunged.uid);
    wait_until("服务器 A 同步到离线期间的变化", WAIT, || {
        w.a.mail(move |s| {
            let arrived = s
                .message_by_location(remote_alice, "INBOX", new_uid)?
                .is_some();
            let flagged = s
                .message_by_location(remote_alice, "INBOX", flagged_uid)?
                .is_some_and(|m| m.flags.flagged && m.flags.seen);
            let gone = s
                .message_by_location(remote_alice, "INBOX", expunged_uid)?
                .is_none();
            Ok(arrived && flagged && gone)
        })
    });

    // 2. 服务器裁掉了全部变更日志：客户端的游标过期，重新上线后走全量重同步，最终状态正确。
    let head = w.a.mail(|s| {
        s.prune_change_log(i64::MAX, 0)?;
        s.prune_server_events(0)?;
        Ok(s.change_log_bounds()?.1)
    });
    let server_a = w.server_a.clone();
    assert!(w.client.server_record(&server_a).change_cursor < head);
    let mark = w.client.mark();
    w.client.start_engine();
    for (account, user) in [(alice, ALICE), (bob, BOB), (carol, CAROL)] {
        w.wait_inbox_window(account, user, "游标过期重同步后");
    }
    let inbox_id = w.client.folder(alice, "INBOX").id;
    assert!(
        w.client
            .real_row(inbox_id, "offline-1@relay-it.test")
            .is_some()
    );
    w.client.wait_until(
        "客户端游标追上服务器",
        WAIT,
        |c| c.server_record(&server_a).change_cursor >= head,
        |c| format!("{:?}", c.server_record(&server_a)),
    );
    assert_eq!(
        w.client.errors_since(mark, &[alice, bob, carol]),
        Vec::new()
    );

    // 3. 吊销客户端在 A 上的设备：A 上的账户变成授权失效并停止重试，B 上的账户不受影响。
    let device_id = w.client.server_record(&w.server_a).device_id;
    let mark = w.client.mark();
    w.a.cli(&["devices", "revoke", &device_id]);
    w.client.engine().sync_now(None);
    for account in [alice, bob] {
        w.client.wait_event("A 上的账户变成授权失效", mark, WAIT, |ev| {
            matches!(ev, SyncEvent::AccountState { account_id, state: AccountSyncState::AuthFailed(msg) }
                if *account_id == account && msg.contains("令牌已失效"))
        });
    }
    let quiet_from = w.client.mark();
    // 「立即同步」也不会让授权失效的服务器重试（只有重新配对、重新加载账户才会）。
    w.client.engine().sync_now(None);
    w.deliver_expect_new_mail(CAROL, carol, "carol-after-revoke");
    let quiet_until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < quiet_until {
        w.client.pump();
        std::thread::sleep(POLL);
    }
    let retried: Vec<&SyncEvent> = w
        .client
        .events_since(quiet_from)
        .filter(|ev| {
            matches!(ev, SyncEvent::AccountState { account_id, .. }
                if *account_id == alice || *account_id == bob)
        })
        .collect();
    assert!(retried.is_empty(), "授权失效后不应再重试：{retried:?}");
    assert_eq!(
        w.client
            .account_state(alice)
            .map(|s| matches!(s, AccountSyncState::AuthFailed(_))),
        Some(true)
    );
    assert_eq!(
        w.a.state()
            .auth_limiter
            .check(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        None,
        "客户端不应反复拿失效的令牌请求服务器"
    );
}

// ---------------------------------------------------------------------------
// 场景四：首次 serve 之前先导入账户、生成配对码
// ---------------------------------------------------------------------------

/// 删掉 `mail.db` 后按不同顺序重新导入账户（原来先 alice 后 bob，重建后先导 bob，两人的 id 互换）：
/// - 服务器：清空原始邮件缓存；吊销只授权了部分账户的设备，它不能再按旧 id 看到别人的邮件；
///   不限账户的设备照常可用；
/// - 客户端：按邮箱核对，id 错位的账户标为「服务器上的账户已变化」，不把对方的邮件写进来，
///   也不经错位的账户发信。
#[test]
fn rebuild_with_reordered_import_never_mixes_accounts() {
    let provider = Provider::start();
    let mut r = Server::start("中转 R", Duration::from_secs(15));
    let ids = r.import_via_api(&provider, &[ALICE, BOB]);
    let (alice_old, bob_old) = (ids[0], ids[1]);

    // 只授权 alice 的设备。
    let scoped_link = r.pair_via_cli(&[
        "--name",
        "只看 alice",
        "--scopes",
        "read",
        "--accounts",
        &alice_old.to_string(),
    ]);
    let scoped_link = PairLink::parse(&scoped_link).expect("解析配对链接失败");
    let scoped = r
        .block_on(request_pairing(&scoped_link, "受限设备", "test"))
        .expect("受限设备配对失败");
    let scoped_client = RelayClient::new(
        RelayTransport::new(
            &scoped_link.base_url,
            scoped_link.pin,
            Some(scoped.token.expose().to_owned()),
        )
        .unwrap(),
    );
    let visible = r
        .block_on(scoped_client.accounts())
        .expect("受限设备读取账户失败");
    let visible: Vec<&str> = visible.accounts.iter().map(|a| a.email.as_str()).collect();
    assert_eq!(visible, [ALICE]);

    // 不限账户的客户端经 R 添加 alice、bob，下载一封 alice 的正文（服务器把原文放进缓存）。
    let mut client = Client::new();
    let server = client.pair(&r);
    let added = client.add_relay(&server, &[ALICE, BOB]);
    let (alice, bob) = (added[0].id, added[1].id);
    client.start_engine();
    client.wait_until(
        "alice、bob 首次同步完成",
        WAIT,
        |c| {
            [alice, bob]
                .iter()
                .all(|id| c.account_state(*id) == Some(AccountSyncState::Listening))
                && c.store
                    .folder_by_path(alice, "INBOX")
                    .unwrap()
                    .is_some_and(|f| !c.rows(f.id).is_empty())
        },
        |c| format!("{:?} {:?}", c.account_state(alice), c.account_state(bob)),
    );
    let alice_inbox = client.folder(alice, "INBOX");
    let bob_inbox = client.folder(bob, "INBOX");
    let row = client.rows(alice_inbox.id).remove(0);
    let mark = client.mark();
    client
        .engine()
        .fetch_body(alice, alice_inbox.id, row.id, row.uid);
    client.wait_event(
        "下载 alice 的一封正文",
        mark,
        WAIT,
        |ev| matches!(ev, SyncEvent::BodyReady { message_id } if *message_id == row.id),
    );
    let cache = r.paths.raw_cache_dir();
    assert!(
        cache.join(alice_old.to_string()).exists(),
        "服务器应缓存了 alice 的原文"
    );

    // 重建：停服务，只删 mail.db（原始邮件缓存、server.db 都留着），先导 bob 再导 alice。
    r.stop();
    for name in ["mail.db", "mail.db-wal", "mail.db-shm"] {
        remove_file_eventually(&r.paths.data_dir().join(name));
    }
    r.import_via_cli(&provider, &[(BOB, PASSWORD)]);
    assert!(!cache.exists(), "重建邮件数据时应清空原始邮件缓存");
    r.import_via_cli(&provider, &[(ALICE, PASSWORD)]);
    let devices = ServerDb::open(&r.paths.server_db())
        .unwrap()
        .list_devices()
        .unwrap();
    let scoped_device = devices
        .iter()
        .find(|d| d.id == scoped.device_id)
        .expect("设备列表里应有受限设备");
    assert!(
        scoped_device.revoked_at.is_some(),
        "只授权了部分账户的设备应被吊销"
    );
    assert!(
        devices
            .iter()
            .filter(|d| d.allowed_accounts.is_none())
            .all(|d| d.revoked_at.is_none()),
        "不限账户的设备保留"
    );

    // 重建期间两人各到一封新信。
    let alice_mid = "alice-after-reorder@relay-it.test";
    let bob_mid = "bob-after-reorder@relay-it.test";
    provider
        .deliver(ALICE, plain_mail(alice_mid, ALICE, "给 alice 的新信", "a"))
        .unwrap();
    provider
        .deliver(BOB, plain_mail(bob_mid, BOB, "给 bob 的新信", "b"))
        .unwrap();
    let mark = client.mark();
    r.launch();
    let new_ids: HashMap<String, AccountId> = r.mail(|s| {
        Ok(s.list_accounts()?
            .into_iter()
            .map(|a| (a.email, a.id))
            .collect())
    });
    assert_eq!(
        new_ids[BOB], alice_old,
        "先导入的 bob 拿到了 alice 原来的 id"
    );
    assert_eq!(new_ids[ALICE], bob_old);

    // 受限设备：令牌已失效，不能按旧 id 看到 bob 的邮件。
    assert_eq!(
        r.block_on(scoped_client.accounts()).unwrap_err(),
        mail_core::relay::transport::RelayError::Unauthorized
    );

    // 不限账户的客户端：两个账户都标为「服务器上的账户已变化」，跟上新 epoch 后也不串号。
    for account in [alice, bob] {
        client.wait_event("id 错位的账户标为账户已变化", mark, WAIT, |ev| {
            matches!(ev, SyncEvent::AccountState { account_id, state: AccountSyncState::Error(msg) }
                if *account_id == account && msg.contains("服务器上的账户已变化"))
        });
    }
    let epoch = r.epoch();
    client.wait_until(
        "客户端跟上新 epoch",
        WAIT,
        |c| c.server_record(&server).server_epoch == epoch,
        |c| format!("{:?}", c.server_record(&server)),
    );
    std::thread::sleep(Duration::from_secs(1));
    client.pump();
    for (folder, user, other) in [(alice_inbox.id, ALICE, BOB), (bob_inbox.id, BOB, ALICE)] {
        let own = provider.snapshot(user, "INBOX");
        for local in client.rows(folder) {
            let mid = local.message_id.clone().unwrap_or_default();
            assert!(
                own.by_message_id(&mid).is_some(),
                "{user} 的本地收件箱里混进了别人的信：{local:?}"
            );
        }
        assert!(
            provider
                .snapshot(other, "INBOX")
                .by_message_id(if other == BOB { bob_mid } else { alice_mid })
                .is_some()
        );
    }
    assert!(client.real_row(alice_inbox.id, bob_mid).is_none());
    assert!(client.real_row(bob_inbox.id, alice_mid).is_none());

    // 发信：服务器上 alice 原来的 id 现在是 bob，不能经它替 alice 发信。
    let account = client.store.account(alice).unwrap().unwrap();
    let target = RelaySendTarget::resolve(&client.store, &client.vault(), &account).unwrap();
    let outgoing = OutgoingMessage {
        from: Address::new("Alice", ALICE),
        to: vec![Address::new("Dave", DAVE)],
        subject: "不该经别人的邮箱发出".into(),
        body_text: "x".into(),
        ..Default::default()
    };
    let err = send_outgoing_via_server_blocking(&target, &outgoing).unwrap_err();
    assert!(
        matches!(err, mail_core::relay::send::RelaySendError::AccountChanged),
        "{err:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        provider
            .snapshot(DAVE, "INBOX")
            .messages
            .iter()
            .all(|m| m.subject != "不该经别人的邮箱发出"),
        "不能发出"
    );
}

/// 正常的部署流程：在全新的数据目录上先用命令行导入账户、生成配对码，再启动服务。
/// 服务接着用命令行建好的数据（epoch 不变，证书与配对链接里的指纹一致），客户端用这个配对码
/// 配对、添加账户、完成首次同步并收到新邮件。
#[test]
fn import_and_pair_before_first_serve() {
    let provider = Provider::start();
    let mut c = Server::fresh("中转 C", Duration::from_secs(15));
    assert!(!c.paths.data_dir().exists());

    // 1. 先导入账户：数据目录、server.db、mail.db 按 serve 的规则建好；其它管理命令也能用。
    c.import_via_cli(&provider, &[(CAROL, PASSWORD)]);
    assert!(c.paths.mail_db().exists());
    c.cli(&["accounts", "list"]);
    c.cli(&["devices", "list"]);

    // 2. 再生成配对码：还没有证书，按 serve 的规则先生成自签名证书，链接带它的指纹。
    let public_url = format!("https://{}", c.addr);
    let link = c.pair_via_cli(&[
        "--name",
        "集成测试桌面端",
        "--scopes",
        "read,write,send",
        "--public-url",
        &public_url,
    ]);
    let link = PairLink::parse(&link).expect("解析配对链接失败");
    assert_eq!(link.base_url, public_url);
    assert!(link.pin.is_some(), "自签名证书的配对链接应带指纹");
    let epoch = ServerDb::open(&c.paths.server_db())
        .unwrap()
        .server_epoch()
        .unwrap();

    // 3. 启动服务：沿用命令行建好的邮件数据和证书。
    c.launch();
    assert_eq!(
        c.epoch(),
        epoch,
        "serve 应接着用导入时建好的 mail.db，不再换 epoch"
    );
    assert_eq!(c.running().pin, link.pin, "serve 应沿用 pair 生成的证书");

    // 4. 客户端用首次 serve 之前签发的配对码配对，添加 carol，首次同步后收新邮件。
    let mut client = Client::new();
    let mut vault = client.vault();
    let server = pair_server_blocking(
        &mut client.store,
        &mut vault,
        &link,
        "集成测试桌面端",
        "windows",
    )
    .expect("用首次 serve 之前签发的配对码配对失败");
    assert_eq!(server.server_epoch, epoch);
    let carol = client.add_relay(&server, &[CAROL]).remove(0).id;
    client.start_engine();
    client.wait_until(
        "carol 的收件箱与服务商一致（首次同步）",
        WAIT,
        |cl| {
            cl.store
                .folder_by_path(carol, "INBOX")
                .unwrap()
                .is_some_and(|f| cl.folder_uidvalidity(f.id).is_some())
                && folder_diff(cl, &provider, carol, CAROL, "INBOX", false).is_empty()
        },
        |cl| {
            format!(
                "{:#?}",
                folder_diff(cl, &provider, carol, CAROL, "INBOX", false)
            )
        },
    );

    let mid = "after-first-serve@relay-it.test";
    let mark = client.mark();
    let started = Instant::now();
    let uid = provider
        .deliver(CAROL, plain_mail(mid, CAROL, "首次启动后的来信", "你好"))
        .unwrap();
    client.wait_event(
        "carol 的新邮件提醒",
        mark,
        NEW_MAIL_WITHIN,
        |ev| matches!(ev, SyncEvent::NewMail { account_id, .. } if *account_id == carol),
    );
    assert!(started.elapsed() <= NEW_MAIL_WITHIN);
    let inbox = client.folder(carol, "INBOX");
    assert_eq!(client.real_row(inbox.id, mid).map(|r| r.uid), Some(uid));
    assert_eq!(client.errors_since(0, &[carol]), Vec::new());
}
