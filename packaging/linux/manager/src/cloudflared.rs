//! 内置连接器 cloudflared 的启动和日志。参数、日志文本和 `/ready` 的识别与 macOS 出口共用。

use crate::{
    package::{Package, Role},
    settings::Settings,
    worker::Event,
};
use std::{fs::File, io::Write};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{ChildStderr, Command},
    sync::mpsc,
};
use wataru_transports::cloudflare::connector::{Line, arguments};

pub fn command(package: &Package, settings: &Settings) -> Command {
    let mut command = package.command(Role::Cloudflare, "cloudflared");
    let config = package.root.join("examples/cloudflared.yml");
    command.args(arguments(&config.to_string_lossy(), "5s", settings.text("cloudflare-token")));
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
        let event = match Line::recognise(&String::from_utf8_lossy(&line)) {
            Some(Line::Started) => Some(Event::Started),
            Some(Line::Metrics(port)) => Some(Event::Metrics(port)),
            Some(Line::BadToken) => Some(Event::Refused("Cloudflare 连接器令牌格式错误")),
            // 连接器自己会继续重试，原文已经写进日志。
            Some(Line::Unauthorized) | None => None,
        };
        if let Some(event) = event {
            let _ = events.send(event);
        }
        line.clear();
    }
}
