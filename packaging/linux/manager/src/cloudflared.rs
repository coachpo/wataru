//! 内置连接器 cloudflared。
//!
//! 它没有机器接口，就绪和失败只能从日志文本识别。这里的文本、参数和 `/ready` 的语义都以随包锁定的版本
//! 为准，升级 cloudflared 时必须重新核对。

use crate::{
    package::{Package, Role},
    settings::Settings,
    worker::Event,
};
use std::{fs::File, io::Write, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{ChildStderr, Command},
    sync::mpsc,
};
use twinferry_base::clock::within;

const READY_LIMIT: Duration = Duration::from_millis(1500);

/// 令牌只以文件路径交给连接器。显式指定空配置，避免它去读用户自己的隧道配置。
pub fn command(package: &Package, settings: &Settings) -> Command {
    let mut command = package.command(Role::Cloudflare, "cloudflared");
    command.args(["tunnel", "--config"]).arg(package.root.join("examples/cloudflared.yml"));
    command.args(["--no-autoupdate", "--metrics", "127.0.0.1:0", "--grace-period", "5s"]);
    command.args(["run", "--token-file", settings.text("cloudflare-token")]);
    command
}

/// 逐行转存日志并报告其中的变化。必须一直读到结束：管道写满会卡住连接器。
pub async fn follow(stderr: ChildStderr, mut log: File, events: mpsc::UnboundedSender<Event>) {
    let mut lines = BufReader::new(stderr);
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line).await.is_ok_and(|count| count > 0) {
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        // 磁盘写满只影响日志，不能因此中断连接器。
        let _ = log.write_all(&line);
        if let Some(event) = recognise(&String::from_utf8_lossy(&line)) {
            let _ = events.send(event);
        }
        line.clear();
    }
}

fn recognise(line: &str) -> Option<Event> {
    // 读取并解析令牌之后才会出现，不说明已经连上边缘。
    if line.contains("Starting tunnel tunnelID=") {
        return Some(Event::Started);
    }
    if line.contains("Provided Tunnel token is not valid.") {
        return Some(Event::Refused("Cloudflare 连接器令牌格式错误"));
    }
    let (_, rest) = line.split_once("Starting metrics server on 127.0.0.1:")?;
    let (port, _) = rest.split_once("/metrics")?;
    port.parse().ok().map(Event::Metrics)
}

/// 本代连接器与边缘的会话是否就绪，无法确认时为 `None`。
///
/// 为真也只说明边缘会话，不代表源站、内层认证或业务可用。
pub async fn edge_ready(port: Option<u16>) -> Option<bool> {
    let port = port?;
    let ask = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let request = format!("GET /ready HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        // 只需要状态行，之后的内容不读。
        let mut status = [0; 12];
        stream.read_exact(&mut status).await?;
        Ok::<_, std::io::Error>(status)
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
    use tokio::net::TcpListener;

    #[test]
    fn only_the_known_lines_are_significant() {
        for (line, expected) in [
            ("2026-12-25T00:00:00Z INF Starting tunnel tunnelID=0-1\n", Some(Event::Started)),
            ("INF Starting metrics server on 127.0.0.1:43210/metrics\n", Some(Event::Metrics(43210))),
            (
                "Provided Tunnel token is not valid.\nSee 'cloudflared tunnel run --help'.",
                Some(Event::Refused("Cloudflare 连接器令牌格式错误")),
            ),
            ("INF Starting metrics server on [::1]:43210/metrics", None),
            ("INF Starting metrics server on 127.0.0.1:99999/metrics", None),
            ("ERR edge discovery: error looking up Cloudflare edge IPs", None),
        ] {
            assert_eq!(recognise(line), expected, "{line}");
        }
    }

    async fn asked(reply: Option<&'static str>) -> Option<bool> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(stream.read_buf(&mut request).await.unwrap() > 0);
            }
            assert!(request.starts_with(b"GET /ready HTTP/1.1\r\n"));
            match reply {
                Some(reply) => stream.write_all(reply.as_bytes()).await.unwrap(),
                None => std::future::pending().await,
            }
            stream
        };
        tokio::join!(edge_ready(Some(port)), async { within(READY_LIMIT * 2, answer).await }).0
    }

    #[tokio::test]
    async fn readiness_is_unknown_unless_the_connector_says_so() {
        assert_eq!(asked(Some("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")).await, Some(true));
        assert_eq!(asked(Some("HTTP/1.1 503 Service Unavailable\r\n\r\n")).await, Some(false));
        assert_eq!(asked(Some("HTTP/1.1 500 Internal Server Error\r\n\r\n")).await, None);
        assert_eq!(asked(Some("HTTP/1.1")).await, None);
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        assert_eq!(edge_ready(Some(unused)).await, None);
        assert_eq!(edge_ready(None).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_connector_does_not_hold_up_the_answer() {
        let started = tokio::time::Instant::now();
        assert_eq!(asked(None).await, None);
        assert!(started.elapsed() >= READY_LIMIT);
    }
}
