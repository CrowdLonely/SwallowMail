//! POP3 客户端：只实现收信必需的六条命令（STAT / UIDL / TOP / RETR / DELE / QUIT）。
//!
//! 为什么自写而不引 `pop3` crate：该 crate 最新版仍依赖 `openssl 0.9`，Windows 上要额外
//! 装 OpenSSL 才能编译；而本项目的 IMAP 已通过 native-tls 走系统 schannel，复用同一套
//! TLS 栈可以做到零新增传递依赖。协议本身只有六条命令，解析逻辑做成纯函数后可直接单测。
//!
//! 两条容易踩的协议细节：
//! 1. 多行响应用单独一行的 `.` 结束，且正文里以 `.` 开头的行被服务器**多加**了一个 `.`
//!    （dot-stuffing），必须去掉这一个，否则邮件正文每行会多出点号；
//! 2. 状态行与正文的编码不同：状态行恒为 ASCII，正文可能是 8bit / 任意字符集，
//!    因此正文按字节读取，绝不先做 UTF-8 解码。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::mail::pop3::Pop3Error;

/// 单条命令的响应超时。POP3 是串行协议，服务器卡住时没有别的办法，
/// 只能靠读超时把连接断掉，避免同步线程永久挂起。
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// 一条 POP3 连接。
///
/// POP3 无法在一条连接里并发取信，也没有 IMAP 那种长连接复用价值，
/// 因此不做连接池：每次同步开一条、用完 `QUIT` 关闭。
pub struct Pop3Connection {
    reader: BufReader<native_tls::TlsStream<TcpStream>>,
}

impl Pop3Connection {
    /// 建立 TLS 连接并读取服务器问候语。
    pub fn connect(host: &str, port: u16) -> Result<Self, Pop3Error> {
        let tcp = TcpStream::connect((host, port))
            .map_err(|e| Pop3Error::ConnectionFailed(format!("{}:{} 连接失败: {}", host, port, e)))?;
        tcp.set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|_| tcp.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(|e| Pop3Error::ConnectionFailed(e.to_string()))?;

        let connector = native_tls::TlsConnector::new()
            .map_err(|e| Pop3Error::ConnectionFailed(format!("初始化 TLS 失败: {}", e)))?;
        let tls = connector
            .connect(host, tcp)
            .map_err(|e| Pop3Error::ConnectionFailed(format!("TLS 握手失败: {}", e)))?;

        let mut conn = Pop3Connection {
            reader: BufReader::new(tls),
        };

        // 问候语必须是 +OK，否则说明端口连错了（例如把 IMAP 端口填成 POP3）
        let greeting = conn.read_status_line()?;
        if !is_ok_status(&greeting) {
            return Err(Pop3Error::ConnectionFailed(format!(
                "服务器未返回 +OK 问候: {}",
                greeting
            )));
        }

        Ok(conn)
    }

    /// `USER` + `PASS` 登录。
    ///
    /// 不实现 APOP：它依赖 MD5 且要求服务器在问候语里给时间戳，现代服务商普遍不启用；
    /// 密码在 TLS 通道内明文传输，与 IMAP 的 LOGIN 等价。
    pub fn login(&mut self, username: &str, password: &str) -> Result<(), Pop3Error> {
        let user_response = self.command(&format!("USER {}", username))?;
        if !is_ok_status(&user_response) {
            return Err(Pop3Error::AuthFailed(user_response));
        }

        let pass_response = self.command(&format!("PASS {}", password))?;
        if !is_ok_status(&pass_response) {
            // 失败原因里可能回显账号信息，错误只带服务器原文的状态行，不拼密码
            return Err(Pop3Error::AuthFailed(pass_response));
        }

        Ok(())
    }

    /// `STAT`：返回（邮件数, 总字节数）。
    pub fn stat(&mut self) -> Result<(u32, u64), Pop3Error> {
        let response = self.command("STAT")?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        parse_stat(&response)
            .ok_or_else(|| Pop3Error::ProtocolError(format!("STAT 响应格式异常: {}", response)))
    }

    /// `UIDL`：返回（服务器序号, UIDL 字符串）列表，按序号升序。
    ///
    /// UIDL 是 POP3 里唯一跨会话稳定的标识，本地去重全靠它；
    /// 服务器不支持该命令时会回 `-ERR`，此时调用方应降级为「按序号 + 日期」判重。
    pub fn uidl(&mut self) -> Result<Vec<(u32, String)>, Pop3Error> {
        let response = self.command("UIDL")?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        let body = self.read_multiline()?;
        let mut list = parse_uidl_listing(&body);
        list.sort_unstable_by_key(|(seq, _)| *seq);
        Ok(list)
    }

    /// `RETR`：取整封邮件原文（已去除 dot-stuffing，行尾为 CRLF）。
    pub fn retr(&mut self, sequence: u32) -> Result<Vec<u8>, Pop3Error> {
        let response = self.command(&format!("RETR {}", sequence))?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        self.read_multiline()
    }

    /// `TOP n 0`：只取邮件头，用于「先看信封再决定要不要下全文」的省流量路径。
    ///
    /// 当前同步统一走 `RETR` 取全文，此实现保留为协议完整性，暂无人调用。
    #[allow(dead_code)]
    pub fn top(&mut self, sequence: u32, lines: u32) -> Result<Vec<u8>, Pop3Error> {
        let response = self.command(&format!("TOP {} {}", sequence, lines))?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        self.read_multiline()
    }

