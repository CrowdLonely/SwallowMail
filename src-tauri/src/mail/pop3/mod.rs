//! POP3 收信（RFC 1939）。
//!
//! POP3 与 IMAP 的语义差异决定了整条链路的形状，这些差异不能靠「复用 IMAP 逻辑」抹平：
//! 1. 只有一个邮箱，没有文件夹，本地统一落在 `INBOX`；
//! 2. 没有 UID，只有 UIDL 字符串，它才是跨会话稳定的去重键；
//! 3. 没有已读/星标等标志位，本地一律按「未读」落库，已读状态只存在本机；
//! 4. `DELE` 是永久删除（`QUIT` 后才真正生效），误删不可恢复，因此删除只做本地。

pub mod client;
pub mod sync;

#[derive(Debug, thiserror::Error)]
pub enum Pop3Error {
    #[error("连接失败: {0}")]
    ConnectionFailed(String),
    #[error("认证失败: {0}")]
    AuthFailed(String),
    #[error("协议错误: {0}")]
    ProtocolError(String),
}