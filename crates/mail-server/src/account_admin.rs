//! 导入、移除账户：HTTP 管理接口（`POST /v1/admin/accounts`、`DELETE /v1/admin/accounts/{id}`）
//! 和命令行（`accounts import`、`accounts remove`）共用。
//!
//! 账户配置写进 `mail.db`，凭据写进 `vault.bin`。两者都允许别的进程同时打开：
//! `mail.db` 是 WAL 模式加忙等待，vault 写入时加文件锁并在锁内重读合并，所以命令行可以在
//! 服务运行时直接写；运行中的服务定期核对账户列表与凭据文件，发现变化后让同步引擎重新加载。

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use mail_core::model::{Account, AccountId, AccountSource};
use mail_core::relay::proto::{AccountBundle, BundledAccount};
use mail_core::store::Store;
use mail_core::vault::Vault;

/// 一个账户的导入结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    pub account: Account,
    /// 服务器上已有同一邮箱，本次更新了它的配置和凭据。
    pub replaced: bool,
}

/// 检查导入包，不通过时返回给人看的中文原因：格式与内容（[`AccountBundle::validate`]）、
/// 每个账户都必须带凭据（服务器要靠它收信）、同一个包里邮箱不能重复。
pub fn check_bundle(bundle: &AccountBundle) -> Result<(), String> {
    bundle.validate().map_err(|err| err.to_string())?;
    let mut seen = HashSet::new();
    for account in &bundle.accounts {
        let email = account.email.trim();
        if account.credential.is_none() {
            return Err(format!(
                "账户 {email} 没有带凭据：服务器要用密码或授权令牌收信，请导出时带上凭据"
            ));
        }
        if !seen.insert(email.to_lowercase()) {
            return Err(format!(
                "导入包里邮箱 {email} 出现了不止一次，请去掉重复的账户后再导入"
            ));
        }
    }
    Ok(())
}

/// 导入账户（会阻塞）。调用前先用 [`check_bundle`] 检查。
///
/// 按邮箱（不区分大小写）查已有账户：有则更新配置和凭据，没有则新增（连同默认文件夹）。
/// 写凭据失败时撤销本次的改动：删掉新增的账户、把被更新的账户改回原样。
pub fn import_bundle(
    store: &mut Store,
    vault_path: &Path,
    bundle: &AccountBundle,
) -> Result<Vec<Imported>> {
    let existing = store.list_accounts()?;
    let mut results: Vec<Imported> = Vec::with_capacity(bundle.accounts.len());
    let mut originals: Vec<Account> = Vec::new();

    let applied = (|| -> Result<()> {
        for bundled in &bundle.accounts {
            let email = bundled.email.trim();
            // 与 `Store::add_account` 的唯一性规则一致（SQLite 的 lower() 只转换 ASCII）。
            let current = existing
                .iter()
                .find(|account| account.email.trim().eq_ignore_ascii_case(email));
            match current {
                Some(current) => {
                    let updated = account_from_bundle(bundled, Some(current));
                    store
                        .update_account(&updated)
                        .with_context(|| format!("更新账户 {email} 失败"))?;
                    originals.push(current.clone());
                    let saved = store.account(current.id)?.unwrap_or(updated);
                    results.push(Imported {
                        account: saved,
                        replaced: true,
                    });
                }
                None => {
                    let added = store
                        .add_account(&account_from_bundle(bundled, None))
                        .with_context(|| format!("添加账户 {email} 失败"))?;
                    results.push(Imported {
                        account: added,
                        replaced: false,
                    });
                }
            }
        }
        Ok(())
    })();

    let stored = applied.and_then(|()| {
        let mut vault = Vault::open(vault_path).context("打开凭据库失败")?;
        for (result, bundled) in results.iter().zip(&bundle.accounts) {
            let Some(credential) = bundled.credential.clone() else {
                continue;
            };
            vault
                .set(result.account.id, credential)
                .with_context(|| format!("保存账户 {} 的凭据失败", result.account.email))?;
        }
        Ok(())
    });

    if let Err(err) = stored {
        for result in results.iter().filter(|r| !r.replaced) {
            if let Err(undo) = store.delete_account(result.account.id) {
                log::error!("撤销新增账户 {} 失败：{undo:#}", result.account.email);
            }
        }
        for original in &originals {
            if let Err(undo) = store.update_account(original) {
                log::error!("还原账户 {} 失败：{undo:#}", original.email);
            }
        }
        return Err(err);
    }
    Ok(results)
}

