//! CardDAV 同步：把服务器地址簿与本地缓存对齐，并把本地改动写回服务器。
//!
//! 与 `mail/` 其他模块的约定一致：这里只做「网络 + 解析」，不碰数据库。
//! 落库由命令层调用 `MailStore` 完成，这样同步逻辑可以在没有数据库的情况下单测。
//!
//! 双向同步的冲突策略是「服务器优先 + etag 乐观锁」：
//! 写回时带 `If-Match`，服务器上那份已被别的客户端改过就返回 [`CardDavError::Conflict`]，
//! 由调用方提示用户而不是静默覆盖别人刚改的内容。

use chrono::Utc;

use crate::mail::carddav::client::{CardDavSession, DavResource};
use crate::mail::carddav::vcard::{
    build_vcard, effective_uid, normalize_address, parse_vcards, VCardContact,
};
use crate::mail::carddav::CardDavError;
use crate::mail::model::CardDavContact;

/// 一次全量同步的结果。
pub struct CardDavSyncResult {
    /// 本轮实际使用的地址簿集合地址（已写入配置，后续同步可直接复用）。
    pub book_url: String,
    pub contacts: Vec<CardDavContact>,
    /// 因内容畸形或取件失败被跳过的卡片数，供调用方展示「部分成功」。
    pub skipped: usize,
}

/// 解析本轮该用哪个地址簿集合地址。
///
/// 配置里已有 `book_url` 就直接复用：每次同步都重新发现集合要多一次 `PROPFIND`，
/// 而集合地址在服务端极少变动；只有首次同步或用户改了根地址才会重新发现。
pub fn resolve_book_url(
    session: &CardDavSession,
    saved_book_url: &str,
) -> Result<String, CardDavError> {
    if !saved_book_url.trim().is_empty() {
        return Ok(saved_book_url.trim().to_string());
    }
    choose_book_url(session.discover_addressbooks()?)
}

/// 从发现结果里选一本地址簿。抽成纯函数是为了让「选哪本」的规则可以脱离网络单测。
pub fn choose_book_url(mut books: Vec<String>) -> Result<String, CardDavError> {
    if books.is_empty() {
        return Err(CardDavError::NoAddressBook);
    }
    // 多本地址簿时取第一本：本地模型没有「地址簿」这一层，全部联系人落进同一张表，
    // 对用户来说「我的通讯录」就是一本，按顺序取第一本即可。
    Ok(books.remove(0))
}

/// 拉取整本地址簿并转成本地缓存行。
///
/// 单张卡片失败（取件报错、vCard 畸形、没有可用邮箱）只跳过该卡并计数：
/// 一本地址簿里有几百张卡，一张坏卡不该让整轮同步失败。
pub fn fetch_all_contacts(
    session: &CardDavSession,
    book_url: &str,
    account_id: &str,
) -> Result<CardDavSyncResult, CardDavError> {
    let resources = session.list_cards(book_url)?;
    let now = Utc::now();
    let mut contacts: Vec<CardDavContact> = Vec::with_capacity(resources.len());
    let mut skipped = 0usize;

    for resource in resources {
        match load_contact(session, &resource, account_id, now) {
            Ok(Some(contact)) => contacts.push(contact),
            Ok(None) => skipped += 1,
            Err(error) => {
                log::warn!("跳过无法读取的地址簿卡片 {}: {}", resource.href, error);
                skipped += 1;
            }
        }
    }

    Ok(CardDavSyncResult {
        book_url: book_url.to_string(),
        contacts,
        skipped,
    })
}

fn load_contact(
    session: &CardDavSession,
    resource: &DavResource,
    account_id: &str,
    now: chrono::DateTime<Utc>,
) -> Result<Option<CardDavContact>, CardDavError> {
    let body = session.get_card(&resource.href)?;
    let card = match parse_vcards(&body).into_iter().next() {
        Some(card) => card,
        None => return Ok(None),
    };
    Ok(build_contact_row(
        account_id,
        &resource.href,
        &card,
        resource.etag.as_deref().unwrap_or(""),
        now,
    ))
}

/// 把解析出的 vCard 转成落库行；地址非法时返回 `None`。
pub fn build_contact_row(
    account_id: &str,
    href: &str,
    card: &VCardContact,
    etag: &str,
    now: chrono::DateTime<Utc>,
) -> Option<CardDavContact> {
    let address = normalize_address(&card.address)?;
    Some(CardDavContact {
        account_id: account_id.to_string(),
        href: href.to_string(),
        uid: effective_uid(&card.uid, href),
        name: card.name.trim().to_string(),
        address,
        etag: etag.to_string(),
        updated_at: now,
    })
}

/// 新建卡片在服务器上的资源地址。
///
/// 用 `UID` 当文件名（服务端普遍这么做）：同一个人在不同设备上同步时，
/// 两端各自新建的同 UID 卡片会落到同一个 href，靠 `If-None-Match: *` 决出胜负，
/// 不会产生两份重复联系人。
pub fn new_card_href(book_url: &str, uid: &str) -> String {
    format!(
        "{}/{}.vcf",
        book_url.trim_end_matches('/'),
        sanitize_uid(uid)
    )
}

/// 把 `UID` 规整成可安全放进 URL 路径的文件名。
///
/// 只保留字母数字与 `-_.`：`UID` 常是 UUID，但服务端也可能下发带 `/`、`#`、空格的字符串，
/// 直接拼进路径会变成另一个资源甚至被截断成子目录。
fn sanitize_uid(uid: &str) -> String {
    let cleaned: String = uid
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "contact".to_string()
    } else {
        cleaned
    }
}

