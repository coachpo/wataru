//! 用真实的 QUIC 对端经过数据报隧道或 IP 隧道。对端是独立的 Python 实现。

use crate::stream::frames;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;
use wataru_base::{Abort, Target, config::Token};
use wataru_lab::{HOST, datagram, netem::require_isolation, soon, stats::Resources, until};
use wataru_tunnel::{open::Exit, packet::Request};

/// 与隧道接口同寿命的系统接口。
pub const INTERFACE: &str = "/sys/class/net/wataru0";
const PORT: u16 = 38443;

/// 对端启动后即创建报告。实验可能在等它写完时被取消。
struct Report<'a>(&'a Path);

impl Drop for Report<'_> {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(self.0)
            && error.kind() != std::io::ErrorKind::NotFound
            && !std::thread::panicking()
        {
            panic!("删除报告：{error}");
        }
    }
}

/// 运行一次对端并返回它的报告。`dns` 只用于 IP 隧道，是期望的请求与应答。
pub async fn exercise(exit: &Exit, kind: &str, version: u8, dns: &Value) -> Value {
    require_isolation();
    let target = Target::new(if version == 4 { HOST } else { "::1" }, PORT);
    let request = if kind == "ip" { Request::Ip { mtu: 1280 } } else { Request::Udp(target) };
    let (tunnel, grant) = datagram::open(exit, &request, &Abort::new()).await.expect("建立会话");
    if kind == "ip" {
        assert_eq!(grant.mtu, 1280);
    }
    let before = Resources::of(std::process::id());
    let script = "tests/network/quic.py";
    let report = std::env::temp_dir().join(format!("quic-{}.json", std::process::id()));
    let _cleanup = Report(&report);
    // 报告写入第三个描述符，标准输入输出只传送数据报。
    let mut tester = Command::new("bash")
        .args(["-c", r#"exec python3 -IBu "$1" "$2" "$3" "$4" 3>"$5""#, "--", script, kind, &version.to_string()])
        .arg(dns.to_string())
        .arg(&report)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("启动对端");
    let (output, input) = (tester.stdout.take().expect("已接管"), tester.stdin.take().expect("已接管"));
    let limit = Duration::from_secs(100);
    tokio::time::timeout(limit, frames(&tunnel, output, input, async || tunnel.finish()))
        .await
        .expect("QUIC 对端超时")
        .expect("数据报会话中断");
    assert!(soon(tester.wait()).await.expect("等待对端").success(), "QUIC 对端异常退出");
    drop(tunnel);
    if kind == "ip" {
        until("IP 会话回收", Duration::from_secs(10), || !Path::new(INTERFACE).exists()).await;
    }
    let mut result: Value = serde_json::from_slice(&fs::read(&report).expect("读取报告")).expect("报告是 JSON");
    let used = Resources::of(std::process::id()).since(&before);
    result["clientCpuMs"] = json!(used.cpu.as_millis() as u64);
    result
}

/// 经过本机 `port` 端口到达出口，可以是任何转发或映射。
pub async fn through(port: &str, token_file: &str, ip: bool) {
    let mut exit = datagram::exit(HOST, port.parse().expect("端口"));
    let token = fs::read_to_string(token_file).expect("凭据文件");
    exit.identity.token = Token::parse(token.trim()).expect("凭据格式");
    for kind in if ip { &["udp", "ip"][..] } else { &["udp"] } {
        for version in [4, 6] {
            println!("{}", exercise(&exit, kind, version, &json!([])).await);
        }
    }
}