/// 移除账户（会阻塞）：删掉 `mail.db` 里的账户及其文件夹、邮件、待回写操作，再删 vault 里的凭据。
/// 账户不存在时返回 `None`。
pub fn remove_account(
    store: &mut Store,
    vault_path: &Path,
    id: AccountId,
) -> Result<Option<Account>> {
    let Some(account) = store.account(id)? else {
        return Ok(None);
    };
    store
        .delete_account(id)
        .with_context(|| format!("删除账户 {} 失败", account.email))?;
    // 账户已经删掉；凭据删不掉只记日志（加密存放，下次导入同 id 的账户时会被覆盖）。
    let removed = Vault::open(vault_path).and_then(|mut vault| vault.remove(id));
    if let Err(err) = removed {
        log::warn!("删除账户 {} 的凭据失败：{err:#}", account.email);
    }
    Ok(Some(account))
}

/// 由导入包里的账户生成本地账户；更新已有账户时保留它的 id、分组和排序。
fn account_from_bundle(bundled: &BundledAccount, current: Option<&Account>) -> Account {
    Account {
        id: current.map_or(0, |a| a.id),
        display_name: bundled.display_name.trim().to_owned(),
        email: bundled.email.trim().to_owned(),
        login: bundled.login.trim().to_owned(),
        imap: bundled.imap.clone(),
        smtp: bundled.smtp.clone(),
        auth: bundled.auth,
        signature: bundled.signature.clone(),
        note: bundled.note.clone(),
        group_id: current.and_then(|a| a.group_id),
        sort_order: current.map_or(0, |a| a.sort_order),
        source: AccountSource::Direct,
    }
}

#[cfg(test)]
mod tests {
    use mail_core::model::{AuthMethod, Security, ServerConfig};
    use mail_core::vault::Credential;

    use super::*;

    fn bundled(email: &str, password: Option<&str>) -> BundledAccount {
        BundledAccount {
            display_name: "我".into(),
            email: email.into(),
            login: email.into(),
            imap: ServerConfig {
                host: "imap.example.com".into(),
                port: 993,
                security: Security::Tls,
            },
            smtp: ServerConfig {
                host: "smtp.example.com".into(),
                port: 465,
                security: Security::Tls,
            },
            auth: AuthMethod::Password,
            signature: "签名".into(),
            note: String::new(),
            credential: password.map(|p| Credential::Password {
                secret: p.to_owned(),
            }),
        }
    }

    #[test]
    fn check_bundle_requires_credentials_and_unique_emails() {
        let ok = AccountBundle::new(vec![bundled("a@example.com", Some("pw"))]);
        assert!(check_bundle(&ok).is_ok());

        let no_credential = AccountBundle::new(vec![bundled("a@example.com", None)]);
        assert!(
            check_bundle(&no_credential)
                .unwrap_err()
                .contains("没有带凭据")
        );

        let duplicate = AccountBundle::new(vec![
            bundled("a@example.com", Some("pw")),
            bundled("A@Example.com", Some("pw2")),
        ]);
        assert!(check_bundle(&duplicate).unwrap_err().contains("不止一次"));

        let empty = AccountBundle::new(Vec::new());
        assert!(check_bundle(&empty).unwrap_err().contains("没有账户"));
    }

    #[test]
    fn import_adds_then_replaces_and_remove_cleans_vault() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = dir.path().join("vault.bin");
        let mut store = Store::open(dir.path().join("mail.db")).unwrap();

        let first = import_bundle(
            &mut store,
            &vault_path,
            &AccountBundle::new(vec![bundled("a@example.com", Some("pw1"))]),
        )
        .unwrap();
        assert_eq!(first.len(), 1);
        assert!(!first[0].replaced);
        let id = first[0].account.id;
        assert_eq!(store.folders_of(id).unwrap().len(), 5);

        let mut changed = bundled("A@example.com", Some("pw2"));
        changed.imap.host = "imap2.example.com".into();
        let second =
            import_bundle(&mut store, &vault_path, &AccountBundle::new(vec![changed])).unwrap();
        assert!(second[0].replaced);
        assert_eq!(second[0].account.id, id);
        assert_eq!(
            store.account(id).unwrap().unwrap().imap.host,
            "imap2.example.com"
        );
        let vault = Vault::open(&vault_path).unwrap();
        assert_eq!(
            vault.get(id),
            Some(&Credential::Password {
                secret: "pw2".into()
            })
        );

        let removed = remove_account(&mut store, &vault_path, id).unwrap();
        assert_eq!(removed.map(|a| a.id), Some(id));
        assert!(store.account(id).unwrap().is_none());
        assert!(!Vault::open(&vault_path).unwrap().has(id));
        assert!(
            remove_account(&mut store, &vault_path, id)
                .unwrap()
                .is_none()
        );
    }
}
