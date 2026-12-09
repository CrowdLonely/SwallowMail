pub mod client;
pub mod pool;
pub mod sync;

use crate::mail::folder;
use crate::mail::model::MailFolder;

#[derive(Debug, thiserror::Error)]
pub enum ImapError {
    #[error("连接失败: {0}")]
    ConnectionFailed(String),
    #[error("认证失败: {0}")]
    AuthFailed(String),
    #[error("协议错误: {0}")]
    ProtocolError(String),
}

/// 文件夹列表的本地化视图。
///
/// 旧结构体还保存了 `account_id`，但从未被读取；连接本身按账户 ID 存在连接池里，
/// 这里只需要服务器域名。
pub struct ImapSession {
    server_host: String,
}

impl ImapSession {
    pub fn new(server_host: &str) -> Self {
        ImapSession {
            server_host: server_host.to_string(),
        }
    }

    pub fn list_folders(
        &self,
        raw_folders: &[(String, String, String, Vec<String>)],
        subscribed: Option<&std::collections::HashSet<String>>,
    ) -> Vec<MailFolder> {
        raw_folders
            .iter()
            .map(|(name, decoded_name, delimiter, attrs)| {
                let mut folder = folder::build_display_folder(
                    name,
                    decoded_name,
                    delimiter,
                    attrs,
                    &self.server_host,
                );
                // 只有服务器确实回了 LSUB 列表时才用它判定，否则保持默认「全部订阅」：
                // 部分服务器不支持 LSUB 或返回空列表，一律按未订阅会把侧边栏清空。
                if let Some(set) = subscribed {
                    folder.subscribed = set.contains(name);
                }
                folder
            })
            .collect()
    }
}