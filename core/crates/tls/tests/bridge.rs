//! 本机桥的身份与握手。

mod support;

use base64::{Engine, engine::general_purpose::STANDARD};
use rustls::{
    pki_types::{CertificateDer, ServerName, pem::PemObject},
    version::TLS13,
};
use std::ops::Range;
use support::*;
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use twinferry_tls::{BridgeIdentity, Protocol, ServerTls};
use x509_parser::{certificate::X509Certificate, prelude::FromDer};

/// 待签名内容，[`VARIABLE`] 各处以零填充。
///
/// 系统扩展只信任逐字节相同的叶证书，系统的证书校验又对编码很挑剔，改动结构前须在独立的扩展进程中实测。
const TEMPLATE: &str = "\
    30820125a00302010202110100000000000000000000000000000000300a06082a8648ce3d040302301d311b3019060355\
    04030c125477696e4665727279204c6f6f706261636b301e170d3030303030303030303030305a170d3030303030303030\
    303030305a301d311b301906035504030c125477696e4665727279204c6f6f706261636b3059301306072a8648ce3d0201\
    06082a8648ce3d030107034200040000000000000000000000000000000000000000000000000000000000000000000000\
    0000000000000000000000000000000000000000000000000000000000a3463044300c0603551d130101ff040230003\
    00e0603551d0f0101ff04040302078030130603551d25040c300a06082b06010505070301300f0603551d11040830068704\
    7f000001";

/// 每次不同的部分：序列号、起始时间、到期时间和公钥。
const VARIABLE: [(Range<usize>, u8); 4] = [(12..28, 0), (75..87, b'0'), (90..102, b'0'), (161..225, 0)];

#[test]
fn every_identity_is_a_fresh_loopback_leaf_with_a_fixed_structure() {
    let identity = BridgeIdentity::create();
    let der = CertificateDer::from_pem_slice(identity.cert.as_bytes()).unwrap();
    assert_eq!(STANDARD.encode(&der), identity.certificate);
    let (rest, leaf) = X509Certificate::from_der(&der).unwrap();
    assert!(rest.is_empty());

    let mut signed = leaf.tbs_certificate.as_ref().to_vec();
    for (range, zero) in VARIABLE {
        signed[range].fill(zero);
    }
    let template: Vec<_> = TEMPLATE.as_bytes().chunks(2).map(|pair| std::str::from_utf8(pair).unwrap()).collect();
    let template: Vec<_> = template.iter().map(|pair| u8::from_str_radix(pair, 16).unwrap()).collect();
    assert_eq!(signed, template);

    let now = OffsetDateTime::now_utc();
    let validity = leaf.validity();
    assert_eq!((validity.not_after.to_datetime() - validity.not_before.to_datetime()).whole_days(), 366);
    assert!((now - validity.not_before.to_datetime() - time::Duration::days(1)).whole_seconds().abs() < 60);
    assert_eq!(STANDARD.decode(&identity.token).unwrap().len(), 32);

    let other = BridgeIdentity::create();
    assert_ne!(identity.key, other.key);
    assert_ne!(identity.certificate, other.certificate);
    assert_ne!(identity.token, other.token);
    assert!(ServerTls::bridge(&identity).is_ok());
    // 别的私钥与这张证书不匹配。
    assert!(ServerTls::bridge(&BridgeIdentity { key: other.key, ..identity }).is_err());
}

#[test]
fn secrets_stay_out_of_debug_output_but_cross_the_supervisor_channel() {
    let identity = BridgeIdentity::create();
    let shown = format!("{identity:?}");
    assert!(shown.contains(&identity.certificate));
    assert!(!shown.contains(&identity.token) && !shown.contains("PRIVATE KEY"));

    let fields = [&identity.key, &identity.cert, &identity.certificate, &identity.token].map(Clone::clone);
    let names = ["key", "cert", "certificate", "token"];
    let values = names.into_iter().zip(fields);
    let entries = serde::de::value::MapDeserializer::<_, serde::de::value::Error>::new(values);
    assert_eq!(<BridgeIdentity as serde::Deserialize>::deserialize(entries).unwrap(), identity);
}

#[tokio::test]
async fn only_the_extension_protocol_is_accepted() {
    let identity = BridgeIdentity::create();
    let tls = ServerTls::bridge(&identity).unwrap();
    let (listener, port) = listen().await;
    const REFUSED: Option<&str> = Some("ERR_TUNNEL_ALPN");
    for (protocols, code) in [(&["twinferry/local-2"][..], None), (&["twinferry/7"], REFUSED), (&[], REFUSED)] {
        let connector = connector(identity.cert.as_bytes(), &[&TLS13], protocols);
        let client = async {
            let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            connector.connect(ServerName::try_from("127.0.0.1").unwrap(), stream).await
        };
        let (client, server) = tokio::join!(client, accept(&listener, &tls));
        let Some(code) = code else {
            let (mut client, (mut server, protocol)) = (client.unwrap(), server.unwrap());
            assert_eq!(protocol, Protocol::Bridge);
            client.write_all(b"token").await.unwrap();
            client.flush().await.unwrap();
            let mut token = [0; 5];
            server.read_exact(&mut token).await.unwrap();
            assert_eq!(&token, b"token");
            continue;
        };
        assert_eq!(server.unwrap_err().code(), code);
    }
}