    /// `DELE`：标记删除。注意它在 `QUIT` 之后才真正生效，且**不可恢复**。
    ///
    /// 本项目不使用该命令：POP3 语义下「删除邮件」只删本地缓存，
    /// 避免用户误删后无法从服务器找回。保留实现只为将来可能的管理入口。
    #[allow(dead_code)]
    pub fn delete(&mut self, sequence: u32) -> Result<(), Pop3Error> {
        let response = self.command(&format!("DELE {}", sequence))?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        Ok(())
    }

    /// `QUIT`：结束会话（同时提交已标记的删除）。
    pub fn quit(&mut self) -> Result<(), Pop3Error> {
        let response = self.command("QUIT")?;
        if !is_ok_status(&response) {
            return Err(Pop3Error::ProtocolError(response));
        }
        Ok(())
    }

    /// 发送一条命令并读取状态行。
    fn command(&mut self, line: &str) -> Result<String, Pop3Error> {
        let stream = self.reader.get_mut();
        stream
            .write_all(line.as_bytes())
            .and_then(|_| stream.write_all(b"\r\n"))
            .and_then(|_| stream.flush())
            .map_err(|e| Pop3Error::ProtocolError(format!("发送命令失败: {}", e)))?;
        self.read_status_line()
    }

    /// 读取一行状态响应。状态行恒为 ASCII，可以安全地按 UTF-8 解码。
    fn read_status_line(&mut self) -> Result<String, Pop3Error> {
        let mut line = String::new();
        let read = self
            .reader
            .read_line(&mut line)
            .map_err(|e| Pop3Error::ProtocolError(format!("读取响应失败: {}", e)))?;
        if read == 0 {
            return Err(Pop3Error::ProtocolError("服务器关闭了连接".to_string()));
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    /// 读取多行响应直到单独的 `.` 行。
    ///
    /// 正文按原始字节返回：邮件可能是 8bit 编码或带二进制附件，
    /// 任何提前的字符集转换都会破坏 base64 与字节序列。
    fn read_multiline(&mut self) -> Result<Vec<u8>, Pop3Error> {
        let mut body: Vec<u8> = Vec::new();
        loop {
            let mut line: Vec<u8> = Vec::new();
            let read = self
                .reader
                .read_until(b'\n', &mut line)
                .map_err(|e| Pop3Error::ProtocolError(format!("读取响应失败: {}", e)))?;
            if read == 0 {
                return Err(Pop3Error::ProtocolError(
                    "响应未以单独一行 . 结束即断开".to_string(),
                ));
            }

            let content = trim_line_end(&line);
            if content == b"." {
                break;
            }

            // dot-stuffing：服务器把行首的 `.` 写成 `..`，这里还原
            body.extend_from_slice(strip_dot_stuffing(content));
            body.extend_from_slice(b"\r\n");
        }
        Ok(body)
    }
}

/// 状态行是否为成功（`+OK`）。
pub(crate) fn is_ok_status(response: &str) -> bool {
    response.starts_with("+OK")
}

/// 去掉行尾的 `\r\n` / `\n`。
pub(crate) fn trim_line_end(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    &line[..end]
}

/// 还原 dot-stuffing：行首连续的 `.` 中，服务器多加了一个，去掉第一个。
pub(crate) fn strip_dot_stuffing(line: &[u8]) -> &[u8] {
    if line.first() == Some(&b'.') {
        &line[1..]
    } else {
        line
    }
}

/// 解析 `STAT` 的成功响应，例如 `+OK 2 320`。
pub(crate) fn parse_stat(response: &str) -> Option<(u32, u64)> {
    let rest = response.strip_prefix("+OK")?.trim();
    let mut parts = rest.split_whitespace();
    let count = parts.next()?.parse::<u32>().ok()?;
    let size = parts.next()?.parse::<u64>().ok()?;
    Some((count, size))
}

/// 解析 `UIDL` 的多行响应体：每行形如 `<序号> <UIDL>`。
///
/// 无法解析的行直接跳过：部分服务器会在末尾附带说明文字，
/// 为此整批失败会让同步彻底不可用。
pub(crate) fn parse_uidl_listing(body: &[u8]) -> Vec<(u32, String)> {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let sequence = parts.next()?.parse::<u32>().ok()?;
            let uidl = parts.next()?;
            if uidl.is_empty() {
                return None;
            }
            Some((sequence, uidl.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stat_reads_count_and_size() {
        assert_eq!(parse_stat("+OK 2 320"), Some((2, 320)));
        assert_eq!(parse_stat("+OK 0 0"), Some((0, 0)));
        assert_eq!(parse_stat("-ERR no messages"), None);
        assert_eq!(parse_stat("+OK"), None);
    }

    #[test]
    fn parse_uidl_listing_skips_unparsable_lines() {
        let body = b"1 abc123\r\n2 def456\r\nnot a uidl line\r\n3 \r\n";
        assert_eq!(
            parse_uidl_listing(body),
            vec![
                (1, "abc123".to_string()),
                (2, "def456".to_string())
            ],
            "序号非数字或 UIDL 为空的行必须跳过，否则一封异常邮件会拖垮整次同步"
        );
    }

    #[test]
    fn strip_dot_stuffing_removes_only_leading_dot() {
        assert_eq!(strip_dot_stuffing(b"..hidden"), b".hidden");
        assert_eq!(strip_dot_stuffing(b".."), b".");
        assert_eq!(strip_dot_stuffing(b"normal"), b"normal");
        assert_eq!(strip_dot_stuffing(b""), b"");
    }

    #[test]
    fn trim_line_end_handles_both_line_endings() {
        assert_eq!(trim_line_end(b"abc\r\n"), b"abc");
        assert_eq!(trim_line_end(b"abc\n"), b"abc");
        assert_eq!(trim_line_end(b"abc"), b"abc");
    }
}