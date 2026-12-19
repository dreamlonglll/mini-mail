//! IMAP Modified UTF-7（RFC 3501 §5.1.3）文件夹名编解码：`项目/2026` ↔ `&mO53rg-/2026`。

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;

/// 把 UTF-8 文件夹名编码成 Modified UTF-7（线上传输用）。
pub fn encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending: Vec<u16> = Vec::new();
    for ch in input.chars() {
        if (0x20..=0x7e).contains(&(ch as u32)) {
            flush(&mut out, &mut pending);
            if ch == '&' {
                out.push_str("&-");
            } else {
                out.push(ch);
            }
        } else {
            let mut units = [0u16; 2];
            pending.extend_from_slice(ch.encode_utf16(&mut units));
        }
    }
    flush(&mut out, &mut pending);
    out
}

fn flush(out: &mut String, pending: &mut Vec<u16>) {
    if pending.is_empty() {
        return;
    }
    let mut bytes = Vec::with_capacity(pending.len() * 2);
    for unit in pending.drain(..) {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    out.push('&');
    out.push_str(&STANDARD_NO_PAD.encode(&bytes).replace('/', ","));
    out.push('-');
}

/// 把 Modified UTF-7 解码成 UTF-8；不合法的片段原样保留。
pub fn decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(dash) = after.find('-') else {
            out.push_str(&rest[amp..]);
            return out;
        };
        let encoded = &after[..dash];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let standard = encoded.replace(',', "/");
            match STANDARD_NO_PAD.decode(standard.as_bytes()) {
                Ok(bytes) if bytes.len() % 2 == 0 => {
                    let units: Vec<u16> = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u16::from_be_bytes(*pair))
                        .collect();
                    out.push_str(&String::from_utf16_lossy(&units));
                }
                _ => {
                    out.push('&');
                    out.push_str(encoded);
                    out.push('-');
                }
            }
        }
        rest = &after[dash + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_chinese_and_ampersand() {
        assert_eq!(encode("INBOX"), "INBOX");
        assert_eq!(encode("R&D"), "R&-D");
        assert_eq!(decode("R&-D"), "R&D");
        assert_eq!(encode("已发送"), "&XfJT0ZAB-");
        for name in ["项目/2026", "草稿箱", "Trash & Spam", "😀 表情"] {
            let enc = encode(name);
            assert!(enc.is_ascii(), "{enc}");
            assert_eq!(decode(&enc), name);
        }
    }
}
