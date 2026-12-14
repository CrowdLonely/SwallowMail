//! vCard 解析与生成：纯函数模块，不做网络与数据库访问。
//!
//! 只取通讯录同步真正需要的四个字段（`UID` / `FN` / `N` / `EMAIL`），其余属性原样忽略：
//! 照片、地址、电话在我们的联系人模型里没有落点，解析它们只会白白增加出错面。
//!
//! 两个必须处理的现实细节：
//! 1. **折行（folding）**：vCard 规定长行在物理换行处折叠，续行以一个空格或制表符开头。
//!    不还原折行，稍长一点的名字就会被截断成两半；
//! 2. **引号可打印编码（quoted-printable）**：vCard 3.0 时代的中文名字常写成
//!    `=E5=BC=A0=E4=B8=89`，不解码就只能看到一串等号与十六进制。

/// 一条可落库的联系人。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VCardContact {
    /// vCard 的 `UID`，服务器缺失时为空串，由调用方按 `href` 兜底生成。
    pub uid: String,
    pub name: String,
    pub address: String,
}

/// 解析一段可能包含多张 vCard 的文本（服务器一次返回整个地址簿时就是这种形态）。
///
/// 缺邮箱地址的卡片直接丢弃：没有地址的联系人在写信补全里毫无用处，
/// 保留它只会让列表出现点不动的空条目。
pub fn parse_vcards(body: &str) -> Vec<VCardContact> {
    let lines = unfold_lines(body);
    let mut cards: Vec<VCardContact> = Vec::new();
    let mut current: Option<VCardContact> = None;
    let mut full_name: Option<String> = None;
    let mut structured_name: Option<String> = None;

    for line in lines {
        let (name, params, value) = split_property(&line);
        match name.as_str() {
            "BEGIN" => {
                current = Some(VCardContact {
                    uid: String::new(),
                    name: String::new(),
                    address: String::new(),
                });
                full_name = None;
                structured_name = None;
            }
            "END" => {
                if let Some(mut card) = current.take() {
                    if !card.address.is_empty() {
                        // FN 优先，缺失时退回由 N 拼出来的名字
                        card.name = full_name
                            .take()
                            .or_else(|| structured_name.take())
                            .unwrap_or_default();
                        cards.push(card);
                    }
                }
            }
            "UID" => {
                if let Some(card) = current.as_mut() {
                    card.uid = decode_value(&params, &value).trim().to_string();
                }
            }
            "FN" => {
                let decoded = decode_value(&params, &value).trim().to_string();
                if !decoded.is_empty() {
                    full_name = Some(decoded);
                }
            }
            "N" => {
                let decoded = decode_value(&params, &value);
                let built = name_from_structured(&decoded);
                if !built.is_empty() {
                    structured_name = Some(built);
                }
            }
            "EMAIL" => {
                if let Some(card) = current.as_mut() {
                    // 多邮箱只取第一个：本地模型一条联系人只对应一个地址，
                    // 取第一个与大多数客户端的「首选邮箱」语义一致。
                    if card.address.is_empty() {
                        card.address = decode_value(&params, &value).trim().to_string();
                    }
                }
            }
            _ => {}
        }
    }

    cards
}

/// 生成一张最小可用的 vCard 3.0 文本。
///
/// 用 3.0 而不是 4.0：3.0 是各服务端兼容性最好的版本，
/// 4.0 的部分属性在旧服务端会被拒收。
pub fn build_vcard(uid: &str, name: &str, address: &str) -> String {
    let escaped_name = escape_value(name);
    format!(
        "BEGIN:VCARD\r\n\
         VERSION:3.0\r\n\
         UID:{}\r\n\
         FN:{}\r\n\
         N:{};;;;\r\n\
         EMAIL;TYPE=INTERNET:{}\r\n\
         END:VCARD\r\n",
        escape_value(uid),
        escaped_name,
        escaped_name,
        escape_value(address)
    )
}

/// 还原物理折行，得到逻辑行。
///
/// 除标准的「续行以空格/制表符开头」之外，还要处理引号可打印编码的软换行：
/// QP 用行尾的 `=` 表示「下一行是同一属性的延续」，这类续行不带前导空格。
/// 只对确实声明了 `ENCODING=QUOTED-PRINTABLE` 的行做软换行合并，
/// 避免把 base64 值末尾的 `=` 误当成续行标记。
fn unfold_lines(body: &str) -> Vec<String> {
    let mut logical: Vec<String> = Vec::new();
    for raw in body.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(last) = logical.last_mut() {
            if line.starts_with(' ') || line.starts_with('\t') {
                last.push_str(&line[1..]);
                continue;
            }
            if last.ends_with('=')
                && last.to_ascii_uppercase().contains("QUOTED-PRINTABLE")
            {
                last.pop();
                last.push_str(line);
                continue;
            }
        }
        if line.is_empty() {
            continue;
        }
        logical.push(line.to_string());
    }
    logical
}

