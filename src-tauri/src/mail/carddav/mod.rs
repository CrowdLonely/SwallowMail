//! CardDAV 联系人同步（RFC 6352 的最小可用子集）。
//!
//! 为什么单独成模块而不塞进 `imap`：CardDAV 是 HTTP/WebDAV 协议，与 IMAP 的连接模型、
//! 认证方式、错误分类完全不同，混在一起会让「一条链路失败拖垮另一条」。
//!
//! 三条与邮件链路不同的约定：
//! 1. 认证一律 Basic（绝大多数 CardDAV 服务端支持；OAuth 版 CardDAV 各家实现不统一）；
//! 2. 资源标识用服务器给的 `href`，它是地址簿内的相对路径，换会话也稳定；
//! 3. `etag` 是唯一的冲突检测依据：写回时带 `If-Match`，服务器内容被别人改过就拒绝覆盖。

pub mod client;
pub mod sync;
pub mod vcard;

#[derive(Debug, thiserror::Error)]
pub enum CardDavError {
    #[error("连接失败: {0}")]
    ConnectionFailed(String),
    #[error("认证失败: {0}")]
    AuthFailed(String),
    #[error("协议错误: {0}")]
    ProtocolError(String),
    /// 服务器上没有可用的地址簿集合（用户填的 URL 指到了通讯录根而非地址簿本身）。
    #[error("未找到可用的地址簿")]
    NoAddressBook,
    /// 写回时 `etag` 不匹配：服务器上的这份联系人已被其他客户端改过。
    #[error("联系人已在服务器上被修改，本地改动未写入")]
    Conflict,
}