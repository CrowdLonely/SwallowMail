//! CardDAV 客户端：WebDAV 请求编排与 multistatus 解析。
//!
//! 用 ureq 而不是 reqwest：项目里 OAuth2 已经用 ureq，多引一套 HTTP 栈只会多一份 TLS 配置。
//! 所有请求都带显式超时——地址簿服务器一旦无响应，同步线程不能无限挂住。

use std::time::Duration;

use base64::Engine;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::mail::carddav::CardDavError;

/// 单次请求超时：通讯录体积远小于邮件，30 秒足够，超过即视为服务器异常。
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// 查地址簿集合：只要 `resourcetype`，靠它判断某个 href 是不是地址簿。
const PROPFIND_ADDRESSBOOK_BODY: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
    "<d:propfind xmlns:d=\"DAV:\"><d:prop>",
    "<d:resourcetype/><d:displayname/>",
    "</d:prop></d:propfind>"
);

/// 列卡片：`getetag` 是后续冲突检测的依据，必须一起取回来。
const PROPFIND_CARDS_BODY: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
    "<d:propfind xmlns:d=\"DAV:\"><d:prop><d:getetag/></d:prop></d:propfind>"
);

/// 一个 WebDAV 资源（地址簿集合或一张 vCard）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DavResource {
    /// 服务器返回的原始 href，可能是绝对路径也可能是完整 URL。
    pub href: String,
    pub etag: Option<String>,
    pub is_addressbook: bool,
}

/// 一次 CardDAV 会话：持有认证信息与地址簿根地址，可复用连接。
pub struct CardDavSession {
    auth: String,
    base: String,
}

impl CardDavSession {
    /// 建立会话。这里不发任何请求，真正的连通性由 `discover_addressbooks` 验证——
    /// 把「配置合法性校验」和「网络可用性验证」分开，前端才能在保存配置时先做格式校验。
    pub fn connect(url: &str, username: &str, password: &str) -> Result<Self, CardDavError> {
        let base = normalize_base_url(url)?;
        let credentials = format!("{}:{}", username, password);
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        );
        Ok(Self { auth, base })
    }

    #[cfg(test)]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// 找出所有可写的地址簿集合地址（带尾斜杠）。
    pub fn discover_addressbooks(&self) -> Result<Vec<String>, CardDavError> {
        let body = self.propfind(&self.base, "1", PROPFIND_ADDRESSBOOK_BODY)?;
        let mut found: Vec<String> = Vec::new();
        for resource in parse_multistatus(&body) {
            if !resource.is_addressbook {
                continue;
            }
            let mut url = absolutize(&self.base, &resource.href);
            // 集合地址统一补尾斜杠：后续 PROPFIND 直接打在集合上，缺斜杠部分服务端会 301，
            // 而重定向对非 GET 方法并不总是被保留
            if !url.ends_with('/') {
                url.push('/');
            }
            if !found.contains(&url) {
                found.push(url);
            }
        }
        if found.is_empty() {
            return Err(CardDavError::NoAddressBook);
        }
        Ok(found)
    }

    /// 列出一本地址簿里的所有卡片，`href` 已转成完整 URL。
    pub fn list_cards(&self, book_url: &str) -> Result<Vec<DavResource>, CardDavError> {
        let body = self.propfind(book_url, "1", PROPFIND_CARDS_BODY)?;
        let book = book_url.trim_end_matches('/').to_string();
        let mut cards: Vec<DavResource> = Vec::new();
        for mut resource in parse_multistatus(&body) {
            let url = absolutize(&self.base, &resource.href);
            // Depth 1 会连集合自身一起返回，它没有 etag，要排掉
            if url.trim_end_matches('/') == book {
                continue;
            }
            resource.href = url;
            cards.push(resource);
        }
        Ok(cards)
    }

    /// 取一张卡片的原始 vCard 文本。
    pub fn get_card(&self, href: &str) -> Result<String, CardDavError> {
        let response = self.request("GET", href).call().map_err(map_error)?;
        response
            .into_string()
            .map_err(|error| CardDavError::ProtocolError(error.to_string()))
    }

    /// 写回一张卡片。
    ///
    /// `etag` 为 `Some` 表示更新已有资源，用 `If-Match` 做乐观锁；
    /// 为 `None` 表示新建，用 `If-None-Match: *` 保证不会覆盖别人的同名卡片。
    pub fn put_card(
        &self,
        href: &str,
        card: &str,
        etag: Option<&str>,
    ) -> Result<Option<String>, CardDavError> {
        let request = self
            .request("PUT", href)
            .set("Content-Type", "text/vcard; charset=utf-8");
        let request = match etag {
            Some(etag) => request.set("If-Match", etag),
            None => request.set("If-None-Match", "*"),
        };
        let response = request.send_string(card).map_err(map_error)?;
        Ok(response.header("etag").map(|value| value.to_string()))
    }

    /// 删除一张卡片，同样用 `If-Match` 防止删掉已被别人改过的新版本。
    pub fn delete_card(&self, href: &str, etag: Option<&str>) -> Result<(), CardDavError> {
        let request = self.request("DELETE", href);
        let request = match etag {
            Some(etag) => request.set("If-Match", etag),
            None => request,
        };
        request.call().map_err(map_error)?;
        Ok(())
    }

    fn request(&self, method: &str, url: &str) -> ureq::Request {
        ureq::request(method, url)
            .timeout(IO_TIMEOUT)
            .set("Authorization", &self.auth)
    }

    fn propfind(&self, url: &str, depth: &str, body: &str) -> Result<String, CardDavError> {
        let response = self
            .request("PROPFIND", url)
            .set("Depth", depth)
            .set("Content-Type", "application/xml; charset=utf-8")
            .send_string(body)
            .map_err(map_error)?;
        response
            .into_string()
            .map_err(|error| CardDavError::ProtocolError(error.to_string()))
    }
}