/// 拆出一行属性名、参数串与原始值。
///
/// 属性名可能带分组前缀（`item1.EMAIL`），必须取最后一个点之后的部分，
/// 否则按分组写邮箱的服务器（Apple 通讯录常见）会被全部漏掉。
fn split_property(line: &str) -> (String, String, String) {
    let colon = match line.find(':') {
        Some(index) => index,
        None => return (String::new(), String::new(), String::new()),
    };
    let left = &line[..colon];
    let value = &line[colon + 1..];
    let mut parts = left.splitn(2, ';');
    let raw_name = parts.next().unwrap_or("");
    let name = raw_name
        .rsplit('.')
        .next()
        .unwrap_or(raw_name)
        .trim()
        .to_ascii_uppercase();
    let params = parts.next().unwrap_or("").to_string();
    (name, params, value.to_string())
}

/// 按参数声明解码属性值（目前只处理引号可打印编码），再还原转义字符。
fn decode_value(params: &str, value: &str) -> String {
    let decoded = if params.to_ascii_uppercase().contains("QUOTED-PRINTABLE") {
        decode_quoted_printable(value)
    } else {
        value.to_string()
    };
    unescape_value(&decoded)
}

/// 解码引号可打印编码。
///
/// 非法转义序列原样保留：宁可显示成 `=ZZ` 也不要吞掉字符，
/// 吞掉会让用户完全看不出原文是什么。
pub fn decode_quoted_printable(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'=' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
            {
                // 连续解码成字节流再整体转 UTF-8：中文名字是多字节序列，
                // 逐个转字符会把一个汉字拆成三个乱码字符
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 还原 vCard 值的转义：`\\`、`\;`、`\,`、`\n`。
fn unescape_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// 转义 vCard 值里的保留字符。
pub fn escape_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

/// 由结构化姓名 `N:姓;名;中间名;前缀;后缀` 拼出展示名。
///
/// 中文与西文顺序不同：`N` 的排列固定是「姓在前」，直接照搬会得到「张 三」，
/// 因此按「名 + 姓」拼，缺失某段时自动退化。
fn name_from_structured(value: &str) -> String {
    let parts: Vec<&str> = value.split(';').collect();
    let family = parts.first().copied().unwrap_or("").trim();
    let given = parts.get(1).copied().unwrap_or("").trim();
    match (given.is_empty(), family.is_empty()) {
        (false, false) => format!("{} {}", given, family),
        (false, true) => given.to_string(),
        (true, false) => family.to_string(),
        (true, true) => String::new(),
    }
}

/// 由 `href` 与 `uid` 生成一张卡片的落库键。
///
/// 服务器没给 `UID` 时用 `href` 兜底：`href` 在地址簿内唯一且跨会话稳定，
/// 比随机 UUID 更适合作为去重键。
pub fn effective_uid(uid: &str, href: &str) -> String {
    let trimmed = uid.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    href.trim().to_string()
}

/// 校验并规整用户输入的邮箱地址，非法时返回 `None`。
///
/// 只做最小校验（一个 `@`、两侧非空、无空白）：通讯录地址不要求 DNS 可解析，
/// 过度校验会把合法的内网地址挡在门外。
pub fn normalize_address(address: &str) -> Option<String> {
    let trimmed = address.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    let mut parts = trimmed.split('@');
    let local = parts.next()?;
    let domain = parts.next()?;
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 由邮箱地址推导一个稳定的 `UID`。
///
/// 用地址推导而不是随机 UUID：同一个人在两台设备上分别新建时，
/// 推导出的 `UID` 相同，服务端文件名也就相同，靠 `If-None-Match` 只会留下一张卡片，
/// 不会出现「同步两次变成两个重复联系人」。
pub fn derive_uid(address: &str) -> String {
    let lowered = address.trim().to_lowercase();
    let mut out = String::with_capacity(lowered.len() + 4);
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if ch == '@' {
            out.push_str("-at-");
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "contact".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vcards_reads_name_and_address() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "VERSION:3.0\r\n",
            "UID:uid-1\r\n",
            "FN:张三\r\n",
            "EMAIL;TYPE=INTERNET:zhangsan@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].uid, "uid-1");
        assert_eq!(cards[0].name, "张三");
        assert_eq!(cards[0].address, "zhangsan@example.com");
    }

    #[test]
    fn parse_vcards_unfolds_continuation_lines() {
        let body = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:一个很长的\r\n 名字\r\nEMAIL:a@example.com\r\nEND:VCARD\r\n";
        let cards = parse_vcards(body);
        assert_eq!(
            cards[0].name, "一个很长的名字",
            "续行以空格开头，还原时必须丢掉这个空格，否则名字中间会多一个空格"
        );
    }

    #[test]
    fn parse_vcards_decodes_quoted_printable_name() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "VERSION:3.0\r\n",
            "FN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=E5=BC=A0=E4=B8=89\r\n",
            "EMAIL:qp@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards[0].name, "张三", "多字节序列必须逐字节拼回 UTF-8");
    }

    #[test]
    fn parse_vcards_decodes_quoted_printable_soft_line_break() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "FN;ENCODING=QUOTED-PRINTABLE:=E5=BC=A0=\r\n",
            "=E4=B8=89\r\n",
            "EMAIL:soft@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(
            cards[0].name, "张三",
            "行尾的 = 是软换行，不合并会解出半个字符"
        );
    }

    #[test]
    fn parse_vcards_uses_structured_name_when_fn_missing() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "N:张;三;;;\r\n",
            "EMAIL:ns@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards[0].name, "三 张");
    }

    #[test]
    fn parse_vcards_skips_cards_without_email() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "FN:无邮箱\r\n",
            "END:VCARD\r\n",
            "BEGIN:VCARD\r\n",
            "FN:有邮箱\r\n",
            "EMAIL:has@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards.len(), 1, "没有地址的卡片在写信补全里点不动，必须丢弃");
        assert_eq!(cards[0].address, "has@example.com");
    }

    #[test]
    fn parse_vcards_ignores_group_prefix() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "item1.FN:Apple 联系人\r\n",
            "item1.EMAIL;TYPE=INTERNET:apple@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards[0].name, "Apple 联系人");
        assert_eq!(cards[0].address, "apple@example.com");
    }

    #[test]
    fn parse_vcards_reads_multiple_cards() {
        let body = concat!(
            "BEGIN:VCARD\r\nFN:A\r\nEMAIL:a@example.com\r\nEND:VCARD\r\n",
            "BEGIN:VCARD\r\nFN:B\r\nEMAIL:b@example.com\r\nEND:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards.len(), 2);
    }

    #[test]
    fn parse_vcards_unescapes_separators_in_name() {
        let body = concat!(
            "BEGIN:VCARD\r\n",
            "FN:张\\,三\\;研发\r\n",
            "EMAIL:escape@example.com\r\n",
            "END:VCARD\r\n",
        );
        let cards = parse_vcards(body);
        assert_eq!(cards[0].name, "张,三;研发");
    }

    #[test]
    fn build_vcard_escapes_reserved_characters() {
        let card = build_vcard("uid-9", "李,四", "lisi@example.com");
        assert!(card.starts_with("BEGIN:VCARD\r\n"));
        assert!(card.contains("FN:李\\,四"), "逗号必须转义，否则服务器会当成列表分隔符");
        assert!(card.contains("UID:uid-9"));
        assert!(card.ends_with("END:VCARD\r\n"));
    }

    #[test]
    fn build_vcard_round_trips_through_parser() {
        let card = build_vcard("uid-rt", "王 五", "wangwu@example.com");
        let parsed = parse_vcards(&card);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].uid, "uid-rt");
        assert_eq!(parsed[0].name, "王 五");
        assert_eq!(parsed[0].address, "wangwu@example.com");
    }

    #[test]
    fn effective_uid_falls_back_to_href() {
        assert_eq!(effective_uid("uid-1", "/a/b.vcf"), "uid-1");
        assert_eq!(
            effective_uid("  ", "/a/b.vcf"),
            "/a/b.vcf",
            "服务器没给 UID 时必须用 href 兜底，否则每轮同步都会当成新联系人"
        );
    }

    #[test]
    fn normalize_address_rejects_malformed_values() {
        assert_eq!(
            normalize_address(" a@example.com "),
            Some("a@example.com".to_string())
        );
        assert_eq!(normalize_address("a b@example.com"), None);
        assert_eq!(normalize_address("a@@example.com"), None);
        assert_eq!(normalize_address("@example.com"), None);
        assert_eq!(normalize_address("a@"), None);
        assert_eq!(normalize_address(""), None);
    }

    #[test]
    fn decode_quoted_printable_keeps_invalid_escape() {
        assert_eq!(decode_quoted_printable("=ZZabc"), "=ZZabc");
        assert_eq!(decode_quoted_printable("plain"), "plain");
    }

    #[test]
    fn derive_uid_is_stable_and_url_safe() {
        assert_eq!(derive_uid(" ZhangSan@Example.com "), "zhangsan-at-example_com");
        assert_eq!(
            derive_uid("ZhangSan@Example.com"),
            derive_uid("zhangsan@example.com"),
            "大小写不同必须得到同一个 UID，否则同一个人的两张卡片会在服务器上并存"
        );
        assert_eq!(derive_uid(""), "contact");
        assert!(
            !derive_uid("a/b c@x.com").contains(['/', ' ']),
            "UID 会被拼进 URL 路径，不能留路径分隔符与空格"
        );
    }
}