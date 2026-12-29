//! Wataru 的 TLS 通道。只交付证书、主机身份、TLS 版本与应用协议都已核对的连接。

mod bridge;
mod certificate;
mod client;
mod der;
mod fault;
mod issue;
mod names;
mod pem;
mod server;
mod transport;
mod trust;

pub use bridge::BridgeIdentity;
pub use client::{ClientTls, TlsDial, WebTls};
pub use fault::{HANDSHAKE_TIMED_OUT, received};
pub use issue::ExitIdentity;
pub use names::{check_certificate_name, check_identity};
pub use pem::check_pem;
pub use server::{Leaf, ServerTls, describe};
pub use transport::Transport;
pub use trust::Trust;

use rustls::crypto::{
    CryptoProvider,
    aws_lc_rs::{self, cipher_suite::TLS13_CHACHA20_POLY1305_SHA256, kx_group},
};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use wataru_base::{
    clock::within,
    sock::{self, LINGER},
};

/// 握手已完成且全部发出的连接。写入的数据整段接收，不受库内缓冲上限约束，由调用方控制积压。
pub type TlsStream = tokio_rustls::TlsStream<Transport>;

/// 隧道协议，由 ALPN 选择，决定后续的分帧语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// 逐连接转发 TCP。
    Tcp,
    /// 能力探测、UDP 与 IP 数据报。
    Packet,
    /// 系统扩展与内核之间的本机通道。
    Bridge,
}

impl Protocol {
    pub const fn alpn(self) -> &'static [u8] {
        match self {
            Self::Tcp => b"wataru/tcp-1",
            Self::Packet => b"wataru/packet-1",
            Self::Bridge => b"wataru/local-1",
        }
    }

    pub fn from_alpn(name: &[u8]) -> Option<Self> {
        [Self::Tcp, Self::Packet, Self::Bridge].into_iter().find(|protocol| protocol.alpn() == name)
    }
}

/// 隧道与本机桥两端共用的算法。
///
/// 密钥交换组必须写明：库的默认值含 P-384，对端没有同时给出它的公钥时每次握手都多一次往返。
/// 更换套件前先核对单个密钥允许的记录数和 KeyUpdate。
fn tunnel_provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        cipher_suites: vec![TLS13_CHACHA20_POLY1305_SHA256],
        kx_groups: vec![kx_group::X25519MLKEM768, kx_group::X25519],
        ..aws_lc_rs::default_provider()
    })
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    ::aws_lc_rs::rand::fill(&mut bytes).expect("系统随机数可用");
    bytes
}

fn alpn(protocols: &[Protocol]) -> Vec<Vec<u8>> {
    protocols.iter().map(|protocol| protocol.alpn().to_vec()).collect()
}

/// 写完最后一段数据，以 close_notify 结束并释放连接，最多等待 [`LINGER`]。
///
/// 外层映射可能不传播 FIN，对端靠 close_notify 结束等待。
pub async fn finish(mut stream: TlsStream, last: &[u8]) {
    let ending = async {
        stream.write_all(last).await?;
        stream.shutdown().await
    };
    if let Some(Ok(())) = within(LINGER, ending).await {
        let tcp = match stream {
            TlsStream::Client(stream) => stream.into_inner().0,
            TlsStream::Server(stream) => stream.into_inner().0,
        };
        sock::finish(tcp.into_tcp(), &[]).await;
    }
}
