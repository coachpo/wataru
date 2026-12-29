//! 网络实验与测量，以及供其他语言的测试使用的对端。每个子命令自行核对结果，不符合预期时以非零状态退出。

mod desktop;
mod outage;
mod performance;
mod quic;
mod rules;
mod soak;
mod soak_udp;
mod stream;
mod tcp;
mod transport;
mod tun;
mod weak;

use desktop::{cloudflared, echo, extension, native, updated, uu_client};
use std::{env, path::Path, time::Duration};
use tokio::time::timeout;
use wataru_lab::route::Model;

const USAGE: &str = "\
用法: wataru-lab <实验> [参数]，内核由 WATARU_CORE 指定

  transport                四种入口方式同时收发、出口的目标限制，以及经出口的双栈 DNS 查询
  tcp A|B                  延迟、丢包、限速与中断下的 TCP
  weak TUN组件             弱网下的 UDP、IP 与 QUIC
  outage TUN组件           持续断网后的释放与恢复
  performance [policy]     建链延迟、往返延迟、吞吐与资源
  rules                    规则库装载、判定与路由投影的开销
  soak A|B 秒数            长时间传输、连接轮换与故障循环
  soak-udp 秒数            长时间双栈 UDP 会话
  quic 端口 凭据文件 [ip]  经指定端口的出口运行 QUIC 对端
  stream 端口 CA 凭据 请求 标准输入输出与一个数据报会话对接，请求为 JSON
  tun TUN组件 [结束方式]   标准输入输出与一个 IP 会话对接，自带出口

macOS 测试的对端：

  extension [--scripted]   系统扩展的对端：真实的本机桥与有缺陷的对端，或只终止 TLS
  native [named]           控制台的对端：出口、网站与业务连接；named 时出口认识一个本机没有的名称
  echo 凭据文件            应用包检查的对端：出口，以及只有它认识的名称所指的回传服务
  post 入口 端口 状态码    经入口向那个名称提交一次普通请求并核对结果
  updated 内核 参数…       运行内核，期间把它在磁盘上的文件换成另一个版本

经名为 uu-client 或 cloudflared 的链接启动时，充当对应组件的替身。
";

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let [program, args @ ..] = &args[..] else { usage() };
    match Path::new(program).file_name().and_then(|name| name.to_str()) {
        Some("uu-client") => uu_client::main(args).await,
        Some("cloudflared") => cloudflared::main(args).await,
        _ => {}
    }
    let model = |name: &str| match name {
        "A" => Model::Double,
        "B" => Model::Mapped,
        _ => usage(),
    };
    let seconds = |text: &str| text.parse().ok().filter(|seconds| *seconds > 0).unwrap_or_else(|| usage());
    match *args {
        ["transport"] => transport::run().await,
        ["tcp", name] => experiment("tcp", 180, tcp::run(model(name))).await,
        ["weak", helper] => weak::run(helper).await,
        ["outage", helper] => experiment("outage", 210, outage::run(helper)).await,
        ["performance"] => performance::run(false).await,
        ["performance", "policy"] => performance::run(true).await,
        ["rules"] => rules::run(),
        ["soak", name, limit] => {
            let duration = seconds(limit);
            experiment("soak", duration + 60, soak::run(model(name), duration)).await;
        }
        ["soak-udp", limit] => {
            let duration = seconds(limit);
            experiment("soak-udp", duration + 30, soak_udp::run(duration)).await;
        }
        ["quic", port, token] => quic::through(port, token, false).await,
        ["quic", port, token, "ip"] => quic::through(port, token, true).await,
        ["tun", helper] => tun::run(helper, "cancel").await,
        ["tun", helper, ending @ ("cancel" | "finish" | "crash")] => tun::run(helper, ending).await,
        ["stream", port, ca, token, request] => stream::run(port, ca, token, request).await,
        ["extension"] => extension::run().await,
        ["extension", "--scripted"] => extension::scripted().await,
        ["native"] => native::run(false).await,
        ["native", "named"] => native::run(true).await,
        ["echo", token] => echo::run(token).await,
        ["post", entry, port, status] => native::submit(entry, port, status).await,
        ["updated", kernel, ref args @ ..] => updated::run(kernel, args).await,
        _ => usage(),
    }
}

/// 独立于被测端的心跳和连接期限。超时丢弃整个实验，让队列和子进程随之回收。
async fn experiment(name: &str, seconds: u64, work: impl Future<Output = ()>) {
    timeout(Duration::from_secs(seconds), work).await.unwrap_or_else(|_| panic!("实验 {name} 超时（{seconds} 秒）"));
}

fn usage() -> ! {
    eprint!("{USAGE}");
    std::process::exit(2);
}

#[tokio::test]
async fn stalled_experiment_fails_and_releases_the_connection() {
    use tokio::io::{AsyncReadExt, duplex};

    let (mut app, mut peer) = duplex(1);
    let run = tokio::spawn(experiment("stalled", 0, async move {
        let _ = app.read_u8().await;
    }));
    timeout(Duration::from_secs(3), async {
        assert!(run.await.expect_err("实验超时应失败").is_panic());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .expect("不能依赖被测连接自行关闭");
}
