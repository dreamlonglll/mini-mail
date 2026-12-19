//! 账户凭据与服务商规则：从 vault 读出账户凭据，OAuth2 令牌快过期时先刷新并写回 vault；
//! 判断服务商会不会自动把发出的邮件存进「已发送」。
//!
//! 给同步引擎之外、需要自己连 IMAP / SMTP 的代码用，例如 mail-server 按需下载原文、经服务器发信。
//!
//! 注意：`sync.rs` 里有一份逻辑相同的私有实现（`load_account_credential`、`provider_auto_saves_sent`）。
//! 以后 `sync.rs` 会改为复用这里的实现，合并时去重；在那之前两边的规则请保持一致。

use std::path::Path;

use crate::imap::ImapAuth;
use crate::model::Account;
use crate::oauth::{
    OAuthConfig, is_oauth_reauth_required, is_token_expiring, refresh_access_token,
};
use crate::smtp::SmtpAuth;
use crate::vault::{Credential, Vault};

/// 取不到可用凭据的原因。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    /// 需要人来处理：没有凭据、凭据文件读不出来、OAuth2 授权已失效。自动重试没有用。
    #[error("{0}")]
    AuthFailed(String),
    /// 暂时性错误：刷新令牌时网络不通、读写凭据的后台任务异常等，稍后可以重试。
    #[error("{0}")]
    Transient(String),
}

impl CredentialError {
    /// 是否需要人来处理（重新授权、重新导入凭据）。
    pub fn is_auth_failed(&self) -> bool {
        matches!(self, CredentialError::AuthFailed(_))
    }

    /// 给人看的中文说明。
    pub fn message(&self) -> &str {
        match self {
            CredentialError::AuthFailed(msg) | CredentialError::Transient(msg) => msg,
        }
    }
}

/// 读出账户凭据；OAuth2 访问令牌已过期或两分钟内过期时先用 refresh_token 刷新，
/// 刷新结果写回 `vault_path` 指向的 vault（保留 Microsoft Graph 日历令牌）。
///
/// 规则与同步引擎一致：
/// - vault 里没有该账户的凭据、或凭据文件读不出来：[`CredentialError::AuthFailed`]；
/// - 刷新被服务商拒绝（refresh_token 失效、缺 Client ID 等）：[`CredentialError::AuthFailed`]；
/// - 刷新时网络等暂时性错误：[`CredentialError::Transient`]；
/// - 刷新成功但写回 vault 失败：只记日志，照样返回新令牌（下次还会再刷新）。
pub async fn load_fresh_credential(
    vault_path: &Path,
    account: &Account,
) -> Result<Credential, CredentialError> {
    let account_id = account.id;
    let path = vault_path.to_path_buf();
    let loaded = tokio::task::spawn_blocking(move || {
        Vault::open(&path).map(|vault| vault.get(account_id).cloned())
    })
    .await;
    let credential = match loaded {
        Ok(Ok(Some(credential))) => credential,
        Ok(Ok(None)) => {
            return Err(CredentialError::AuthFailed(
                "未找到该账户的凭据，请重新输入密码或授权".into(),
            ));
        }
        Ok(Err(err)) => {
            return Err(CredentialError::AuthFailed(format!(
                "读取加密凭据失败：{err:#}"
            )));
        }
        Err(err) => {
            return Err(CredentialError::Transient(format!(
                "凭据读取任务失败：{err}"
            )));
        }
    };
    refresh_if_expiring(vault_path, account, credential).await
}

async fn refresh_if_expiring(
    vault_path: &Path,
    account: &Account,
    credential: Credential,
) -> Result<Credential, CredentialError> {
    let Credential::OAuth2 {
        provider,
        client_id,
        client_secret,
        refresh_token,
        expires_at: Some(expires_at),
        graph_access_token,
        graph_expires_at,
        ..
    } = &credential
    else {
        return Ok(credential);
    };
    if !is_token_expiring(*expires_at) {
        return Ok(credential);
    }

    let client_id = if client_id.trim().is_empty() {
        OAuthConfig::env_client_id(*provider)
    } else {
        client_id.clone()
    };
    let config =
        OAuthConfig::for_provider_with_secret(*provider, &client_id, client_secret.as_deref());
    let effective_secret = config.client_secret.clone();
    let token = match refresh_access_token(&config, refresh_token).await {
        Ok(token) => token,
        Err(err) => {
            let detail = format!("刷新账户 {} 的 OAuth2 令牌失败：{err:#}", account.email);
            log::warn!("{detail}");
            return Err(if is_oauth_reauth_required(&err) {
                CredentialError::AuthFailed(detail)
            } else {
                CredentialError::Transient(detail)
            });
        }
    };

    let mut refreshed = token.into_credential_with_secret(client_id, effective_secret);
    if let Credential::OAuth2 {
        graph_access_token: graph_token,
        graph_expires_at: graph_expires,
        ..
    } = &mut refreshed
    {
        *graph_token = graph_access_token.clone();
        *graph_expires = *graph_expires_at;
    }

    let account_id = account.id;
    let path = vault_path.to_path_buf();
    let to_save = refreshed.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let mut vault = Vault::open(&path)?;
        vault.set(account_id, to_save)
    })
    .await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log::error!("保存刷新后的 OAuth2 令牌到 vault 失败：{err:#}"),
        Err(err) => log::error!("保存 OAuth2 令牌任务异常：{err}"),
    }
    Ok(refreshed)
}

