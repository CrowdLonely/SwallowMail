//! 本地日历：iCalendar（RFC 5545）最小可用子集的解析与生成。
//!
//! 只做「本地存 + 导入导出 `.ics`」与「邮件会议邀请的识别与回复」，不做 CalDAV 服务器同步。
//! 纯函数模块，不依赖 Tauri、数据库与网络，可直接单测。
pub mod ics;

use thiserror::Error;

/// 日历错误。
///
/// 解析路径只有「文件里没有事件」一种失败：单条属性的解析失败一律宽容跳过，
/// 不把整个文件判为非法——多数导出工具都会带上本应用不认识的属性，
/// 严格校验反而会让正常文件导不进来。
/// `MissingOrganizer` 只出现在生成邀请回复时：缺组织者地址的回复邮件发不出去。
#[derive(Debug, Error)]
pub enum CalendarError {
    #[error("iCalendar 文件里没有找到任何事件")]
    Empty,
    #[error("会议邀请缺少组织者或 UID，无法回复")]
    MissingOrganizer,
}

pub type CalendarResult<T> = Result<T, CalendarError>;