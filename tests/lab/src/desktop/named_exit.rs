//! 认识一个别处都没有的名称的出口。
//!
//! 运行产品出口的代码，只替换系统解析。本机解析不出这个名称，因此以它为目标的请求只要成功，就一定经过了
//! 这个出口；被问到过它的出口在当前目录留下 `resolved`。

use std::{fs, net::SocketAddr, sync::Arc, time::Duration};
use twinferry_base::{
    config::Env,
    resolve::{Resolver, system_lookup},
    service::{Slots, listen, serve},
};
use twinferry_lab::{HOST, fixture, target::NAME};
use twinferry_server::{Config, Server};

/// 开始监听并返回端口，随进程结束。
pub async fn start(token_file: &str) -> u16 {
    let (certificate, key) = (fixture::path("tls-server.pem"), fixture::path("tls-server-key.pem"));
    let args = ["--token-file", token_file, "--cert-file", &certificate, "--key-file", &key].map(str::to_owned);
    let config = Config::load(args, &Env::default()).expect("出口配置有效").expect("没有要求显示帮助");
    let resolver = Resolver::with_lookup(Duration::ZERO, |host, configured| {
        if host != NAME {
            return system_lookup(host, configured);
        }
        fs::write("resolved", "").expect("记录解析");
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
    });
    let slots = Slots::new(config.common.max_connections);
    let server = Arc::new(Server { resolver, ..Server::new(config) });
    let listening = listen(HOST, 0).await.expect("监听出口");
    let port = listening.address.port();
    tokio::spawn(async move {
        let accept = |stream, peer: SocketAddr, slot| {
            let server = server.clone();
            tokio::spawn(async move {
                server.serve(stream, &peer.to_string()).await;
                drop(slot);
            });
        };
        match serve(&listening, &slots, |_| {}, accept).await {}
    });
    port
}
