//! 应用包检查使用的对端：一个出口，以及只有它认识的名称所指的回传服务。
//!
//! 第一行输出给出两个端口，此后每条业务连接收完正文时输出一行。出口被问到那个名称时在当前目录留下
//! `resolved`，因此两者都没有出现，就说明入口没有把目标交给隧道。标准输入关闭后退出。

use super::named_exit;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy, sink, stdin};
use twinferry_lab::target::Tcp;

/// 应答的前缀，区分回传服务的应答与被原样退回的正文。
const PREFIX: &[u8] = b"OK:";

pub async fn run(token: &str) {
    let exit = named_exit::start(token).await;
    let target = Tcp::start(|mut stream| async move {
        let mut body = PREFIX.to_vec();
        if stream.read_to_end(&mut body).await.is_ok() {
            println!("{}", json!({"received": body.len() - PREFIX.len()}));
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    })
    .await;
    println!("{}", json!({"exit": exit, "target": target.port}));
    copy(&mut stdin(), &mut sink()).await.expect("读取标准输入");
}