/// 凭据对应的 IMAP 认证方式：密码 / 授权码走 `LOGIN`，OAuth2 走 `XOAUTH2`。
pub fn imap_auth(credential: &Credential) -> ImapAuth<'_> {
    match credential {
        Credential::Password { secret } => ImapAuth::Password(secret),
        Credential::OAuth2 { access_token, .. } => ImapAuth::XOAuth2(access_token),
    }
}

/// 凭据对应的 SMTP 认证方式：密码 / 授权码走 `AUTH PLAIN` / `LOGIN`，OAuth2 走 `XOAUTH2`。
pub fn smtp_auth(credential: &Credential) -> SmtpAuth<'_> {
    match credential {
        Credential::Password { secret } => SmtpAuth::Password(secret),
        Credential::OAuth2 { access_token, .. } => SmtpAuth::XOAuth2(access_token),
    }
}

/// 服务商是否会在 SMTP 发信后自动把邮件存进「已发送」（Gmail、Outlook / Office 365、QQ 邮箱）。
///
/// 这些服务商不用再 IMAP `APPEND`，否则「已发送」里会出现两份。
pub fn provider_auto_saves_sent(imap_host: &str) -> bool {
    let host = imap_host.trim().to_ascii_lowercase();
    host.ends_with("gmail.com")
        || host.ends_with("googlemail.com")
        || host.ends_with("office365.com")
        || host.ends_with("outlook.com")
        || host.ends_with("hotmail.com")
        || host.ends_with("live.com")
        || host.ends_with("qq.com")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AccountSource, AuthMethod, OAuthProvider, Security, ServerConfig};

    fn account(id: i64) -> Account {
        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port: 1,
            security: Security::None,
        };
        Account {
            id,
            display_name: "测试".into(),
            email: "me@example.com".into(),
            login: "me@example.com".into(),
            imap: server.clone(),
            smtp: server,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    fn oauth(expires_at: i64, refresh_token: &str) -> Credential {
        Credential::OAuth2 {
            provider: OAuthProvider::Google,
            client_id: "cid".into(),
            client_secret: None,
            access_token: "ya29.current".into(),
            refresh_token: refresh_token.into(),
            expires_at: Some(expires_at),
            graph_access_token: None,
            graph_expires_at: None,
        }
    }

    #[test]
    fn provider_auto_save_detection_matches_sync_engine() {
        assert!(provider_auto_saves_sent("imap.gmail.com"));
        assert!(provider_auto_saves_sent(" IMAP.GoogleMail.com "));
        assert!(provider_auto_saves_sent("outlook.office365.com"));
        assert!(provider_auto_saves_sent("imap.qq.com"));
        assert!(provider_auto_saves_sent("imap.exmail.qq.com"));
        assert!(!provider_auto_saves_sent("imap.163.com"));
        assert!(!provider_auto_saves_sent("127.0.0.1"));
    }

    #[tokio::test]
    async fn loads_password_and_valid_oauth_credentials_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let mut vault = Vault::open(&path).unwrap();
        vault
            .set(
                1,
                Credential::Password {
                    secret: "pw-1".into(),
                },
            )
            .unwrap();
        let far_future = chrono::Utc::now().timestamp() + 3600;
        vault.set(2, oauth(far_future, "1//refresh")).unwrap();

        let password = load_fresh_credential(&path, &account(1)).await.unwrap();
        assert_eq!(
            password,
            Credential::Password {
                secret: "pw-1".into()
            }
        );
        assert!(matches!(imap_auth(&password), ImapAuth::Password("pw-1")));
        assert!(matches!(smtp_auth(&password), SmtpAuth::Password("pw-1")));

        // 没过期的令牌不刷新，原样返回。
        let token = load_fresh_credential(&path, &account(2)).await.unwrap();
        assert_eq!(token, oauth(far_future, "1//refresh"));
        assert!(matches!(
            imap_auth(&token),
            ImapAuth::XOAuth2("ya29.current")
        ));
    }

    #[tokio::test]
    async fn missing_credential_and_unrefreshable_token_need_reauth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let err = load_fresh_credential(&path, &account(7)).await.unwrap_err();
        assert!(err.is_auth_failed(), "{err:?}");
        assert!(err.message().contains("未找到"));

        // 令牌已过期又没有 refresh_token：不联网，直接要求重新授权。
        Vault::open(&path).unwrap().set(8, oauth(0, "")).unwrap();
        let err = load_fresh_credential(&path, &account(8)).await.unwrap_err();
        assert!(err.is_auth_failed(), "{err:?}");
        assert!(err.to_string().contains("refresh_token"), "{err}");
    }
}
