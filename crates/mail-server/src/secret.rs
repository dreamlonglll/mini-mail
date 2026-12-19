//! 设备令牌、配对码、设备 id 的生成与哈希。
//!
//! - 设备令牌：32 字节随机数，base64url（无填充）编码；库里只存原始字节的 SHA-256；
//! - 配对码：8 位 Crockford Base32（去掉 I、L、O、U），显示为 `XXXX-XXXX`，输入时不区分大小写、
//!   可省略连字符，`O` 当 `0`、`I` / `L` 当 `1`；库里只存规整后的 SHA-256；
//! - 哈希比较一律用恒定时间比较（[`ct_eq`]）。

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mail_core::relay::proto::Secret;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// 设备令牌的随机字节数。
pub const DEVICE_TOKEN_BYTES: usize = 32;
/// 配对码的有效字符数（不含连字符）。
pub const PAIRING_CODE_LEN: usize = 8;
/// 设备 id 的长度。
pub const DEVICE_ID_LEN: usize = 12;

/// Crockford Base32 字母表：32 个字符，用随机字节的低 5 位取字符没有取模偏差。
const PAIRING_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 设备 id 字母表：小写字母和数字，去掉易混的 `0`、`1`、`l`、`o`。
const DEVICE_ID_ALPHABET: &[u8; 32] = b"23456789abcdefghijkmnpqrstuvwxyz";

/// 填满随机字节（系统 CSPRNG）。
pub fn fill_random(buf: &mut [u8]) -> Result<()> {
    SystemRandom::new()
        .fill(buf)
        .map_err(|_| anyhow!("系统随机数生成器不可用"))
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, data).as_ref());
    out
}

/// 恒定时间比较：耗时只与长度有关，与内容在哪一位不同无关。
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// 小写十六进制。
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 随机十六进制串（`bytes` 个随机字节），用于 `server_epoch` 等标识。
pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    fill_random(&mut buf)?;
    Ok(hex(&buf))
}

/// 新签发的设备令牌：明文只交给客户端一次，库里存 `hash`。
pub struct IssuedToken {
    pub token: Secret,
    pub hash: [u8; 32],
}

/// 生成设备令牌。
pub fn issue_device_token() -> Result<IssuedToken> {
    let mut raw = Zeroizing::new([0u8; DEVICE_TOKEN_BYTES]);
    fill_random(raw.as_mut())?;
    Ok(IssuedToken {
        token: Secret::new(URL_SAFE_NO_PAD.encode(raw.as_ref())),
        hash: sha256(raw.as_ref()),
    })
}

/// 计算客户端出示的令牌的哈希；格式不对（不是 32 字节的 base64url）时返回 `None`。
pub fn hash_device_token(token: &str) -> Option<[u8; 32]> {
    let raw = Zeroizing::new(URL_SAFE_NO_PAD.decode(token.trim().as_bytes()).ok()?);
    (raw.len() == DEVICE_TOKEN_BYTES).then(|| sha256(&raw))
}

/// 生成设备 id：12 位小写字母和数字。
pub fn new_device_id() -> Result<String> {
    random_string(DEVICE_ID_LEN, DEVICE_ID_ALPHABET)
}

/// 生成配对码，形如 `7K3M-9XQ2`。
pub fn new_pairing_code() -> Result<Secret> {
    let raw = Zeroizing::new(random_string(PAIRING_CODE_LEN, PAIRING_ALPHABET)?);
    let half = PAIRING_CODE_LEN / 2;
    Ok(Secret::new(format!("{}-{}", &raw[..half], &raw[half..])))
}

/// 规整用户输入的配对码：去掉空白和连字符、转大写，`O`→`0`，`I` / `L`→`1`。
/// 长度或字符不对时返回 `None`。
pub fn normalize_pairing_code(input: &str) -> Option<Zeroizing<String>> {
    let mut out = Zeroizing::new(String::with_capacity(PAIRING_CODE_LEN));
    for ch in input.chars() {
        if ch.is_whitespace() || ch == '-' {
            continue;
        }
        let ch = match ch.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        if !ch.is_ascii() || !PAIRING_ALPHABET.contains(&(ch as u8)) {
            return None;
        }
        out.push(ch);
    }
    (out.len() == PAIRING_CODE_LEN).then_some(out)
}

/// 配对码的哈希（先规整）；格式不对时返回 `None`。
pub fn hash_pairing_code(input: &str) -> Option<[u8; 32]> {
    normalize_pairing_code(input).map(|code| sha256(code.as_bytes()))
}

fn random_string(len: usize, alphabet: &[u8; 32]) -> Result<String> {
    let mut raw = Zeroizing::new(vec![0u8; len]);
    fill_random(&mut raw)?;
    Ok(raw
        .iter()
        .map(|b| alphabet[usize::from(b & 0x1f)] as char)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_token_is_32_random_bytes_in_base64url() {
        let a = issue_device_token().unwrap();
        let b = issue_device_token().unwrap();
        assert_eq!(a.token.expose().len(), 43);
        assert!(
            a.token
                .expose()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert_ne!(a.token, b.token);
        assert_eq!(hash_device_token(a.token.expose()), Some(a.hash));
        assert_ne!(a.hash, b.hash);

        assert_eq!(hash_device_token("short"), None);
        assert_eq!(hash_device_token("not base64 !!"), None);
        assert_eq!(hash_device_token(&URL_SAFE_NO_PAD.encode([7u8; 31])), None);
    }

    #[test]
    fn pairing_code_is_readable_and_forgiving() {
        let code = new_pairing_code().unwrap();
        let text = code.expose();
        assert_eq!(text.len(), 9);
        assert_eq!(&text[4..5], "-");
        assert!(
            text.chars()
                .all(|c| c == '-' || PAIRING_ALPHABET.contains(&(c as u8)))
        );

        let canonical = hash_pairing_code("7K3M-9XQ0").unwrap();
        assert_eq!(hash_pairing_code("7k3m9xq0"), Some(canonical));
        assert_eq!(hash_pairing_code(" 7k3m - 9xqo "), Some(canonical));
        assert_eq!(
            hash_pairing_code("1111-1111"),
            hash_pairing_code("IiLl-1111")
        );
        assert_eq!(hash_pairing_code("7K3M-9XQ"), None);
        assert_eq!(hash_pairing_code("7K3M-9XQUU"), None);
        assert_eq!(hash_pairing_code("7K3M-9XQ中"), None);
    }

    #[test]
    fn device_id_uses_lowercase_alphabet() {
        let id = new_device_id().unwrap();
        assert_eq!(id.len(), DEVICE_ID_LEN);
        assert!(id.bytes().all(|c| DEVICE_ID_ALPHABET.contains(&c)));
        assert_ne!(id, new_device_id().unwrap());
    }

    #[test]
    fn constant_time_compare_and_hex() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00ab10");
        assert_eq!(random_hex(16).unwrap().len(), 32);
    }
}
