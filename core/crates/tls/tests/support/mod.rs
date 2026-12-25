//! 真实回环连接与现场签发的证书。只用公开夹具和临时身份。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use aws_lc_rs::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
};
use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion,
    crypto::{
        CryptoProvider,
        aws_lc_rs::{default_provider, sign::any_supported_type},
    },
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    sign::{CertifiedKey, SingleCertAndKey},
};
use std::{sync::Arc, time::Duration};
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use twinferry_base::{Abort, Result, Target, dial::Dial, resolve::Resolver};
use twinferry_tls::{ClientTls, Protocol, ServerTls, TlsDial, TlsStream, Trust};
use x509_parser::der_parser::asn1_rs::{Any, FromDer};

pub const CA: &[u8] = include_bytes!("../../../../test/fixtures/tls-ca.pem");
pub const CERT: &[u8] = include_bytes!("../../../../test/fixtures/tls-server.pem");
pub const KEY: &[u8] = include_bytes!("../../../../test/fixtures/tls-server-key.pem");
pub const WRONG_CA: &[u8] = include_bytes!("../../../../test/fixtures/tls-wrong-ca.pem");
pub const EXPIRED_CERT: &[u8] = include_bytes!("../../../../test/fixtures/tls-expired-server.pem");

pub const LIMIT: Duration = Duration::from_secs(5);

/// 一次拨号的参数。默认按公开夹具建立 TCP 隧道。
pub struct Attempt<'a> {
    pub port: u16,
    pub name: &'a str,
    pub trust: Trust,
    pub packet: bool,
    pub timeout: Duration,
    pub signal: Abort,
}

impl Attempt<'_> {
    pub fn to(port: u16) -> Self {
        Self {
            port,
            name: "localhost",
            trust: Trust::from_pem(CA),
            packet: false,
            timeout: LIMIT,
            signal: Abort::new(),
        }
    }

    pub async fn dial(&self) -> Result<TlsStream> {
        self.dial_with(&ClientTls::new(&self.trust)).await
    }

    /// 用给定的设置拨号，不看 `trust`。
    pub async fn dial_with(&self, tls: &ClientTls) -> Result<TlsStream> {
        let target = Target::new("127.0.0.1", self.port);
        let resolver = Resolver::new(Duration::ZERO);
        let dial =
            Dial { target: &target, timeout: self.timeout, resolver: &resolver, avoid: None, signal: &self.signal };
        TlsDial { dial, name: self.name, tls, packet: self.packet }.connect().await
    }

    /// 错误码；成功时为 `OK`。
    pub async fn outcome(&self) -> String {
        self.dial().await.map_or_else(|fault| fault.code().to_owned(), |_| "OK".to_owned())
    }
}

pub async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

pub fn exit() -> ServerTls {
    ServerTls::new(CERT, KEY).unwrap()
}

/// 接入一条连接并完成握手。
pub async fn accept(listener: &TcpListener, tls: &ServerTls) -> Result<(TlsStream, Protocol)> {
    tls.accept(listener.accept().await.unwrap().0).await
}

/// 可以不符合隧道要求的客户端，信任 `ca`。
pub fn connector(ca: &[u8], versions: &[&'static SupportedProtocolVersion], protocols: &[&str]) -> TlsConnector {
    connector_with(default_provider(), ca, versions, protocols)
}

pub fn connector_with(
    provider: CryptoProvider,
    ca: &[u8],
    versions: &[&'static SupportedProtocolVersion],
    protocols: &[&str],
) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca).unwrap()).unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = protocols.iter().map(|name| name.as_bytes().to_vec()).collect();
    Arc::new(config).into()
}

/// 出示任意证书的服务端，不核对证书，也不核对私钥是否匹配。
pub fn presenting(versions: &[&'static SupportedProtocolVersion], leaf: Vec<u8>, key: &KeyPair) -> TlsAcceptor {
    let key = any_supported_type(&PrivateKeyDer::Pkcs8(key.serialize_der().into())).unwrap();
    let identity = CertifiedKey::new(vec![leaf.into()], key);
    let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(identity)));
    config.alpn_protocols = vec![Protocol::Tcp.alpn().to_vec()];
    Arc::new(config).into()
}

