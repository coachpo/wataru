//! 出口一侧的连接器 `cloudflared tunnel run`：把 Cloudflare 收到的连接送到本机出口。
//!
//! 它没有机器接口，状态只能从日志文本和 `/ready` 识别。这里的文本、参数和 `/ready` 的语义都以随包锁定的
//! 版本为准，升级 cloudflared 时必须重新核对。GNU Linux 出口的管理器也使用这里的识别。

use std::{io, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use wataru_base::clock::within;

const READY_LIMIT: Duration = Duration::from_millis(1500);

/// 日志中值得处理的一行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    /// 已经读取并解析令牌，不说明连上了 Cloudflare。
    Started,
    /// 令牌文件的内容不是连接器令牌，重试也不会成功。
    BadToken,
    /// Cloudflare 不接受这个令牌：隧道已删除，或令牌已经轮换。
    Unauthorized,
    /// `/ready` 所在的回环端口。
    Metrics(u16),
}

impl Line {
    pub fn recognise(line: &str) -> Option<Self> {
        if line.contains("Starting tunnel tunnelID=") {
            return Some(Self::Started);
        }
        if line.contains("Provided Tunnel token is not valid.") {
            return Some(Self::BadToken);
        }
        if line.contains("Unauthorized: ") {
            return Some(Self::Unauthorized);
        }
        let (_, rest) = line.split_once("Starting metrics server on 127.0.0.1:")?;
        let (port, _) = rest.split_once("/metrics")?;
        port.parse().ok().map(Self::Metrics)
    }
}

/// 连接器的参数。令牌只以文件路径交出；显式指定空配置 `config`，避免它去读用户自己的隧道配置。
///
/// `grace` 是收到停止信号后等待在途请求的秒数。
pub fn arguments<'a>(config: &'a str, grace: &'a str, token_file: &'a str) -> [&'a str; 11] {
    [
        "tunnel",
        "--config",
        config,
        "--no-autoupdate",
        "--metrics",
        "127.0.0.1:0",
        "--grace-period",
        grace,
        "run",
        "--token-file",
        token_file,
    ]
}

/// 本代连接器与 Cloudflare 的会话是否就绪，无法确认时为 `None`。
///
/// 为真也只说明边缘会话，不代表源站、内层认证或业务可用。
pub async fn edge_ready(port: u16) -> Option<bool> {
    let ask = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let request = format!("GET /ready HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        // 只需要状态行，之后的内容不读。
        let mut status = [0; 12];
        stream.read_exact(&mut status).await?;
        Ok::<_, io::Error>(status)
    };
    match &within(READY_LIMIT, ask).await?.ok()? {
        b"HTTP/1.1 200" => Some(true),
        b"HTTP/1.1 503" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_known_lines_are_significant() {
        for (line, expected) in [
            ("2026-12-25T00:00:00Z INF Starting tunnel tunnelID=0-1\n", Some(Line::Started)),
            ("INF Starting metrics server on 127.0.0.1:43210/metrics\n", Some(Line::Metrics(43210))),
            ("Provided Tunnel token is not valid.\nSee 'cloudflared tunnel run --help'.", Some(Line::BadToken)),
            (
                "ERR Register tunnel error from server side error=\"Unauthorized: Tunnel not found\"",
                Some(Line::Unauthorized),
            ),
            ("INF Starting metrics server on [::1]:43210/metrics", None),
            ("INF Starting metrics server on 127.0.0.1:99999/metrics", None),
            ("ERR edge discovery: error looking up Cloudflare edge IPs", None),
        ] {
            assert_eq!(Line::recognise(line), expected, "{line}");
        }
    }
}
