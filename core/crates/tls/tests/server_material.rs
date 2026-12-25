//! 出口的证书与私钥文件。

mod support;

use rcgen::{KeyPair, PKCS_ECDSA_P384_SHA384, PKCS_ED25519};
use rustls::pki_types::{PrivatePkcs8KeyDer, pem::PemObject};
use support::*;
use twinferry_base::clock::iso;
use twinferry_tls::{ServerTls, Trust, describe};

async fn handshake(cert: &str, key: &str, name: &str) -> String {
    let tls = ServerTls::new(cert.as_bytes(), key.as_bytes()).unwrap();
    let (listener, port) = listen().await;
    let attempt = Attempt { name, trust: Trust::from_pem(cert.as_bytes()), ..Attempt::to(port) };
    let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
    outcome
}

#[tokio::test]
async fn accepts_the_usual_unencrypted_key_formats() {
    let identity = Identity::issue(None, server());
    let cert = identity.pem();
    let pkcs8 = identity.key.serialize_pem();
    // PKCS#8 的末尾 109 字节就是 P-256 的 SEC1 私钥，RSA 的前 26 字节之后则是 PKCS#1 私钥。
    let der = identity.key.serialize_der();
    let sec1 = pem("EC PRIVATE KEY", &der[der.len() - 109..]);
    // openssl ecparam -genkey 会先写出曲线参数。
    let with_parameters = pem("EC PARAMETERS", &[6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7]) + &sec1;
    let windows = format!("\u{feff}{}", pkcs8.replace('\n', "\r\n"));
    let combined = format!("{cert}{pkcs8}");
    for (case, key) in [
        ("PKCS#8", &pkcs8),
        ("SEC1", &sec1),
        ("SEC1 与曲线参数", &with_parameters),
        ("BOM 与 CRLF", &windows),
        ("与证书同一文件", &combined),
    ] {
        assert_eq!(handshake(&cert, key, "exit.test").await, "OK", "{case}");
    }
    for algorithm in [&PKCS_ECDSA_P384_SHA384, &PKCS_ED25519] {
        let identity = Identity::with_key(None, server(), KeyPair::generate_for(algorithm).unwrap());
        assert_eq!(handshake(&identity.pem(), &identity.key.serialize_pem(), "exit.test").await, "OK");
    }

    let rsa = PrivatePkcs8KeyDer::from_pem_slice(KEY).unwrap();
    let pkcs1 = pem("RSA PRIVATE KEY", &rsa.secret_pkcs8_der()[26..]);
    let tls = ServerTls::new(CERT, pkcs1.as_bytes()).unwrap();
    let (listener, port) = listen().await;
    let attempt = Attempt::to(port);
    let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
    assert_eq!(outcome, "OK");

    // 没有扩展的旧证书照常出示，由客户端判断。
    let old = Identity::issue(None, bare("exit.test")).v1(None);
    assert_eq!(handshake(&old.pem(), &old.key.serialize_pem(), "exit.test").await, "OK");
}

#[test]
fn describes_the_server_certificate_of_a_chain() {
    let leaf = describe(&[CERT, CA].concat()).unwrap();
    assert_eq!(
        leaf.fingerprint,
        "BE:7F:BD:46:8C:BC:E4:1C:78:05:8B:00:DC:C6:08:70:0B:FA:5F:24:50:17:D0:E9:E4:90:6D:88:72:64:90:0C"
    );
    assert_eq!(iso(leaf.expires), "2126-10-11T08:42:57.000Z");
    assert_eq!(describe(b"").unwrap_err().to_string(), "服务器证书文件中没有 PEM 证书");
}

#[test]
fn explains_unusable_files_without_quoting_them() {
    let (cert, key) = (std::str::from_utf8(CERT).unwrap(), std::str::from_utf8(KEY).unwrap());
    let other = Identity::issue(None, server());
    let legacy = key.replace("PRIVATE KEY", "RSA PRIVATE KEY").replacen(
        '\n',
        "\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\n",
        1,
    );
    for (case, cert, key, expected) in [
        ("空证书文件", "", key, "服务器证书文件中没有 PEM 证书"),
        ("证书文件里是私钥", key, key, "服务器证书文件中没有 PEM 证书"),
        ("证书链中途损坏", &format!("{cert}-----BEGIN CERTIFICATE-----\n!!!!\n"), key, "服务器证书文件不完整"),
        ("空私钥文件", cert, "", "服务器私钥文件中没有 PEM 私钥"),
        ("私钥文件里是证书", cert, cert, "服务器私钥文件中没有 PEM 私钥"),
        ("私钥截断", cert, &key[..200], "服务器私钥文件不完整"),
        ("PKCS#8 加密私钥", cert, &pem("ENCRYPTED PRIVATE KEY", &[0x30, 0]), "服务器私钥已加密"),
        ("旧式加密私钥", cert, &legacy, "服务器私钥已加密"),
        ("内容不是私钥", cert, &pem("PRIVATE KEY", &[0x30, 0]), "不支持的服务器私钥"),
        ("算法不同的私钥", cert, &other.key.serialize_pem(), "key values mismatch"),
        ("CA 证书与服务器私钥", std::str::from_utf8(CA).unwrap(), key, "key values mismatch"),
    ] {
        let fault = ServerTls::new(cert.as_bytes(), key.as_bytes()).err().unwrap_or_else(|| panic!("{case}"));
        let text = fault.to_string();
        assert!(text.contains(expected), "{case}: {text}");
        assert!(!key.lines().any(|line| line.len() > 20 && text.contains(line)), "{case}");
    }
    let mismatch = ServerTls::new(CA, KEY).err().unwrap();
    assert_eq!(mismatch.code(), "ERR_OSSL_X509_KEY_VALUES_MISMATCH");
}
