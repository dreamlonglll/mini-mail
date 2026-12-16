//! 轻量零依赖 XML 节点解析辅助（专为 WebDAV / CalDAV 响应设计）。
//!
//! 忽略任意 XML 命名空间前缀（如 `D:response`、`d:response`、`dav:response`、`C:calendar-data`），
//! 完整解码 XML 实体（`&amp;`、`&lt;`、`&gt;`、`&quot;`、`&apos;`、`&#...;`、`&#x...;`）与 `<![CDATA[...]]>`。

/// 一个轻量 XML 元素节点。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XmlNode {
    /// 剥离命名空间前缀并转为小写后的标签本地名（如 `response`、`href`、`calendar-data`）。
    pub local_name: String,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    /// 查找直接子节点（按本地名大小写不敏感匹配）。
    pub fn child(&self, local: &str) -> Option<&XmlNode> {
        let target = local.to_ascii_lowercase();
        self.children.iter().find(|c| c.local_name == target)
    }

    /// 遍历所有匹配本地名的直接子节点。
    pub fn children_named<'a>(&'a self, local: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        let target = local.to_ascii_lowercase();
        self.children.iter().filter(move |c| c.local_name == target)
    }

    /// 深度优先查找首个匹配本地名的后代节点。
    pub fn find_descendant(&self, local: &str) -> Option<&XmlNode> {
        let target = local.to_ascii_lowercase();
        self.find_descendant_lc(&target)
    }

    fn find_descendant_lc(&self, target: &str) -> Option<&XmlNode> {
        for c in &self.children {
            if c.local_name == target {
                return Some(c);
            }
            if let Some(found) = c.find_descendant_lc(target) {
                return Some(found);
            }
        }
        None
    }

    /// 收集所有匹配本地名的后代节点。
    pub fn find_all_descendants(&self, local: &str) -> Vec<&XmlNode> {
        let target = local.to_ascii_lowercase();
        let mut out = Vec::new();
        self.collect_descendants(&target, &mut out);
        out
    }

    fn collect_descendants<'a>(&'a self, target: &str, out: &mut Vec<&'a XmlNode>) {
        for c in &self.children {
            if c.local_name == target {
                out.push(c);
            }
            c.collect_descendants(target, out);
        }
    }

    /// 返回节点自身的纯文本（含直接子节点文本拼接，已解码实体）。
    pub fn text_trimmed(&self) -> &str {
        self.text.trim()
    }
}

/// 解析整段 XML 文本为虚拟根节点（其 `children` 包含顶层元素）。
pub fn parse_xml(input: &str) -> XmlNode {
    let mut stack: Vec<XmlNode> = vec![XmlNode {
        local_name: "#root".into(),
        text: String::new(),
        children: Vec::new(),
    }];
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'<' {
            // 注释 <!-- ... -->
            if input[i..].starts_with("<!--") {
                if let Some(end) = input[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            // CDATA <![CDATA[ ... ]]>
            if input[i..].starts_with("<![CDATA[") {
                if let Some(end) = input[i + 9..].find("]]>") {
                    let cdata = &input[i + 9..i + 9 + end];
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(cdata);
                    }
                    i = i + 9 + end + 3;
                    continue;
                }
                break;
            }
            // 处理指令 <?...?> 或 <!DOCTYPE ...>
            if input[i..].starts_with("<?") || input[i..].starts_with("<!") {
                if let Some(end) = input[i..].find('>') {
                    i += end + 1;
                    continue;
                }
                break;
            }
            // 寻找闭合 '>'（跳过引号内的 '>'）
            let Some(gt_rel) = find_tag_end(&input[i + 1..]) else {
                break;
            };
            let tag_inner = input[i + 1..i + 1 + gt_rel].trim();
            i = i + 1 + gt_rel + 1;

            if let Some(close_name) = tag_inner.strip_prefix('/') {
                let target = local_tag_name(close_name);
                // 向上匹配弹出，容忍个别服务商略过闭合标签。
                if let Some(pos) = stack
                    .iter()
                    .rposition(|n| n.local_name == target)
                    .filter(|&p| p > 0)
                {
                    while stack.len() > pos {
                        if let Some(finished) = stack.pop()
                            && let Some(parent) = stack.last_mut()
                        {
                            parent.children.push(finished);
                        }
                    }
                }
            } else {
                let self_closing = tag_inner.ends_with('/');
                let header = tag_inner.trim_end_matches('/').trim();
                let raw_name = header.split_whitespace().next().unwrap_or("");
                let local = local_tag_name(raw_name);
                if local.is_empty() {
                    continue;
                }
                let node = XmlNode {
                    local_name: local,
                    text: String::new(),
                    children: Vec::new(),
                };
                if self_closing {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    }
                } else if stack.len() < 128 {
                    stack.push(node);
                }
            }
        } else {
            let next_lt = input[i..].find('<').map_or(len, |off| i + off);
            let raw_text = &input[i..next_lt];
            if !raw_text.is_empty()
                && let Some(top) = stack.last_mut()
            {
                top.text.push_str(&unescape_xml(raw_text));
            }
            i = next_lt;
        }
    }

    while stack.len() > 1 {
        if let Some(finished) = stack.pop()
            && let Some(parent) = stack.last_mut()
        {
            parent.children.push(finished);
        }
    }
    stack.pop().unwrap_or_default()
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, &b) in s.as_bytes().iter().enumerate() {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), b2) if q == b2 => quote = None,
            (None, b'>') => return Some(idx),
            _ => {}
        }
    }
    None
}

fn local_tag_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let local = trimmed.rsplit_once(':').map_or(trimmed, |(_, r)| r);
    local.to_ascii_lowercase()
}

/// 解码常见 XML 命名实体与数字字符引用。
pub fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            break;
        };
        let entity = &rest[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            s if s.starts_with("#x") || s.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&s[2..], 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                }
            }
            s if s.starts_with('#') => {
                if let Ok(code) = s[1..].parse::<u32>()
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                }
            }
            other => {
                out.push('&');
                out.push_str(other);
                out.push(';');
            }
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// 对 XML 文本节点做实体转义（构造 CalDAV 请求体时使用）。
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_caldav_multistatus_with_namespaces_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/ev1.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>&quot;etag-123&quot;</D:getetag>
        <C:calendar-data><![CDATA[BEGIN:VCALENDAR
SUMMARY:A & B
END:VCALENDAR]]></C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;

        let root = parse_xml(xml);
        let responses = root.find_all_descendants("response");
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].find_descendant("href").unwrap().text_trimmed(),
            "/cal/ev1.ics"
        );
        assert_eq!(
            responses[0]
                .find_descendant("getetag")
                .unwrap()
                .text_trimmed(),
            "\"etag-123\""
        );
        assert!(
            responses[0]
                .find_descendant("calendar-data")
                .unwrap()
                .text_trimmed()
                .contains("SUMMARY:A & B")
        );
    }
}
