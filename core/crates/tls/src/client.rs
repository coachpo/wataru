//! 主动建立的 TLS 连接。

use crate::{Protocol, TlsStream, Trust, alpn, fault, finish, names::server_name, tunnel_provider};
use rustls::{
    ClientConfig, SupportedProtocolVersion,
    client::Resumption,
    crypto::{
        CryptoProvider,
        aws_lc_rs::{self, kx_group},
    },
    version::{TLS12, TLS13},
};
use std::sync::{Arc, atomic::AtomicBool};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use twinferry_base::{
    Fault, Result,
    clock::within,
    dial::Dial,
    resolve::{Lookup, Resolver},
};

fn connector(
    trust: &Trust,
    provider: Arc<CryptoProvider>,
    versions: &[&'static SupportedProtocolVersion],
    protocols: &[Protocol],
) -> TlsConnector {
    let builder = ClientConfig::builder_with_provider(provider).with_protocol_versions(versions);
    let mut config = builder
        .expect("所选套件支持这些 TLS 版本")
        .dangerous()
        .with_custom_certificate_verifier(trust.0.clone())
        .with_no_client_auth();
    config.alpn_protocols = alpn(protocols);
    // 恢复的会话不再核对证书，证书过期或被替换后仍能连上。
    config.resumption = Resumption::disabled();
    Arc::new(config).into()
}

/// 隧道客户端的 TLS 设置。克隆共享同一份内容。
#[derive(Clone)]
pub struct ClientTls {
    tcp: TlsConnector,
    packet: TlsConnector,
}

impl ClientTls {
    pub fn new(trust: &Trust) -> Self {
        let tunnel = |protocols: &[Protocol]| connector(trust, tunnel_provider(), &[&TLS13], protocols);
        Self {
            tcp: tunnel(&[Protocol::Tcp]),
            // 同时提出 v6 只为认出旧出口并给出明确提示，绝不降级使用。
            packet: tunnel(&[Protocol::Packet, Protocol::Tcp]),
        }
    }
}

/// 一次隧道拨号。`dial.timeout` 覆盖解析、TCP 与 TLS。
pub struct TlsDial<'a, L = Resolver> {
    pub dial: Dial<'a, L>,
    /// 证书中应有的身份，域名须为 ASCII。与实际拨号地址无关。
    pub name: &'a str,
    pub tls: &'a ClientTls,
    /// 需要数据报协议，否则逐连接转发 TCP。
    pub packet: bool,
}

impl<L: Lookup> TlsDial<'_, L> {
    /// 只尝试一次。返回错误时没有向对端发送过任何应用字节。
    pub async fn connect(&self) -> Result<TlsStream> {
        let timeout = self.dial.timeout;
        let connected = self.dial.signal.run(within(timeout, self.establish())).await?;
        connected.unwrap_or_else(|| Err(Fault::timed_out(format!("TLS 建连超时（{}ms）", timeout.as_millis()))))
    }

    async fn establish(&self) -> Result<TlsStream> {
        let name = server_name(self.name)?;
        let stream = self.dial.open(&AtomicBool::new(false)).await?;
        let (connector, wanted) =
            if self.packet { (&self.tls.packet, Protocol::Packet) } else { (&self.tls.tcp, Protocol::Tcp) };
        let connecting = connector.connect_with(name, stream, |connection| connection.set_buffer_limit(None));
        let stream = TlsStream::from(connecting.await.map_err(fault::handshake)?);
        match stream.get_ref().1.alpn_protocol().and_then(Protocol::from_alpn) {
            Some(protocol) if protocol == wanted => Ok(stream),
            Some(Protocol::Tcp) => {
                finish(stream, &[]).await;
                Err(Fault::new("ERR_TUNNEL_CAPABILITY", "该出口只支持 TCP，请升级出口以使用 UDP 或 IP 隧道"))
            }
            _ => Err(fault::no_server_protocol()),
        }
    }
}

/// 访问普通网站的 TLS 设置，接受 TLS 1.2 及以上。克隆共享同一份内容。
#[derive(Clone)]
pub struct WebTls(TlsConnector);

impl WebTls {
    pub fn new(trust: &Trust) -> Self {
        let provider = CryptoProvider {
            // 首选两组的公钥随首个报文发出，绝大多数网站不需要重来。
            kx_groups: vec![kx_group::X25519MLKEM768, kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
            ..aws_lc_rs::default_provider()
        };
        Self(connector(trust, Arc::new(provider), &[&TLS13, &TLS12], &[]))
    }

    /// 在已接通的连接内握手并核对网站身份。不设期限，由调用方限制总时间。
    pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: S,
        name: &str,
    ) -> Result<tokio_rustls::client::TlsStream<S>> {
        self.0.connect(server_name(name)?, stream).await.map_err(fault::handshake)
    }
}
