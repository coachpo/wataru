//! 签发出口的身份。

use crate::{names::check_certificate_name, random};
use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use std::fmt;
use time::{Duration, OffsetDateTime};
use wataru_base::{Result, config::Token};

/// CA 和服务器证书的有效天数。
const CA_DAYS: i64 = 3650;
const LEAF_DAYS: i64 = 365;

/// 一个出口专用的身份：私有 CA、服务器证书和客户端凭据。证书和私钥都是 PEM。
///
/// 签发用的 CA 私钥用后即弃，不能续签。证书到期、材料泄露时整套更换，再把新的 CA 和凭据交给客户端。
#[derive(Clone)]
pub struct ExitIdentity {
    /// 客户端用来核对出口。
    pub ca: String,
    pub certificate: String,
    /// 服务器私钥，只留在出口一侧。
    pub key: String,
    /// 客户端凭据。
    pub token: Token,
}

impl ExitIdentity {
    /// `name` 是客户端应当核对的 DNS 名或 IP，与它实际拨号的地址无关。
    pub fn issue(name: &str) -> Result<Self> {
        check_certificate_name(name)?;
        let now = OffsetDateTime::now_utc();
        let validity = |params: &mut CertificateParams, days| {
            // 两端的时钟可能相差几分钟。
            params.not_before = now - Duration::days(1);
            params.not_after = now + Duration::days(days);
        };
        let mut issuer = CertificateParams::default();
        validity(&mut issuer, CA_DAYS);
        issuer.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        issuer.distinguished_name.push(DnType::CommonName, "Wataru Exit CA");
        issuer.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let signing_key = generate();
        let ca = issuer.self_signed(&signing_key).expect("固定结构的证书总能签发");

        let mut server = CertificateParams::new(vec![name.to_owned()]).expect("名称已检查");
        validity(&mut server, LEAF_DAYS);
        server.distinguished_name.push(DnType::CommonName, name);
        server.key_usages.push(KeyUsagePurpose::DigitalSignature);
        server.extended_key_usages.push(ExtendedKeyUsagePurpose::ServerAuth);
        server.use_authority_key_identifier_extension = true;
        let key = generate();
        let certificate = server.signed_by(&key, &ca, &signing_key).expect("固定结构的证书总能签发");
        Ok(Self { ca: ca.pem(), certificate: certificate.pem(), key: key.serialize_pem(), token: Token::new(random()) })
    }
}

fn generate() -> KeyPair {
    KeyPair::generate().expect("系统随机数可用")
}

impl fmt::Debug for ExitIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExitIdentity").field("certificate", &self.certificate).finish_non_exhaustive()
    }
}
