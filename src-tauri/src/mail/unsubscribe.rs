//! `List-Unsubscribe` 一键退订的纯函数校验。
//!
//! 解析头原文放在前端（`src/utils/unsubscribe.ts`）：退订按钮显示与否是纯 UI 决策，
//! 不需要为每次打开邮件多一次命令往返。这里只保留「真要对外发请求」前必须做的校验，
//! 因为一旦校验失守就是拿用户的网络身份去请求任意地址。

/// 校验一键退订目标地址，返回去掉首尾空白后的原文。
///
/// 只放行 http/https：`file:`、`javascript:` 之类会变成读取本地文件或执行脚本；
/// 主机名必须非空，避免 `https:///path` 这种畸形串被 ureq 解释成别的主机。
pub fn validate_unsubscribe_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("退订地址为空".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or_else(|| "退订地址必须是 http 或 https 链接".to_string())?;
    // 主机名到第一个路径/查询/片段分隔符为止
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    if host.is_empty() {
        return Err("退订地址缺少主机名".to_string());
    }
    // 返回原文而不是小写串：路径与查询参数可能区分大小写
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_and_http() {
        assert_eq!(
            validate_unsubscribe_url(" https://example.com/u?id=1 ").unwrap(),
            "https://example.com/u?id=1"
        );
        assert_eq!(
            validate_unsubscribe_url("http://example.com/unsub").unwrap(),
            "http://example.com/unsub"
        );
        // 大小写混合的协议头也要认，且不改写原始路径
        assert_eq!(
            validate_unsubscribe_url("HTTPS://Example.COM/UnSub?ID=A").unwrap(),
            "HTTPS://Example.COM/UnSub?ID=A"
        );
    }

    #[test]
    fn rejects_other_schemes() {
        assert!(validate_unsubscribe_url("file:///c:/windows/win.ini").is_err());
        assert!(validate_unsubscribe_url("javascript:alert(1)").is_err());
        assert!(validate_unsubscribe_url("mailto:u@example.com").is_err());
        assert!(validate_unsubscribe_url("").is_err());
    }

    #[test]
    fn rejects_missing_host() {
        assert!(validate_unsubscribe_url("https://").is_err());
        assert!(validate_unsubscribe_url("https:///path/only").is_err());
        assert!(validate_unsubscribe_url("https://?a=1").is_err());
    }

    #[test]
    fn ignores_userinfo_when_checking_host() {
        assert!(validate_unsubscribe_url("https://user@/path").is_err());
        assert!(validate_unsubscribe_url("https://user@example.com/u").is_ok());
    }
}