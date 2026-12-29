//! 以完整的可执行文件运行各角色，与应用和命令行的用法相同。

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use wataru_lab::{HOST, role::Core, soon};

pub const CORE: &str = env!("CARGO_BIN_EXE_wataru-core");

#[allow(dead_code, reason = "只有部分测试文件使用")]
pub fn core() -> Core {
    Core::new(CORE)
}

/// 经固定入口往返一次，直到目标正常结束。
#[allow(dead_code, reason = "只有部分测试文件使用")]
pub async fn round_trip(entry: u16, data: &[u8]) {
    let mut stream = TcpStream::connect((HOST, entry)).await.unwrap();
    stream.write_all(data).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut back = Vec::new();
    soon(stream.read_to_end(&mut back)).await.unwrap();
    assert_eq!(back, data);
}
