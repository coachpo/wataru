//! 桌面控制台的对端，供 Swift 测试在空目录中启动：出口、明文与 HTTPS 目标，以及停在响应中的业务连接。
//!
//! `ports.json` 出现即已就绪。标准输入每行给出一个入口端口，本程序经它发起一条业务连接；以 `fixed `
//! 开头的端口是固定 TCP 映射，直接当作目标使用。以 `named ` 开头时使用只有出口能解析的名称。
//! 标准输入关闭后收尾。`TUNNEL_STATE_DIR` 是应用使用的状态
//! 目录，测试中途失败时据此回收后台实例。
//!
//! 当前目录中的标记文件：`waiting`、`cancelled` 是没有得到应答的检查到达和离开目标，`business`、
//! `released` 是业务连接收到首段正文和结束。

use super::{named_exit, outcome, tls};
use std::{env, os::unix::fs::symlink, path::PathBuf};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, stdin},
    net::TcpStream,
};
use wataru_lab::{
    HOST,
    app::post,
    fixture,
    role::{Core, Role},
    target::{NAME, Tcp},
};

const PAGE: &str = "local-fixture";
const STREAMING: &str = "through-the-tunnel";

/// `named` 时出口另外认识一个本机解析不出的名称。
pub async fn run(named: bool) -> ! {
    outcome::begin();
    outcome::write("client.token", fixture::TOKEN);
    outcome::write("wrong.token", fixture::WRONG_TOKEN);
    let token = env::current_dir().expect("当前目录").join("client.token");
    let token = token.into_os_string().into_string().expect("路径是文本");
    // 当前目录是解析过链接的写法，与应用使用的状态目录不一定逐字相同。
    let state = PathBuf::from(env::var_os("TUNNEL_STATE_DIR").expect("需要 TUNNEL_STATE_DIR"));
    let mut role: Option<Role> = None;
    let exit = if named {
        named_exit::start(&token).await
    } else {
        role.insert(Core::from_env().exit(HOST, 0, &["--token-file".into(), token]).await).port
    };
    let mut work = tokio::spawn(serve(exit));
    let completed = tokio::select! {
        result = &mut work => result.is_ok(),
        () = outcome::terminated() => false,
    };
    let stopped = match &mut role {
        Some(role) => role.stop().await.success(),
        None => true,
    };
    // 即使测试中途失败，也回收它留下的后台实例。正常结束时这里已经没有记录。
    let left = state.join("client.pid").exists();
    if left {
        // 测试从这个目录里的链接启动内核，macOS 按链接而不是它指向的文件计算内核的位置。
        let core = state.with_file_name("reclaim");
        symlink(env::var_os("WATARU_CORE").expect("需要 WATARU_CORE"), &core).expect("链接内核");
        outcome::reclaim(&core, &state).await;
    }
    outcome::finish(completed && stopped && !left)
}

async fn serve(exit: u16) {
    let plain = Tcp::start(answer).await;
    let acceptor = tls::site();
    let secure = Tcp::start(move |stream| {
        let accepting = acceptor.accept(stream);
        async move {
            // 不信任夹具证书的客户端会中止握手。
            if let Ok(stream) = accepting.await {
                answer(stream).await;
            }
        }
    })
    .await;
    outcome::publish("ports", &serde_json::json!({"exit": exit, "plain": plain.port, "secure": secure.port}));
    let mut commands = BufReader::new(stdin()).lines();
    while let Some(command) = commands.next_line().await.expect("读取指令") {
        let (port, address) = match command.strip_prefix("fixed ") {
            Some(port) => (port, "/business".to_owned()),
            None => {
                let (port, host) = command.strip_prefix("named ").map_or((command.as_str(), HOST), |p| (p, NAME));
                (port, format!("http://{host}:{}/business", plain.port))
            }
        };
        tokio::spawn(browse(port.parse().expect("入口端口"), address));
    }
}

/// 应答一个请求，不等它的正文。
async fn answer(mut stream: impl AsyncRead + AsyncWrite + Unpin) {
    let mut received = Vec::new();
    while !received.windows(4).any(|window| window == b"\r\n\r\n") {
        if !matches!(stream.read_buf(&mut received).await, Ok(count) if count > 0) {
            return;
        }
    }
    let request = String::from_utf8_lossy(&received);
    let address = request.split(' ').nth(1).unwrap_or_default();
    let pending = address == "/pending";
    if pending {
        outcome::mark("waiting");
    } else {
        let status = if address == "/missing" { "404 Not Found" } else { "200 OK" };
        let streaming = address.ends_with("/business");
        let (framing, body) = if streaming {
            ("Transfer-Encoding: chunked".to_owned(), format!("{:x}\r\n{STREAMING}\r\n", STREAMING.len()))
        } else {
            (format!("Content-Length: {}", PAGE.len()), PAGE.to_owned())
        };
        let reply = format!("HTTP/1.1 {status}\r\n{framing}\r\nConnection: close\r\n\r\n{body}");
        let _ = stream.write_all(reply.as_bytes()).await;
        // 流式的一种停在这里，直到对端离开。
        let _ = if streaming { stream.flush().await } else { stream.shutdown().await };
    }
    // 直接关闭会使还没有读完请求的连接复位，对端可能读不到应答。
    while matches!(stream.read(&mut [0; 4096]).await, Ok(count) if count > 0) {}
    if pending {
        outcome::mark("cancelled");
    }
}

/// 一条停在响应中的业务连接，供控制台核对活动行、流量和切换后的回收。
async fn browse(port: u16, address: String) {
    let Ok(mut stream) = TcpStream::connect((HOST, port)).await else { return };
    let request = format!("GET {address} HTTP/1.1\r\nHost: {HOST}:{port}\r\n\r\n");
    if stream.write_all(request.as_bytes()).await.is_err() {
        return;
    }
    let (mut received, mut answered, mut arrived) = (Vec::new(), false, false);
    while matches!(stream.read_buf(&mut received).await, Ok(count) if count > 0) {
        let reply = String::from_utf8_lossy(&received);
        let Some((head, body)) = reply.split_once("\r\n\r\n") else { continue };
        answered = true;
        if !arrived && head.starts_with("HTTP/1.1 200 ") && unchunk(body) == STREAMING {
            outcome::mark("business");
            arrived = true;
        }
    }
    if answered {
        outcome::mark("released");
    }
}

/// 分块正文中已经完整到达的部分。
fn unchunk(mut body: &str) -> String {
    let mut text = String::new();
    while let Some((size, rest)) = body.split_once("\r\n") {
        let size = usize::from_str_radix(size, 16).expect("分块长度");
        let Some(data) = rest.get(..size) else { break };
        text.push_str(data);
        body = rest.get(size + 2..).unwrap_or_default();
    }
    text
}

/// 经本机代理向只有出口认识的名称提交一次普通请求，核对结果。
pub async fn submit(entry: &str, port: &str, status: &str) {
    let target = (NAME, port.parse().expect("目标端口"));
    let (received, body) = post(entry.parse().expect("入口端口"), target, b"payload").await.expect("入口应答");
    assert_eq!(received.to_string(), status);
    if status == "200" {
        assert_eq!(String::from_utf8_lossy(&body), PAGE);
    }
}
