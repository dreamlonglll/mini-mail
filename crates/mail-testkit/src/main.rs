//! `fake-mail-provider`：e2e 测试用的假邮件服务商（内存 IMAP + SMTP，明文，绝不连接真实邮箱）。
//!
//! 启动后在 stdout 打印一行 JSON：`{"imap":"127.0.0.1:1143","smtp":"127.0.0.1:1025","users":[...]}`，
//! 日志写到 stderr（`RUST_LOG` 调整级别），按 Ctrl+C 或发 SIGTERM 退出。

use std::io::Write;
use std::net::SocketAddr;
use std::process::ExitCode;

use anyhow::Result;
use clap::{ArgAction, Parser};
use mail_testkit::{FakeProvider, FakeProviderConfig, UserSpec, parse_listen_addr};

/// e2e 测试用的假邮件服务商：内存 IMAP4rev1 + SMTP 服务器（明文，不连接任何真实邮箱）。
#[derive(Parser, Debug)]
#[command(name = "fake-mail-provider", version)]
struct Cli {
    /// IMAP 监听地址：IP:端口，或只写端口（绑定 127.0.0.1）；端口 0 自动分配。
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:1143", value_parser = parse_listen_addr)]
    imap: SocketAddr,

    /// SMTP 监听地址：IP:端口，或只写端口（绑定 127.0.0.1）；端口 0 自动分配。
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:1025", value_parser = parse_listen_addr)]
    smtp: SocketAddr,

    /// 用户，格式「邮箱:密码」，可重复指定多个。
    #[arg(long = "user", value_name = "EMAIL:PASSWORD", required = true)]
    users: Vec<UserSpec>,

    /// 是否给每个用户生成约 30 封示例邮件（默认开启，`--seed=false` 关闭）。
    #[arg(
        long,
        value_name = "BOOL",
        default_value_t = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        action = ArgAction::Set
    )]
    seed: bool,

    /// 不生成示例邮件（等同 `--seed=false`）。
    #[arg(long)]
    no_seed: bool,

    /// 另外在每个用户的收件箱生成多少封更早的历史邮件（测试回填）。
    #[arg(long, value_name = "N", default_value_t = 0)]
    seed_count: usize,

    /// 第一个文件夹的 UIDVALIDITY（之后递增）；不填时取启动时刻的 Unix 秒。
    #[arg(long, value_name = "N")]
    uidvalidity: Option<u32>,

    /// 欢迎语与 Received 头里的主机名。
    #[arg(long, value_name = "NAME", default_value = "fake-mail-provider.test")]
    hostname: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("fake-mail-provider 运行失败：{err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let config = FakeProviderConfig {
        imap_addr: cli.imap,
        smtp_addr: cli.smtp,
        users: cli.users,
        seed: cli.seed && !cli.no_seed,
        seed_count: cli.seed_count,
        uidvalidity_base: cli.uidvalidity,
        hostname: cli.hostname,
    };
    let handle = FakeProvider::start(config).await?;
    let info = serde_json::to_string(&handle.startup_info())?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{info}")?;
    stdout.flush()?;
    drop(stdout);
    log::info!(
        "假邮件服务商已启动：IMAP {}，SMTP {}，按 Ctrl+C 停止",
        handle.imap_addr(),
        handle.smtp_addr()
    );
    wait_for_shutdown().await;
    log::info!("收到退出信号，正在停止…");
    handle.stop().await;
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
