//! 真实回环 TLS 连接。只用公开夹具，证书校验由 wataru-tls 单独测试。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use rustls::{
    ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme,
    client::{
        Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use wataru_base::config::Token;
use wataru_tunnel::{
    Protocol, TlsStream, Tunnel,
    handshake::{admit, login},
    link::{Framing, Lifetime},
};

pub const SECOND: Duration = Duration::from_secs(1);
/// 失败时才会等满的上限。
pub const PATIENCE: Duration = Duration::from_secs(10);

pub fn token(fill: u8) -> Token {
    Token::new([fill; 32])
}

pub async fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, server) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let (client, server) = (client.unwrap(), server.unwrap().0);
    for stream in [&client, &server] {
        stream.set_nodelay(true).unwrap();
    }
    (client, server)
}

/// 返回（客户端，服务端）。
pub async fn channel(protocol: Protocol) -> (TlsStream, TlsStream) {
    let (client, server) = sockets().await;
    channel_over(client, server, protocol).await
}

/// 在建立连接之前限制接收窗口，保证对端停读时最后一批记录仍滞留在发送侧。
#[cfg(target_os = "linux")]
pub async fn narrow(protocol: Protocol) -> (TlsStream, TlsStream) {
    let listener = tokio::net::TcpSocket::new_v4().unwrap();
    listener.set_recv_buffer_size(4096).unwrap();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listener.listen(1).unwrap();
    let client = tokio::net::TcpSocket::new_v4().unwrap();
    client.set_send_buffer_size(4096).unwrap();
    let (client, server) = tokio::join!(client.connect(listener.local_addr().unwrap()), listener.accept());
    channel_over(client.unwrap(), server.unwrap().0, protocol).await
}

pub async fn channel_over(client: TcpStream, server: TcpStream, protocol: Protocol) -> (TlsStream, TlsStream) {
    let provider = Arc::new(default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().unwrap();
    let mut dial = builder.dangerous().with_custom_certificate_verifier(Arc::new(AnyServer)).with_no_client_auth();
    dial.alpn_protocols = vec![protocol.alpn().to_vec()];
    dial.resumption = Resumption::disabled();
    let builder = ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap();
    let certificate =
        CertificateDer::from_pem_slice(include_bytes!("../../../../test/fixtures/tls-server.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("../../../../test/fixtures/tls-server-key.pem")).unwrap();
    let mut accept = builder.with_no_client_auth().with_single_cert(vec![certificate], key).unwrap();
    accept.alpn_protocols = vec![protocol.alpn().to_vec()];
    accept.send_tls13_tickets = 0;
    let name = ServerName::try_from("localhost").unwrap();
    let (client, server) = tokio::join!(
        TlsConnector::from(Arc::new(dial)).connect(name, wataru_tls::Transport::from(client)),
        TlsAcceptor::from(Arc::new(accept)).accept(wataru_tls::Transport::from(server))
    );
    let (mut client, mut server) = (client.unwrap(), server.unwrap());
    client.get_mut().1.set_buffer_limit(None);
    server.get_mut().1.set_buffer_limit(None);
    let (mut client, mut server) = (TlsStream::from(client), TlsStream::from(server));
    client.flush().await.unwrap();
    server.flush().await.unwrap();
    (client, server)
}

/// 双方都完成认证的隧道，返回（客户端，服务端）。
pub async fn tunnels(protocol: Protocol, client: Duration, server: Duration) -> (Tunnel, Tunnel) {
    let (dialed, accepted) = channel(protocol).await;
    let key = token(7);
    let (client, server) = tokio::join!(login(dialed, &key, client), admit(accepted, &key, server, SECOND));
    (client.unwrap(), server.unwrap())
}

/// 一端是隧道，另一端是可以逐字节控制的 TLS 连接。
pub async fn against_raw(protocol: Protocol, own: Duration) -> (Tunnel, TlsStream) {
    let (local, peer) = channel(protocol).await;
    (Tunnel::start(local, &[], Framing::Frames, Lifetime { own, peer: own }).unwrap(), peer)
}

/// 读到 TLS 结束。第二项区分 close_notify 与只有 TCP 关闭。
pub async fn read_all(tls: &mut TlsStream) -> (Vec<u8>, bool) {
    let mut bytes = Vec::new();
    let clean = tls.read_to_end(&mut bytes).await.is_ok();
    (bytes, clean)
}

pub async fn collect(tunnel: &Tunnel) -> wataru_base::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = tunnel.read().await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 有辨识度的测试数据，错位或重复都会使比较失败。
pub fn pattern(length: usize, seed: u32) -> Vec<u8> {
    let mut state = seed | 1;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    })
    .take(length)
    .collect()
}

pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work).await.expect("等待超时")
}

#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider().signature_verification_algorithms.supported_schemes()
    }
}
