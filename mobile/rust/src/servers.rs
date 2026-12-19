//! 邮件服务器（mail-server）的配对与管理：调用顺序照搬桌面端（`crates/mini-mail/src/app/relay_glue.rs`）。
//!
//! - 网络请求不拿着本地库的锁：配对先 `request_pairing`（只发 `/v1/pair`），再持锁 `save_paired_server`；
//!   列出 / 添加账户先 `relay_client_for`（读本地记录）放锁，再 `fetch_remote_accounts`，最后持锁标注或写库；
//! - mail-core 的异步函数经 `relay::setup::block_on`（当前线程上的单线程运行时）执行：门面方法跑在
//!   flutter_rust_bridge 的线程池里，不在任何 tokio 运行时里；
//! - 配对、重新配对、添加账户、移除服务器之后都调同步引擎的 `reload_accounts`，引擎才会启停或重连对应的 server_worker。

use std::collections::HashMap;

use mail_core::model::{AccountId, MailServer, MailServerId};
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::setup::{
    add_relay_accounts, annotate_remote_accounts, block_on, current_platform,
    fetch_remote_accounts, relay_client_for, remove_server, request_pairing, save_paired_server,
};
use mail_core::tls::CertPin;

use crate::api::models::{
    AccountInfo, MailServerInfo, PairFailure, PairInput, PairLinkInfo, PairOutcome,
    RemoteAccountItem,
};
use crate::convert;
use crate::service::{MailService, text};

/// Dart 没传设备名时登记到服务器的名字。
const DEFAULT_DEVICE_NAME: &str = "Android 手机";

/// 解析配对链接，界面用它回填「地址、配对码、指纹」。
pub(crate) fn parse_pair_link(link: &str) -> Result<PairLinkInfo, String> {
    let parsed = PairLink::parse(link).map_err(text)?;
    Ok(PairLinkInfo {
        base_url: parsed.base_url.clone(),
        code: parsed.code.clone(),
        pin: parsed.pin.map(|pin| pin.to_string()),
    })
}

/// 校验并拼出配对信息：有链接用链接，否则用分别填写的地址、配对码与可选指纹。`fallback_url` 是重新配对时
/// 地址没填的话沿用的服务器地址。
fn pair_link_of(input: &PairInput, fallback_url: Option<&str>) -> Result<PairLink, PairFailure> {
    if let Some(link) = input.link.as_deref().filter(|l| !l.trim().is_empty()) {
        return PairLink::parse(link).map_err(|e| convert::pair_input_failure(text(e)));
    }
    let pin = match input.pin.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(pin) => Some(CertPin::parse(pin).map_err(|e| convert::pair_input_failure(text(e)))?),
    };
    let base_url = match (input.base_url.trim(), fallback_url) {
        ("", Some(fallback)) => fallback,
        (url, _) => url,
    };
    PairLink::new(base_url, &input.code, pin).map_err(|e| convert::pair_input_failure(text(e)))
}

