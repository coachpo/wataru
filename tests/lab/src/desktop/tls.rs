//! 测试对端接入 TLS 的方式。不经过产品的封装，两边的错误不会互相抵消。

use rustls::{
    ServerConfig,
    crypto::{
        CryptoProvider,
        aws_lc_rs::{self, cipher_suite::TLS13_CHACHA20_POLY1305_SHA256, kx_group},
    },
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    version::TLS13,
};
use std::{fs, sync::Arc};
use tokio_rustls::TlsAcceptor;
use twinferry_lab::fixture;
use twinferry_tls::BridgeIdentity;

fn material(certificate: &[u8], key: &[u8]) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let chain = CertificateDer::pem_slice_iter(certificate).collect::<Result<_, _>>().expect("证书 PEM");
    (chain, PrivateKeyDer::from_pem_slice(key).expect("私钥 PEM"))
}

/// 冒充本机桥，算法和票据与真实的一侧相同，扩展只能凭缺陷本身认出它。`protocols` 为空时不协商应用协议。
pub fn bridge(identity: &BridgeIdentity, protocols: &[&[u8]]) -> TlsAcceptor {
    let (chain, key) = material(identity.cert.as_bytes(), identity.key.as_bytes());
    let provider = CryptoProvider {
        cipher_suites: vec![TLS13_CHACHA20_POLY1305_SHA256],
        kx_groups: vec![kx_group::X25519MLKEM768, kx_group::X25519],
        ..aws_lc_rs::default_provider()
    };
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&TLS13])
        .expect("套件支持 TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("身份可用");
    config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
    config.send_tls13_tickets = 0;
    TlsAcceptor::from(Arc::new(config))
}

/// 使用公开夹具证书的普通网站。
pub fn site() -> TlsAcceptor {
    let read = |name| fs::read(fixture::path(name)).expect("读取夹具证书");
    let (chain, key) = material(&read("tls-server.pem"), &read("tls-server-key.pem"));
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("默认套件支持 TLS")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("证书可用");
    TlsAcceptor::from(Arc::new(config))
}
