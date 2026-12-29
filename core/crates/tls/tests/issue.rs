//! 现场签发的出口身份：结构、有效期，以及客户端能否用它核对出口。

mod support;

use rustls::pki_types::{CertificateDer, pem::PemObject};
use support::*;
use time::OffsetDateTime;
use wataru_tls::{ExitIdentity, ServerTls, Trust, describe};
use x509_parser::{certificate::X509Certificate, extensions::GeneralName, prelude::FromDer};

fn server(identity: &ExitIdentity) -> ServerTls {
    ServerTls::new(identity.certificate.as_bytes(), identity.key.as_bytes()).unwrap()
}

/// 客户端以 `identity` 的 CA 和 `name` 连接 `served`，返回错误码或 `OK`。
async fn dial(served: &ServerTls, identity: &ExitIdentity, name: &str) -> String {
    let (listener, port) = listen().await;
    let attempt = Attempt { name, trust: Trust::from_pem(identity.ca.as_bytes()), ..Attempt::to(port) };
    let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, served));
    outcome
}

#[tokio::test]
async fn clients_accept_the_exit_only_with_its_own_ca_and_name() {
    let identity = ExitIdentity::issue("exit.test").unwrap();
    let (served, other) = (server(&identity), ExitIdentity::issue("exit.test").unwrap());
    assert_eq!(dial(&served, &identity, "exit.test").await, "OK");
    assert_eq!(dial(&served, &identity, "other.test").await, "ERR_TLS_CERT_ALTNAME_INVALID");
    // 重新签发的 CA 名称相同，公钥不同。
    assert_ne!(dial(&served, &other, "exit.test").await, "OK");
    for address in ["192.0.2.7", "2001:db8::7"] {
        let identity = ExitIdentity::issue(address).unwrap();
        assert_eq!(dial(&server(&identity), &identity, address).await, "OK", "{address}");
    }
}

#[test]
fn a_private_ca_signs_one_leaf_and_keeps_no_key() {
    let identity = ExitIdentity::issue("exit.test").unwrap();
    let [ca, leaf] =
        [&identity.ca, &identity.certificate].map(|pem| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap());
    let ca = X509Certificate::from_der(&ca).unwrap().1;
    let leaf = X509Certificate::from_der(&leaf).unwrap().1;
    assert_eq!(ca.subject().to_string(), "CN=Wataru Exit CA");
    let constraints = ca.basic_constraints().unwrap().unwrap().value;
    assert_eq!((constraints.ca, constraints.path_len_constraint), (true, Some(0)));
    assert_eq!(leaf.issuer(), ca.subject());
    assert!(!leaf.is_ca());
    let usage = leaf.extended_key_usage().unwrap().unwrap().value;
    assert!(usage.server_auth && !usage.client_auth && !usage.any);
    let names = &leaf.subject_alternative_name().unwrap().unwrap().value.general_names;
    assert_eq!(names[..], [GeneralName::DNSName("exit.test")]);

    let days = |certificate: &X509Certificate<'_>| {
        let validity = certificate.validity();
        (validity.not_after.to_datetime() - validity.not_before.to_datetime()).whole_days()
    };
    assert_eq!((days(&ca), days(&leaf)), (3651, 366));
    let expires = OffsetDateTime::from(describe(identity.certificate.as_bytes()).unwrap().expires);
    assert_eq!((expires - OffsetDateTime::now_utc()).whole_days(), 364);

    // 只有出口私钥，没有签发用的私钥。
    assert_eq!(identity.key.matches("PRIVATE KEY-----").count(), 2);
    assert!(!identity.ca.contains("PRIVATE") && !identity.certificate.contains("PRIVATE"));
    let shown = format!("{identity:?}");
    assert!(shown.contains("BEGIN CERTIFICATE") && !shown.contains("PRIVATE"));
}

#[test]
fn every_identity_has_its_own_secrets() {
    let [one, two] = [(); 2].map(|()| ExitIdentity::issue("exit.test").unwrap());
    assert!(one.key != two.key && one.ca != two.ca && one.token != two.token);
    assert_eq!(ExitIdentity::issue("a..test").unwrap_err().field.as_deref(), Some("serverName"));
}
