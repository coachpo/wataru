//! 接入的 TLS 连接：隧道出口与本机桥。

use crate::{
    BridgeIdentity, Protocol, TlsStream, alpn,
    certificate::Certificate,
    fault::{self, HANDSHAKE_TIMED_OUT, NOT_TLS},
    pem::{Blocks, certificates},
    tunnel_provider,
};
use aws_lc_rs::digest::{SHA256, digest};
use rustls::{
    ServerConfig,
    pki_types::PrivateKeyDer,
    server::NoServerSessionStorage,
    sign::{CertifiedKey, SingleCertAndKey},
    version::TLS13,
};
use std::{sync::Arc, time::SystemTime};
use time::OffsetDateTime;
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use wataru_base::{
    Fault, Result,
    clock::within,
    config::HANDSHAKE,
    sock::{self, tune},
};

/// TLS 握手记录的类型。连接的首个字节不是它，对端就没有在使用 TLS。
const HANDSHAKE_RECORD: u8 = 0x16;

/// 接入端的 TLS 设置。克隆共享同一份内容。
#[derive(Clone)]
pub struct ServerTls(TlsAcceptor);

impl ServerTls {
    /// 出口。同时接受两种隧道协议，由客户端按用途选择。
    ///
    /// 错误说明材料的问题，不含文件内容。
    pub fn new(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self> {
        Self::with_protocols(cert_pem, key_pem, &[Protocol::Packet, Protocol::Tcp])
    }

    /// 本机桥，只接受系统扩展的协议。
    pub fn bridge(identity: &BridgeIdentity) -> Result<Self> {
        Self::with_protocols(identity.cert.as_bytes(), identity.key.as_bytes(), &[Protocol::Bridge])
    }

    fn with_protocols(cert_pem: &[u8], key_pem: &[u8], protocols: &[Protocol]) -> Result<Self> {
        let chain = chain(cert_pem)?;
        let provider = tunnel_provider();
        let key = provider
            .key_provider
            .load_private_key(private_key(key_pem)?)
            .map_err(|_| Fault::plain("不支持的服务器私钥，请使用 RSA（2048 位以上）、ECDSA 或 Ed25519"))?;
        if key.public_key().is_some_and(|public| public != chain[0].spki) {
            return Err(Fault::new(
                "ERR_OSSL_X509_KEY_VALUES_MISMATCH",
                "服务器证书与私钥不匹配（key values mismatch），链中第一张须为服务器证书",
            ));
        }
        let identity = CertifiedKey::new(chain.into_iter().map(|certificate| certificate.der).collect(), key);
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .expect("所选套件支持 TLS 1.3")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(identity)));
        config.alpn_protocols = alpn(protocols);
        // 客户端从不恢复会话，票据只会多占记录和内存。
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Ok(Self(Arc::new(config).into()))
    }

    /// 完成握手并核对应用协议。握手期限从此刻算起，收到的数据不会延长它。
    ///
    /// 对端提前关闭时立即返回，不占着名额等到期限。
    pub async fn accept(&self, stream: TcpStream) -> Result<(TlsStream, Protocol)> {
        tune(&stream);
        let accepted = within(HANDSHAKE, self.handshake(stream)).await;
        accepted.unwrap_or_else(|| Err(Fault::new(HANDSHAKE_TIMED_OUT, "TLS 握手超时")))
    }

    async fn handshake(&self, stream: TcpStream) -> Result<(TlsStream, Protocol)> {
        let mut first = [0];
        if stream.peek(&mut first).await.map_err(fault::handshake)? == 0 {
            return Err(fault::closed());
        }
        if first[0] != HANDSHAKE_RECORD {
            // 误连的 SOCKS5、HTTP 客户端会把告警当成应答，不能回任何字节。
            sock::finish(stream, &[]).await;
            return Err(Fault::new(NOT_TLS, "对端没有使用 TLS"));
        }
        let accepting =
            self.0.accept_with(crate::Transport::from(stream), |connection| connection.set_buffer_limit(None));
        let stream = TlsStream::from(accepting.await.map_err(fault::handshake)?);
        // 完全不带 ALPN 的客户端也能完成握手，不能进入认证。
        let protocol = stream.get_ref().1.alpn_protocol().and_then(Protocol::from_alpn);
        protocol.map(|protocol| (stream, protocol)).ok_or_else(fault::no_client_protocol)
    }
}

/// 供人核对的服务器证书信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub expires: SystemTime,
    /// DER 的 SHA-256，大写十六进制，以冒号分隔。
    pub fingerprint: String,
}

/// 读出证书文件中的服务器证书。
pub fn describe(cert_pem: &[u8]) -> Result<Leaf> {
    let leaf = chain(cert_pem)?.swap_remove(0);
    let expires = leaf.not_after().ok_or_else(|| Fault::plain("服务器证书的有效期格式不正确"))?;
    let expires = OffsetDateTime::from_unix_timestamp(expires).expect("证书的年份只有四位");
    let hash = digest(&SHA256, &leaf.der);
    let fingerprint = hash.as_ref().iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":");
    Ok(Leaf { expires: expires.into(), fingerprint })
}

/// 证书文件中的全部证书，至少一张，第一张是服务器证书。
fn chain(pem: &[u8]) -> Result<Vec<Certificate>> {
    let chain: Vec<_> = certificates(pem)
        .collect::<Result<_, _>>()
        .map_err(|_| Fault::plain("服务器证书文件不完整或格式不正确，请检查 PEM 证书链"))?;
    if chain.is_empty() { Err(Fault::plain("服务器证书文件中没有 PEM 证书")) } else { Ok(chain) }
}

/// 文件中的第一把私钥，跳过 `EC PARAMETERS` 等其他段。
fn private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>> {
    for block in Blocks(pem) {
        let block = block.map_err(|_| Fault::plain("服务器私钥文件不完整或格式不正确，请检查 PEM 私钥"))?;
        let key = match block.label {
            b"PRIVATE KEY" => PrivateKeyDer::Pkcs8(block.der.into()),
            b"RSA PRIVATE KEY" if block.headers.is_empty() => PrivateKeyDer::Pkcs1(block.der.into()),
            b"EC PRIVATE KEY" if block.headers.is_empty() => PrivateKeyDer::Sec1(block.der.into()),
            b"ENCRYPTED PRIVATE KEY" | b"RSA PRIVATE KEY" | b"EC PRIVATE KEY" => {
                return Err(Fault::plain("服务器私钥已加密，请提供未加密的 PEM 私钥"));
            }
            _ => continue,
        };
        return Ok(key);
    }
    Err(Fault::plain("服务器私钥文件中没有 PEM 私钥"))
}
