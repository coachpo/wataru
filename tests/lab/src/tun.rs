//! 自带出口的 IP 会话，标准输入输出与 TUN 组件的帧格式相同。用于核对会话的各种结束方式。

use crate::{quic::INTERFACE, stream::frames};
use std::path::Path;
use tokio::io::{AsyncWriteExt, stdin, stdout};
use wataru_base::{Abort, Fault};
use wataru_lab::{HOST, datagram, fixture, role::Core};
use wataru_tunnel::{open::Exit, packet::Request};

/// 标准输入结束后按 `ending` 结束会话：`cancel` 主动取消，`finish` 正常结束，`crash` 强制结束出口进程。
pub async fn run(helper: &str, ending: &str) {
    let mut role = Core::from_env().exit(HOST, 0, &["--tun-helper", helper, "--mtu", "1280"].map(str::to_owned)).await;
    let exit = datagram::exit(HOST, role.port);
    let (signal, request) = (Abort::new(), Request::Ip { mtu: 1500 });
    let refused = async |exit: &Exit| {
        let opened = datagram::open(exit, &request, &signal).await;
        opened.err().expect("必须拒绝").code().to_owned()
    };
    let stranger = Exit { identity: fixture::identity(fixture::WRONG_TOKEN), ..datagram::exit(HOST, role.port) };
    assert_eq!(refused(&stranger).await, "ERR_TUNNEL_AUTH");
    assert!(datagram::probe(&exit).await.expect("能力探测").ip);
    assert!(!Path::new(INTERFACE).exists(), "认证和探测不应创建接口");

    let (tunnel, grant) = datagram::open(&exit, &request, &signal).await.expect("建立会话");
    assert_eq!(grant.mtu, 1280);
    assert_eq!(refused(&exit).await, "ERR_TUN_DEVICE");
    let mut output = stdout();
    output.write_all(&[0, 0]).await.expect("写出就绪信号");
    output.flush().await.expect("写出就绪信号");
    let mut input_ended = false;
    let end = || {
        assert!(tunnel.observer().packet_active(), "IP 会话提前中断：{:?}", tunnel.failure());
        match ending {
            "crash" => role.start_kill(),
            "finish" => tunnel.finish(),
            _ => tunnel.destroy(Fault::aborted("测试取消")),
        }
        input_ended = true;
    };
    let ended = frames(&tunnel, stdin(), output, end).await;
    // 下载失败会撤销仍在等待标准输入的上传分支。不能把这种失败算作预定结束动作的结果。
    assert!(input_ended, "IP 会话提前中断：{ended:?}");
    match ending {
        "crash" => {
            role.wait_killed().await;
            assert!(ended.is_err(), "出口崩溃必须传给会话");
        }
        "finish" => assert_eq!(ended, Ok(())),
        _ => assert_eq!(ended.expect_err("已取消").code(), "ABORT_ERR"),
    }
    if ending != "crash" {
        assert!(role.stop().await.success(), "出口异常退出：{}", role.log());
    }
}