/// 地址是否同一台服务器（规范化后不区分大小写、忽略末尾的 `/`，与 mail-core 判断重新配对的规则一致）。
fn same_base_url(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

fn failed(failure: PairFailure) -> PairOutcome {
    PairOutcome {
        server: None,
        failure: Some(failure),
    }
}

impl MailService {
    /// 配对一台服务器（链接或地址 + 配对码 + 可选指纹）。地址已配对过时按重新配对处理（mail-core 的规则）。
    pub(crate) fn pair_server(&self, input: &PairInput, device_name: &str) -> PairOutcome {
        let link = match pair_link_of(input, None) {
            Ok(link) => link,
            Err(failure) => return failed(failure),
        };
        self.pair_with(&link, device_name)
    }

    /// 重新配对：配对链接里的地址必须就是这台服务器（地址不填时沿用它的地址）。名下账户与已下载的邮件都保留。
    pub(crate) fn repair_server(
        &self,
        server_id: MailServerId,
        input: &PairInput,
        device_name: &str,
    ) -> PairOutcome {
        let server = match self.store().mail_server(server_id) {
            Ok(Some(server)) => server,
            Ok(None) => {
                return failed(convert::pair_input_failure(
                    "未找到这台邮件服务器，可能已被移除",
                ));
            }
            Err(err) => return failed(convert::pair_failure(&err)),
        };
        let link = match pair_link_of(input, Some(&server.base_url)) {
            Ok(link) => link,
            Err(failure) => return failed(failure),
        };
        if !same_base_url(&link.base_url, &server.base_url) {
            return failed(convert::pair_input_failure(format!(
                "配对链接里的服务器地址（{}）与要重新配对的「{}」（{}）不一致。要连接另一台服务器，请在「添加账户」里选择「邮件服务器」。",
                link.base_url, server.name, server.base_url
            )));
        }
        self.pair_with(&link, device_name)
    }

    fn pair_with(&self, link: &PairLink, device_name: &str) -> PairOutcome {
        let device_name = match device_name.trim() {
            "" => DEFAULT_DEVICE_NAME,
            name => name,
        };
        // 只发请求，不拿本地库的锁
        let paired = match block_on(request_pairing(link, device_name, current_platform())) {
            Ok(Ok(paired)) => paired,
            Ok(Err(err)) | Err(err) => return failed(convert::pair_failure(&err)),
        };
        let saved = {
            let mut store = self.store();
            let mut vault = match self.open_vault() {
                Ok(vault) => vault,
                Err(message) => return failed(convert::pair_input_failure(message)),
            };
            save_paired_server(&mut store, &mut vault, link, &paired)
        };
        match saved {
            Ok(server) => {
                self.engine().reload_accounts();
                log::info!("已配对邮件服务器「{}」", server.name);
                match self.server_info_of(&server) {
                    Ok(info) => PairOutcome {
                        server: Some(info),
                        failure: None,
                    },
                    Err(message) => failed(convert::pair_input_failure(message)),
                }
            }
            Err(err) => failed(convert::pair_failure(&err)),
        }
    }

    /// 已配对的服务器（按排序），带名下账户与状态汇总。
    pub(crate) fn list_servers(&self) -> Result<Vec<MailServerInfo>, String> {
        let servers = self.store().list_mail_servers().map_err(text)?;
        servers.iter().map(|s| self.server_info_of(s)).collect()
    }

    pub(crate) fn server_info(&self, server_id: MailServerId) -> Result<MailServerInfo, String> {
        let server = self
            .store()
            .mail_server(server_id)
            .map_err(text)?
            .ok_or_else(|| "未找到这台邮件服务器，可能已被移除".to_owned())?;
        self.server_info_of(&server)
    }

    fn server_info_of(&self, server: &MailServer) -> Result<MailServerInfo, String> {
        let accounts = self.store().accounts_of_server(server.id).map_err(text)?;
        let token_missing = self
            .open_vault()?
            .server_token(server.id)
            .is_none_or(str::is_empty);
        let states: Vec<_> = accounts
            .iter()
            .map(|a| self.hub().reported_status(a.id))
            .collect();
        Ok(convert::mail_server_info(
            server,
            &accounts,
            &states,
            token_missing,
        ))
    }

    /// 服务器上本设备可见的账户，标注能否添加（已添加、同邮箱已是直连账户或经别的服务器）。
    pub(crate) fn list_remote_accounts(
        &self,
        server_id: MailServerId,
    ) -> Result<Vec<RemoteAccountItem>, String> {
        let client = {
            let store = self.store();
            let vault = self.open_vault()?;
            relay_client_for(&store, &vault, server_id).map_err(text)?.1
        };
        let remote = block_on(fetch_remote_accounts(&client))
            .map_err(text)?
            .map_err(text)?;
        let store = self.store();
        let annotated = annotate_remote_accounts(&store, server_id, remote).map_err(text)?;
        let names: HashMap<MailServerId, String> = store
            .list_mail_servers()
            .map_err(text)?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect();
        Ok(annotated
            .iter()
            .map(|a| convert::remote_account_item(a, &names))
            .collect())
    }

    /// 把服务器上选中的账户加到本机（来源为经这台服务器，imap / smtp 只是展示值）。同一邮箱已有别的来源时
    /// 整批都不写入。返回与选择顺序一致的本地账户。
    pub(crate) fn add_remote_accounts(
        &self,
        server_id: MailServerId,
        remote_ids: &[AccountId],
    ) -> Result<Vec<AccountInfo>, String> {
        if remote_ids.is_empty() {
            return Err("请先勾选要添加的账户".into());
        }
        let client = {
            let store = self.store();
            let vault = self.open_vault()?;
            relay_client_for(&store, &vault, server_id).map_err(text)?.1
        };
        let remote = block_on(fetch_remote_accounts(&client))
            .map_err(text)?
            .map_err(text)?;
        let mut chosen = Vec::with_capacity(remote_ids.len());
        for id in remote_ids {
            let info = remote.iter().find(|a| a.id == *id).ok_or_else(|| {
                format!("服务器上没有 id={id} 的账户，或这台设备无权访问它，请刷新账户列表")
            })?;
            chosen.push(info.clone());
        }
        let added = add_relay_accounts(&mut self.store(), server_id, &chosen).map_err(text)?;
        self.engine().reload_accounts();
        Ok(added
            .iter()
            .map(|a| convert::account_info(a, self.hub().status_of(a.id)))
            .collect())
    }

    /// 移除服务器：名下账户及其本地邮件一并删除，清除设备令牌。不通知服务器吊销本设备。
    pub(crate) fn remove_server(&self, server_id: MailServerId) -> Result<(), String> {
        let accounts = {
            let mut store = self.store();
            let mut vault = self.open_vault()?;
            let accounts = store.accounts_of_server(server_id).map_err(text)?;
            remove_server(&mut store, &mut vault, server_id).map_err(text)?;
            accounts
        };
        for account in accounts {
            self.hub().forget(account.id);
        }
        self.engine().reload_accounts();
        Ok(())
    }

    /// 改名（去掉控制字符与首尾空白，不能为空）。
    pub(crate) fn rename_server(
        &self,
        server_id: MailServerId,
        name: &str,
    ) -> Result<MailServerInfo, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("服务器名称不能为空".into());
        }
        {
            let mut store = self.store();
            let mut server = store
                .mail_server(server_id)
                .map_err(text)?
                .ok_or_else(|| "未找到这台邮件服务器，可能已被移除".to_owned())?;
            server.name = name.to_owned();
            store.update_mail_server(&server).map_err(text)?;
        }
        self.server_info(server_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::PairFailureKind;

    const HEX: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parses_pair_links_for_the_form() {
        let info = parse_pair_link(&format!(
            "minimail://pair?url=https%3A%2F%2F1.2.3.4%3A8443&code=ABCD-1234&pin=SHA256:{HEX}"
        ))
        .unwrap();
        assert_eq!(info.base_url, "https://1.2.3.4:8443");
        assert_eq!(info.code, "ABCD-1234");
        assert_eq!(info.pin, Some(format!("sha256:{HEX}")));

        let info = parse_pair_link(" minimail://pair?url=mail.example.com&code=XY ").unwrap();
        assert_eq!(info.base_url, "https://mail.example.com");
        assert_eq!(info.pin, None);

        assert!(
            parse_pair_link("https://1.2.3.4/pair")
                .unwrap_err()
                .contains("不是有效的配对链接")
        );
        assert!(
            parse_pair_link("minimail://pair?url=http://1.2.3.4&code=A")
                .unwrap_err()
                .contains("https")
        );
    }

    fn input(link: Option<&str>, url: &str, code: &str, pin: Option<&str>) -> PairInput {
        PairInput {
            link: link.map(str::to_owned),
            base_url: url.into(),
            code: code.into(),
            pin: pin.map(str::to_owned),
        }
    }

    #[test]
    fn pair_input_prefers_link_then_fields() {
        let from_link = pair_link_of(
            &input(
                Some("minimail://pair?url=https://a.example&code=L1"),
                "https://ignored.example",
                "IGNORED",
                None,
            ),
            None,
        )
        .unwrap();
        assert_eq!(
            (from_link.base_url.as_str(), from_link.code.as_str()),
            ("https://a.example", "L1")
        );

        let manual = pair_link_of(
            &input(Some("  "), " 1.2.3.4:8443 ", " AB-12 ", Some(HEX)),
            None,
        )
        .unwrap();
        assert_eq!(manual.base_url, "https://1.2.3.4:8443");
        assert_eq!(manual.code, "AB-12");
        assert!(manual.pin.is_some());

        // 重新配对：地址不填时沿用这台服务器的地址
        let repair =
            pair_link_of(&input(None, "", "NEW", None), Some("https://relay.example")).unwrap();
        assert_eq!(repair.base_url, "https://relay.example");

        for (case, expect) in [
            (input(None, "", "CODE", None), "服务器地址为空"),
            (input(None, "https://a.example", "", None), "配对码为空"),
            (
                input(None, "https://a.example", "C", Some("sha256:abcd")),
                "证书指纹",
            ),
            (
                input(Some("随便一段文字"), "", "", None),
                "不是有效的配对链接",
            ),
        ] {
            let failure = pair_link_of(&case, None).unwrap_err();
            assert_eq!(failure.kind, PairFailureKind::Input);
            assert!(failure.message.contains(expect), "{}", failure.message);
        }
        assert!(same_base_url("https://A.example/", "https://a.example"));
        assert!(!same_base_url("https://a.example", "https://b.example"));
    }
}
