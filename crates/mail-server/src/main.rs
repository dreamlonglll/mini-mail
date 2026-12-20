//! mail-server 命令行入口。用法见 `mail-server --help` 与 `deploy/README.md`。

use std::process::ExitCode;

use clap::Parser;
use mail_server::cli::{self, Cli};

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match cli::run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("错误：{err:#}");
            ExitCode::FAILURE
        }
    }
}