/// 把 ureq 错误映射成协议层错误。
///
/// 401/403 单独归为认证失败：用户看到「认证失败」才知道去改密码，
/// 看到「HTTP 401」只会以为是程序坏了。
fn map_error(error: ureq::Error) -> CardDavError {
    match error {
        ureq::Error::Status(401 | 403, _) => {
            CardDavError::AuthFailed("用户名或密码被服务器拒绝".to_string())
        }
        ureq::Error::Status(412, _) => CardDavError::Conflict,
        ureq::Error::Status(code, _) => {
            CardDavError::ProtocolError(format!("服务器返回 HTTP {}", code))
        }
        ureq::Error::Transport(transport) => CardDavError::ConnectionFailed(transport.to_string()),
    }
}

/// 校验用户填的地址簿地址：必须是 http/https，且去掉尾部斜杠便于拼接。
pub fn normalize_base_url(url: &str) -> Result<String, CardDavError> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(CardDavError::ProtocolError("地址簿地址不能为空".to_string()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(CardDavError::ProtocolError(
            "地址必须以 http:// 或 https:// 开头".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// 把服务器给的 href 转成完整 URL。
///
/// href 可能是完整 URL、绝对路径，也可能是相对路径，三种都要认：
/// 不同服务端（Nextcloud / Radicale / iCloud）返回的形态并不一致。
pub fn absolutize(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    let (scheme, rest) = match base.find("://") {
        Some(index) => (&base[..index], &base[index + 3..]),
        None => return href.to_string(),
    };
    let authority = rest.split('/').next().unwrap_or("");
    if let Some(protocol_relative) = href.strip_prefix("//") {
        return format!("{}://{}", scheme, protocol_relative);
    }
    if href.starts_with('/') {
        return format!("{}://{}{}", scheme, authority, href);
    }
    // 相对路径按「base 所在目录」解析
    let base_path = rest.splitn(2, '/').nth(1).unwrap_or("");
    let dir = match base_path.rfind('/') {
        Some(index) => &base_path[..=index],
        None => "",
    };
    format!("{}://{}/{}{}", scheme, authority, dir, href)
}

/// 解析 `207 Multi-Status` 响应体，抽出每个 `response` 的 href、etag 与地址簿标记。
///
/// 只认元素本地名（`local_name`），不匹配 `d:` 前缀：前缀由命名空间声明决定，
/// 各家服务端写法不统一。解析失败时返回已解析到的部分而不是整体报错，
/// 半份联系人也好过一条都没有。
pub fn parse_multistatus(xml: &str) -> Vec<DavResource> {
    let mut reader = Reader::from_str(xml);
    let mut resources: Vec<DavResource> = Vec::new();
    let mut current: Option<DavResource> = None;
    let mut in_resource_type = false;
    let mut capturing: Option<bool> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    "response" => current = Some(DavResource::default()),
                    "href" => capturing = Some(true),
                    "getetag" => capturing = Some(false),
                    "resourcetype" => in_resource_type = true,
                    "addressbook" if in_resource_type => mark_addressbook(&mut current),
                    _ => {}
                }
            }
            Ok(Event::Empty(event)) => {
                if event.local_name().as_ref() == "addressbook" && in_resource_type {
                    mark_addressbook(&mut current);
                }
            }
            Ok(Event::Text(event)) => {
                if let (Some(flag), Some(resource)) = (capturing, current.as_mut()) {
                    let content = event.xml10_content();
                    let text = quick_xml::escape::unescape(content.as_ref())
                        .map(|decoded| decoded.into_owned())
                        .unwrap_or_else(|_| content.to_string());
                    if flag {
                        resource.href.push_str(&text);
                    } else {
                        resource
                            .etag
                            .get_or_insert_with(String::new)
                            .push_str(&text);
                    }
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    "href" => {
                        capturing = None;
                        if let Some(resource) = current.as_mut() {
                            resource.href = resource.href.trim().to_string();
                        }
                    }
                    "getetag" => {
                        capturing = None;
                        if let Some(resource) = current.as_mut() {
                            resource.etag = resource.etag.take().map(|value| value.trim().to_string());
                        }
                    }
                    "resourcetype" => in_resource_type = false,
                    "response" => {
                        if let Some(resource) = current.take() {
                            resources.push(resource);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    resources
}

fn mark_addressbook(current: &mut Option<DavResource>) {
    if let Some(resource) = current.as_mut() {
        resource.is_addressbook = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MULTISTATUS: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<d:multistatus xmlns:d=\"DAV:\">\n",
        "  <d:response>\n",
        "    <d:href>/addressbooks/user/contacts/</d:href>\n",
        "    <d:propstat><d:prop>\n",
        "      <d:resourcetype><d:collection/><d:addressbook/></d:resourcetype>\n",
        "      <d:displayname>Contacts</d:displayname>\n",
        "    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>\n",
        "  </d:response>\n",
        "  <d:response>\n",
        "    <d:href>/addressbooks/user/contacts/abc.vcf</d:href>\n",
        "    <d:propstat><d:prop>\n",
        "      <d:getetag>\"etag-1\"</d:getetag>\n",
        "    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>\n",
        "  </d:response>\n",
        "</d:multistatus>\n",
    );

    #[test]
    fn parse_multistatus_reads_href_etag_and_addressbook_flag() {
        let resources = parse_multistatus(MULTISTATUS);
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].href, "/addressbooks/user/contacts/");
        assert!(resources[0].is_addressbook, "集合带 addressbook 子元素即地址簿");
        assert_eq!(resources[0].etag, None);
        assert_eq!(resources[1].href, "/addressbooks/user/contacts/abc.vcf");
        assert!(!resources[1].is_addressbook);
        assert_eq!(resources[1].etag.as_deref(), Some("\"etag-1\""));
    }

    #[test]
    fn parse_multistatus_handles_empty_elements_and_prefixless_xml() {
        let xml = concat!(
            "<multistatus xmlns=\"DAV:\">",
            "<response><href>/a.vcf</href>",
            "<propstat><prop><resourcetype/></prop></propstat>",
            "</response></multistatus>",
        );
        let resources = parse_multistatus(xml);
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].href, "/a.vcf");
        assert!(!resources[0].is_addressbook);
    }

    #[test]
    fn parse_multistatus_returns_empty_for_garbage() {
        assert!(parse_multistatus("not xml at all").is_empty());
        assert!(parse_multistatus("").is_empty());
    }

    #[test]
    fn absolutize_handles_all_href_shapes() {
        let base = "https://dav.example.com/addressbooks/user";
        assert_eq!(
            absolutize(base, "/addressbooks/user/c.vcf"),
            "https://dav.example.com/addressbooks/user/c.vcf"
        );
        assert_eq!(
            absolutize(base, "c.vcf"),
            "https://dav.example.com/addressbooks/c.vcf",
            "相对路径必须以 base 所在目录为基准"
        );
        assert_eq!(
            absolutize(base, "https://other.example.com/x.vcf"),
            "https://other.example.com/x.vcf"
        );
        assert_eq!(
            absolutize(base, "//other.example.com/x.vcf"),
            "https://other.example.com/x.vcf",
            "协议相对地址要补上 base 的 scheme"
        );
    }

    #[test]
    fn absolutize_with_trailing_slash_base_keeps_path() {
        let base = "https://dav.example.com/addressbooks/user/";
        assert_eq!(
            absolutize(base, "c.vcf"),
            "https://dav.example.com/addressbooks/user/c.vcf"
        );
    }

    #[test]
    fn normalize_base_url_rejects_non_http_scheme() {
        assert!(normalize_base_url("ftp://dav.example.com").is_err());
        assert!(normalize_base_url("   ").is_err());
        assert!(normalize_base_url("dav.example.com").is_err());
        assert_eq!(
            normalize_base_url(" https://dav.example.com/user/ ").unwrap(),
            "https://dav.example.com/user"
        );
    }

    #[test]
    fn connect_encodes_basic_credentials() {
        let session = CardDavSession::connect("https://dav.example.com/user", "u", "p").unwrap();
        assert_eq!(
            session.auth,
            "Basic dTpw",
            "Basic 认证头必须是 base64(user:pass)，拼接错就一律 401"
        );
        assert_eq!(session.base(), "https://dav.example.com/user");
    }
}