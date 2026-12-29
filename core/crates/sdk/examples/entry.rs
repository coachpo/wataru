//! 最小的本地代理：没有远端出口，全部目标由本机直接访问。
//!
//! 运行 `cargo run -p wataru-sdk --example entry -- 127.0.0.1:57724`，再把应用的 SOCKS5 或 HTTP 代理指向它。

use wataru_sdk::{ClientEngine, Configuration, Notice, Result, Settings, Standalone};

#[tokio::main]
async fn main() -> Result<()> {
    let address = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:57724".into());
    let mut configuration = Configuration::local();
    if let Some((host, port)) = address.rsplit_once(':') {
        configuration.inbound.listen_host = host.into();
        configuration.inbound.listen_port = port.parse().expect("端口应为 0 至 65535 的整数");
    }
    let engine = ClientEngine::new(Standalone, Settings::new(configuration))?;
    let mut events = engine.subscribe();
    println!("监听 {}，按 Ctrl+C 结束", engine.start().await?.address);
    loop {
        tokio::select! {
            notice = events.next() => match notice {
                Some(Notice::Event(event)) => println!("{} {}", event["kind"], event.get("target").unwrap_or(&event["message"])),
                Some(Notice::Skipped(count)) => println!("跳过 {count} 条记录"),
                None => break,
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    engine.stop().await;
    Ok(())
}
