//! 假服务商的启动参数。

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;

/// 一个用户（邮箱账户）。
#[derive(Clone, PartialEq, Eq)]
pub struct UserSpec {
    pub email: String,
    pub password: String,
    /// 显示名；不填时取邮箱 `@` 前的部分并首字母大写（`alice` → `Alice`）。
    pub display_name: Option<String>,
}

impl UserSpec {
    pub fn new(email: impl Into<String>, password: impl Into<String>) -> UserSpec {
        UserSpec {
            email: email.into(),
            password: password.into(),
            display_name: None,
        }
    }

    /// 实际使用的显示名。
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .display_name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
        {
            return name.trim().to_owned();
        }
        let local = self.email.split('@').next().unwrap_or(&self.email);
        let mut chars = local.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => self.email.clone(),
        }
    }
}

impl fmt::Debug for UserSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserSpec")
            .field("email", &self.email)
            .field("password", &"***")
            .field("display_name", &self.display_name)
            .finish()
    }
}

impl FromStr for UserSpec {
    type Err = String;

    /// 解析命令行的 `邮箱:密码`（密码里可以再有冒号）。
    fn from_str(text: &str) -> Result<UserSpec, String> {
        let Some((email, password)) = text.split_once(':') else {
            return Err(format!("用户参数应写成「邮箱:密码」，收到「{text}」"));
        };
        let email = email.trim();
        let valid = email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
        if !valid {
            return Err(format!("邮箱格式不对：「{email}」"));
        }
        if password.is_empty() {
            return Err(format!("用户「{email}」的密码不能为空"));
        }
        Ok(UserSpec::new(email, password))
    }
}

/// 解析监听地址：`127.0.0.1:1143`，或只写端口 `1143`（绑定 127.0.0.1）。端口 0 表示自动分配。
pub fn parse_listen_addr(text: &str) -> Result<SocketAddr, String> {
    let text = text.trim();
    if let Ok(port) = text.parse::<u16>() {
        return Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    text.parse()
        .map_err(|_| format!("监听地址格式不对：「{text}」，应为 IP:端口 或只写端口"))
}

/// 启动参数。
#[derive(Clone, Debug)]
pub struct FakeProviderConfig {
    /// IMAP 监听地址，端口 0 自动分配。
    pub imap_addr: SocketAddr,
    /// SMTP 监听地址，端口 0 自动分配。
    pub smtp_addr: SocketAddr,
    pub users: Vec<UserSpec>,
    /// 是否给每个用户生成约 30 封示例邮件。
    pub seed: bool,
    /// 另外在收件箱生成多少封更早的历史邮件（测试回填）。
    pub seed_count: usize,
    /// 第一个文件夹的 UIDVALIDITY，之后递增；不填时取启动时刻的 Unix 秒，
    /// 这样每次重启都不一样，客户端会正确丢弃上次的缓存。
    pub uidvalidity_base: Option<u32>,
    /// 出现在欢迎语、`Received` 头里的主机名。
    pub hostname: String,
}

impl Default for FakeProviderConfig {
    fn default() -> FakeProviderConfig {
        FakeProviderConfig {
            imap_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            smtp_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            users: Vec::new(),
            seed: true,
            seed_count: 0,
            uidvalidity_base: None,
            hostname: "fake-mail-provider.test".into(),
        }
    }
}

impl FakeProviderConfig {
    /// 追加一个用户。
    pub fn with_user(mut self, email: impl Into<String>, password: impl Into<String>) -> Self {
        self.users.push(UserSpec::new(email, password));
        self
    }

    /// 是否生成示例邮件。
    pub fn with_seed(mut self, seed: bool) -> Self {
        self.seed = seed;
        self
    }

    /// 收件箱额外的历史邮件数。
    pub fn with_seed_count(mut self, count: usize) -> Self {
        self.seed_count = count;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_and_listen_addr() {
        let user: UserSpec = "alice@example.test:pa:ss".parse().unwrap();
        assert_eq!(user.email, "alice@example.test");
        assert_eq!(user.password, "pa:ss");
        assert_eq!(user.display_name(), "Alice");
        assert!(!format!("{user:?}").contains("pa:ss"));
        assert!("alice@example.test".parse::<UserSpec>().is_err());
        assert!("alice:pw".parse::<UserSpec>().is_err());

        assert_eq!(
            parse_listen_addr("1143").unwrap().to_string(),
            "127.0.0.1:1143"
        );
        assert_eq!(parse_listen_addr("0.0.0.0:0").unwrap().port(), 0);
        assert!(parse_listen_addr("abc").is_err());
    }
}