pub async fn pair() -> (TcpStream, TcpStream) {
    let (listener, port) = listen().await;
    let (client, server) = tokio::join!(TcpStream::connect(("127.0.0.1", port)), listener.accept());
    (client.unwrap(), server.unwrap().0)
}

/// 一张证书和它的私钥。
pub struct Identity {
    certificate: rcgen::Certificate,
    pub key: KeyPair,
    pub der: Vec<u8>,
}

impl Identity {
    /// 由 `issuer` 签发，为空时自签名。
    pub fn issue(issuer: Option<&Self>, params: CertificateParams) -> Self {
        Self::with_key(issuer, params, KeyPair::generate().unwrap())
    }

    pub fn with_key(issuer: Option<&Self>, params: CertificateParams, key: KeyPair) -> Self {
        let certificate = match issuer {
            Some(issuer) => params.signed_by(&key, &issuer.certificate, &issuer.key),
            None => params.self_signed(&key),
        }
        .unwrap();
        let der = certificate.der().to_vec();
        Self { certificate, key, der }
    }

    /// 改写待签名的内容并重新签名，得到签发工具写不出的证书。
    pub fn rewrite(mut self, issuer: Option<&Self>, change: impl FnOnce(&mut Vec<Vec<u8>>)) -> Self {
        let mut parts = children(content(&self.der));
        let mut fields = children(content(&parts[0]));
        change(&mut fields);
        parts[0] = wrap(0x30, &fields.concat());
        let key = issuer.map_or(&self.key, |issuer| &issuer.key).serialize_der();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &key).unwrap();
        let signature = key.sign(&SystemRandom::new(), &parts[0]).unwrap();
        parts[2] = wrap(3, &[&[0], signature.as_ref()].concat());
        self.der = wrap(0x30, &parts.concat());
        self
    }

    /// 去掉版本号和全部扩展，成为 v1 证书。
    pub fn v1(self, issuer: Option<&Self>) -> Self {
        self.rewrite(issuer, |fields| fields.retain(|field| !matches!(field[0], 0xa0 | 0xa3)))
    }

    pub fn pem(&self) -> String {
        pem("CERTIFICATE", &self.der)
    }
}

pub fn pem(label: &str, der: &[u8]) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let text = STANDARD.encode(der);
    let lines: Vec<_> = text.as_bytes().chunks(64).map(|line| std::str::from_utf8(line).unwrap()).collect();
    format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
}

pub fn bundle<'a>(identities: impl IntoIterator<Item = &'a Identity>) -> String {
    identities.into_iter().map(Identity::pem).collect()
}

pub fn content(der: &[u8]) -> &[u8] {
    Any::from_der(der).unwrap().1.data
}

pub fn children(mut content: &[u8]) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    while !content.is_empty() {
        let (rest, _) = Any::from_der(content).unwrap();
        found.push(content[..content.len() - rest.len()].to_vec());
        content = rest;
    }
    found
}

pub fn wrap(tag: u8, content: &[u8]) -> Vec<u8> {
    let length = content.len();
    let header = match length {
        0..128 => vec![tag, length as u8],
        128..256 => vec![tag, 0x81, length as u8],
        _ => vec![tag, 0x82, (length >> 8) as u8, length as u8],
    };
    [header, content.to_vec()].concat()
}

/// 没有任何扩展的参数。
pub fn bare(common_name: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.not_before = OffsetDateTime::now_utc() - Duration::from_secs(86_400);
    params.not_after = OffsetDateTime::now_utc() + Duration::from_secs(86_400);
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, common_name);
    params
}

/// 常规的 CA。
pub fn authority(common_name: &str) -> CertificateParams {
    let mut params = bare(common_name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.use_authority_key_identifier_extension = true;
    params
}

/// 常规的服务器证书，身份为 `exit.test` 和 `127.0.0.1`。
pub fn server() -> CertificateParams {
    let mut params = bare("exit.test");
    params.subject_alt_names =
        vec![SanType::DnsName("exit.test".try_into().unwrap()), SanType::IpAddress([127, 0, 0, 1].into())];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params
}

pub fn extension(oid: &[u64], critical: bool, content: &[u8]) -> CustomExtension {
    let mut extension = CustomExtension::from_oid_content(oid, content.to_vec());
    extension.set_criticality(critical);
    extension
}