/// 新建或更新服务器上的一张卡片，返回服务器给出的新 `etag`。
///
/// `existing_etag` 为 `Some` 表示更新，用 `If-Match` 做乐观锁；
/// 为 `None` 表示新建，用 `If-None-Match: *` 避免覆盖同名资源。
pub fn push_contact(
    session: &CardDavSession,
    href: &str,
    contact: &CardDavContact,
    existing_etag: Option<&str>,
) -> Result<String, CardDavError> {
    let card = build_vcard(&contact.uid, &contact.name, &contact.address);
    let etag = session.put_card(href, &card, existing_etag)?;
    Ok(merge_etag(etag, existing_etag))
}

/// 合并服务端返回的 ETag 与本地旧 ETag。
///
/// 服务端没回 ETag 时退回旧值：留着旧 etag 至少还能在下一次写回时触发冲突检测，
/// 置空会让后续写入变成「无条件覆盖」，把乐观锁彻底关掉。
pub fn merge_etag(server_etag: Option<String>, existing_etag: Option<&str>) -> String {
    match server_etag {
        Some(value) if !value.trim().is_empty() => value,
        _ => existing_etag.unwrap_or("").to_string(),
    }
}

/// 删除服务器上的一张卡片。
pub fn remove_contact(
    session: &CardDavSession,
    href: &str,
    etag: Option<&str>,
) -> Result<(), CardDavError> {
    session.delete_card(href, etag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::carddav::client::normalize_base_url;

    #[test]
    fn resolve_book_url_prefers_saved_value() {
        let session = CardDavSession::connect("https://dav.example.com/addressbooks/user", "u", "p")
            .unwrap();
        assert_eq!(
            resolve_book_url(&session, " https://dav.example.com/addressbooks/user/contacts/ ")
                .unwrap(),
            "https://dav.example.com/addressbooks/user/contacts/",
            "已有集合地址时直接复用，不该再多打一次 PROPFIND"
        );
    }

    #[test]
    fn choose_book_url_reports_missing_address_book() {
        assert_eq!(
            choose_book_url(Vec::new()).unwrap_err().to_string(),
            CardDavError::NoAddressBook.to_string(),
            "发现结果为空时必须报「未找到地址簿」，不能返回空串让后续请求打到根地址"
        );
        assert_eq!(
            choose_book_url(vec![
                "https://dav.example.com/a/".to_string(),
                "https://dav.example.com/b/".to_string()
            ])
            .unwrap(),
            "https://dav.example.com/a/",
            "多本地址簿时固定取第一本，保证同步结果可重复"
        );
    }

    #[test]
    fn build_contact_row_falls_back_to_href_as_uid() {
        let card = VCardContact {
            uid: String::new(),
            name: "张三".to_string(),
            address: "zhangsan@example.com".to_string(),
        };
        let row = build_contact_row("acc-1", "/a.vcf", &card, "\"e1\"", Utc::now()).unwrap();
        assert_eq!(row.uid, "/a.vcf");
        assert_eq!(row.etag, "\"e1\"");
        assert_eq!(row.address, "zhangsan@example.com");
    }

    #[test]
    fn build_contact_row_rejects_bad_address() {
        let card = VCardContact {
            uid: "u1".to_string(),
            name: "坏地址".to_string(),
            address: "not-an-address".to_string(),
        };
        assert!(
            build_contact_row("acc-1", "/a.vcf", &card, "", Utc::now()).is_none(),
            "没有 @ 的地址进补全只会让人点出一个发不出去的收件人"
        );
    }

    #[test]
    fn new_card_href_sanitizes_uid() {
        assert_eq!(
            new_card_href("https://dav.example.com/books/contacts/", "uid-1"),
            "https://dav.example.com/books/contacts/uid-1.vcf"
        );
        assert_eq!(
            new_card_href("https://dav.example.com/books/contacts/", "a/b#c d"),
            "https://dav.example.com/books/contacts/a_b_c_d.vcf",
            "路径分隔符与空格必须替换，否则会拼出子目录或非法 URL"
        );
        assert_eq!(
            new_card_href("https://dav.example.com/books/contacts/", "  "),
            "https://dav.example.com/books/contacts/contact.vcf",
            "UID 全非法字符时要退化成一个固定文件名，不能产出空文件名"
        );
    }

    #[test]
    fn merge_etag_keeps_old_value_when_server_omits_it() {
        assert_eq!(
            merge_etag(Some("\"new\"".to_string()), Some("\"old\"")),
            "\"new\""
        );
        assert_eq!(
            merge_etag(None, Some("\"old\"")),
            "\"old\"",
            "服务端不回 ETag 时必须保留旧值，否则乐观锁失效、后续写入变成无条件覆盖"
        );
        assert_eq!(
            merge_etag(Some("  ".to_string()), Some("\"old\"")),
            "\"old\"",
            "空白 ETag 等同于没回"
        );
        assert_eq!(merge_etag(None, None), "");
    }

    #[test]
    fn normalize_base_url_strips_trailing_slash_for_href_join() {
        assert_eq!(
            normalize_base_url("https://dav.example.com/books/contacts/").unwrap(),
            "https://dav.example.com/books/contacts"
        );
    }
}