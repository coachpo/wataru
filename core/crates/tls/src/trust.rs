//! 服务器证书的信任判断。
//!
//! 先按 OpenSSL 的规则选出唯一一条证书链，再由 webpki 独立核对这条链，两者都通过才接受。
//! webpki 不检查信任锚的有效期与签发资格，也不看密钥用途；它还会在同名证书间反复尝试，
//! 接受 OpenSSL 会拒绝的组合。选链与补充检查都在这里完成，不能只依赖其中一方。
//!
//! 拒绝的原因沿用 OpenSSL 的错误名。界面、安装器和选路按名称归类，证书错误绝不能写成线路故障。

use crate::{
    certificate::{Certificate, Constraints, Issuing},
    names, pem,
};
use rustls::{
    CertificateError, DigitallySignedStruct, OtherError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature, verify_tls13_signature_with_raw_key},
    pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime},
};
use std::{fmt, sync::Arc, time::Duration};
use twinferry_base::Fault;
use webpki::{EndEntityCert, KeyUsage, VerifiedPath, anchor_from_trusted_cert, spki_for_anchor};

/// 证书有问题，但没有更具体的名称。
pub const UNTRUSTED: &str = "ERR_TUNNEL_CERTIFICATE";
/// webpki 最多接受 6 张中间证书，连同叶证书和根。
const MAX_CHAIN: usize = 8;

/// 信任集合。克隆共享同一份内容。
#[derive(Clone, Debug)]
pub struct Trust(pub(crate) Arc<Verifier>);

impl Trust {
    /// 随程序发布的公共根证书。不读取系统信任库，也不受环境变量影响。
    pub fn bundled() -> Self {
        Self::new(Vec::new(), webpki_roots::TLS_SERVER_ROOTS)
    }

    /// 只信任给定的证书，绝不回退到公共根证书。
    ///
    /// 内容损坏不在此报错：读到第一处损坏为止，之后的握手按已读到的证书判断。
    pub fn from_pem(pem: &[u8]) -> Self {
        Self::new(pem::certificates(pem).map_while(Result::ok).collect(), &[])
    }

    fn new(certificates: Vec<Certificate>, roots: &'static [TrustAnchor<'static>]) -> Self {
        let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;
        Self(Arc::new(Verifier { certificates, roots, algorithms }))
    }
}

pub(crate) struct Verifier {
    /// 私有信任文件中的证书，保持文件中的顺序。
    certificates: Vec<Certificate>,
    /// 公共根证书只有名称和公钥。
    roots: &'static [TrustAnchor<'static>],
    algorithms: WebPkiSupportedAlgorithms,
}

impl Verifier {
    pub fn verify(
        &self,
        leaf: &Certificate,
        sent: &[Certificate],
        name: &ServerName<'_>,
        now: i64,
    ) -> Result<(), Fault> {
        let chain = self.select(leaf, sent, now);
        if chain.problem(now, None).is_some() || !self.confirm(&chain, now) {
            return Err(fault(chain.problem(now, Some(&self.algorithms)).unwrap_or(UNTRUSTED)));
        }
        names::check(leaf, name)
    }

    /// 选出唯一一条证书链，不回溯。
    ///
    /// 每一级都先查信任集合，一旦用到其中的证书就不再回到对端提供的证书。候选有别的问题也照常选中，
    /// 由后面的检查拒绝整条链；跳过它会接受 OpenSSL 拒绝的组合。
    fn select<'a>(&'a self, leaf: &'a Certificate, sent: &'a [Certificate], now: i64) -> Chain<'a> {
        let mut chain = Chain { certificates: vec![leaf], presented: 1, anchored: false, roots: Vec::new() };
        while chain.certificates.len() <= MAX_CHAIN {
            let top = chain.top();
            let local = pick(top, self.certificates.iter(), now);
            if top.self_signed() {
                // 任何人都能仿造同名的自签名证书，只有与信任文件中的那一张逐字节相同才算受信任。
                if local.is_some_and(|known| known.der == top.der) {
                    chain.anchored = true;
                    chain.presented = chain.certificates.len() - 1;
                }
                break;
            }
            if let Some(issuer) = local {
                chain.certificates.push(issuer);
                chain.anchored = issuer.self_signed();
                if chain.anchored {
                    break;
                }
                continue;
            }
            let same_name = |root: &&TrustAnchor<'_>| root.subject.as_ref() == top.issuer_der;
            chain.roots = self.roots.iter().filter(same_name).cloned().collect();
            chain.anchored = !chain.roots.is_empty();
            if chain.anchored || chain.presented < chain.certificates.len() {
                break;
            }
            let used = &chain.certificates;
            let unused = |known: &&Certificate| used.iter().all(|earlier| earlier.der != known.der);
            let Some(issuer) = pick(top, sent.iter().filter(unused), now) else { break };
            chain.certificates.push(issuer);
            chain.presented += 1;
        }
        chain
    }

    /// 由 webpki 核对选出的链，包括签名、有效期、用途和名称约束。
    fn confirm(&self, chain: &Chain<'_>, now: i64) -> bool {
        let (leaf, issuers) = chain.certificates.split_first().expect("链中至少有叶证书");
        if chain.presented == 0 {
            // 对端出示的就是信任文件中的那张证书，没有需要核对的签发关系。
            return true;
        }
        let public = chain.roots.iter().filter(|root| root.name_constraints.is_some());
        let public = public.map(|_| Constraints { dns: true, email: false });
        let mut constraints = issuers.iter().filter_map(|issuer| issuer.constraints).chain(public);
        if !leaf.plain_leaf() {
            // webpki 不能处理这种叶证书，改为逐级核对签名。名称约束没有办法执行，有约束就拒绝。
            return constraints.next().is_none() && chain.problem(now, Some(&self.algorithms)).is_none();
        }
        // webpki 只对备用名执行约束，不看主题中的主机名和邮箱。
        if constraints.any(|kinds| kinds.email || kinds.dns && leaf.dns.is_empty()) {
            return false;
        }
        let private = if chain.roots.is_empty() { issuers.split_last() } else { None };
        let (root, between) = private.map_or((None, issuers), |(root, between)| (Some(root), between));
        let Ok(root) = root.map(|root| anchor_from_trusted_cert(&root.der)).transpose() else { return false };
        let roots = root.as_ref().map_or(chain.roots.as_slice(), std::slice::from_ref);
        let between: Vec<_> = between.iter().map(|certificate| certificate.der.clone()).collect();
        // webpki 会自行寻找更短或别的路径，只接受选定的这一条。
        let selected = |path: &VerifiedPath<'_>| {
            let same = path.intermediate_certificates().map(|issuer| issuer.der()).eq(between.iter().cloned());
            if same { Ok(()) } else { Err(webpki::Error::UnknownIssuer) }
        };
        let (algorithms, usage) = (self.algorithms.all, KeyUsage::server_auth());
        let time = UnixTime::since_unix_epoch(Duration::from_secs(now.unsigned_abs()));
        EndEntityCert::try_from(&leaf.der).is_ok_and(|leaf| {
            leaf.verify_for_usage(algorithms, roots, &between, time, usage, None, Some(&selected)).is_ok()
        })
    }
}

/// 选出的证书链，叶证书在前。
struct Chain<'a> {
    certificates: Vec<&'a Certificate>,
    /// 前几张来自对端，其余取自信任文件。
    presented: usize,
    /// 已到达受信任的根。
    anchored: bool,
    /// 与链顶签发者同名的公共根证书。私有信任文件的根是 `certificates` 的最后一张。
    roots: Vec<TrustAnchor<'static>>,
}

impl<'a> Chain<'a> {
    fn top(&self) -> &'a Certificate {
        self.certificates[self.certificates.len() - 1]
    }

    /// 链中的问题。有多个时以后面步骤发现的为准，与 OpenSSL 报告的一致。给出算法时才核对签名。
    fn problem(&self, now: i64, algorithms: Option<&WebPkiSupportedAlgorithms>) -> Option<&'static str> {
        self.invalid(now, algorithms).or_else(|| self.misused()).or_else(|| self.incomplete())
    }

    /// 第一步：没有到达受信任的根。
    fn incomplete(&self) -> Option<&'static str> {
        let single = self.certificates.len() == 1;
        if self.certificates.len() > MAX_CHAIN {
            Some("CERT_CHAIN_TOO_LONG")
        } else if self.certificates[0].weak {
            Some(UNTRUSTED)
        } else if self.anchored {
            None
        } else if self.top().self_signed() {
            Some(if single { "DEPTH_ZERO_SELF_SIGNED_CERT" } else { "SELF_SIGNED_CERT_IN_CHAIN" })
        } else if self.presented < self.certificates.len() {
            Some("UNABLE_TO_GET_ISSUER_CERT")
        } else {
            Some("UNABLE_TO_GET_ISSUER_CERT_LOCALLY")
        }
    }

    /// 第二步：签发资格、用途和强度，自下而上。
    fn misused(&self) -> Option<&'static str> {
        let mut found = None;
        let mut issuers = 0;
        for (depth, certificate) in self.certificates.iter().enumerate() {
            let issuing = depth > 0;
            // 中间证书必须写明自己是 CA，只有根证书可以从用途或版本推断。
            let root = depth == self.certificates.len() - 1 && self.roots.is_empty();
            let least = if root { Issuing::Implied } else { Issuing::Declared };
            if certificate.unsupported {
                found = Some(UNTRUSTED);
            }
            if issuing && certificate.issuing() < least {
                found = Some("INVALID_CA");
            }
            if !certificate.serves(issuing) {
                found = Some("INVALID_PURPOSE");
            }
            if depth > 1 && certificate.path_len().is_some_and(|limit| issuers > limit) {
                found = Some("PATH_LENGTH_EXCEEDED");
            }
            issuers += u32::from(issuing && !certificate.self_issued());
        }
        let weak = self.certificates[1..].iter().any(|issuer| issuer.weak);
        if weak { Some(UNTRUSTED) } else { found }
    }

    /// 第三步：签名与有效期，自上而下。
    fn invalid(&self, now: i64, algorithms: Option<&WebPkiSupportedAlgorithms>) -> Option<&'static str> {
        let mut found = None;
        let mut issuer = None;
        let mut subjects = self.certificates.as_slice();
        if self.roots.is_empty() && !self.top().self_signed() {
            // 链不完整。最上面一张只提供公钥，自身无从核对。
            if let [_, _, ..] = subjects {
                (issuer, subjects) = (Some(self.top()), &subjects[..subjects.len() - 1]);
            } else {
                found = Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE");
            }
        }
        for subject in subjects.iter().rev() {
            if issuer.is_some_and(|issuer: &Certificate| !issuer.signs()) {
                found = Some(UNTRUSTED);
            }
            if let Some(algorithms) = algorithms {
                match self.signed(subject, issuer, algorithms) {
                    Some(true) => {}
                    Some(false) => found = Some("CERT_SIGNATURE_FAILURE"),
                    None => found = Some(UNTRUSTED),
                }
            }
            found = subject.lapse(now).or(found);
            issuer = Some(subject);
        }
        found
    }

    /// `issuer` 为空时，`subject` 由公共根证书签发，或自身就是信任文件中的根。
    fn signed(
        &self,
        subject: &Certificate,
        issuer: Option<&Certificate>,
        algorithms: &WebPkiSupportedAlgorithms,
    ) -> Option<bool> {
        match issuer {
            // 弱密钥已按强度拒绝，密码库也不会用它核对。
            Some(issuer) if issuer.weak => Some(true),
            Some(issuer) => subject.signed_with(&issuer.spki, algorithms),
            None if self.roots.is_empty() => Some(true),
            None => {
                let checked = |root| subject.signed_with(&spki_for_anchor(root), algorithms);
                self.roots.iter().filter_map(checked).max()
            }
        }
    }
}

/// 从候选中找出签发者。优先取第一张在有效期内的，都不在时取到期最晚的。
fn pick<'a>(
    subject: &Certificate,
    candidates: impl Iterator<Item = &'a Certificate>,
    now: i64,
) -> Option<&'a Certificate> {
    let matching: Vec<_> = candidates.filter(|candidate| subject.issued_by(candidate)).collect();
    let valid = matching.iter().find(|candidate| candidate.lapse(now).is_none());
    valid.or_else(|| matching.iter().max_by_key(|candidate| candidate.not_after())).copied()
}

fn fault(code: &'static str) -> Fault {
    Fault::new(
        code,
        match code {
            "DEPTH_ZERO_SELF_SIGNED_CERT" => "服务器使用自签名证书，且不在信任证书中",
            "SELF_SIGNED_CERT_IN_CHAIN" => "证书链终止于不受信任的自签名证书",
            "UNABLE_TO_GET_ISSUER_CERT_LOCALLY" => "信任证书中没有这条证书链的签发者",
            "UNABLE_TO_GET_ISSUER_CERT" => "信任证书缺少根证书",
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE" => "找不到服务器证书的签发者",
            "CERT_SIGNATURE_FAILURE" => "证书签名无效",
            "CERT_NOT_YET_VALID" => "证书尚未生效",
            "CERT_HAS_EXPIRED" => "证书已过期",
            "INVALID_CA" => "证书链中有不能签发证书的签发者",
            "INVALID_PURPOSE" => "证书用途不包括 TLS 服务器",
            "PATH_LENGTH_EXCEEDED" => "证书链超过签发者允许的长度",
            "CERT_CHAIN_TOO_LONG" => "证书链过长",
            _ => "隧道服务器证书验证失败",
        },
    )
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Verifier({} 张私有证书，{} 张公共根证书)", self.certificates.len(), self.roots.len())
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let leaf = parse(end_entity)?;
        let sent = intermediates.iter().map(parse).collect::<Result<Vec<_>, _>>()?;
        let now = now.as_secs().try_into().map_err(|_| rustls::Error::FailedToGetCurrentTime)?;
        self.verify(&leaf, &sent, server_name, now).map_err(carry)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        if !parse(cert)?.signs_key_exchange() {
            return Err(carry(fault("INVALID_PURPOSE")));
        }
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // 直接用公钥核对，v1 证书也能处理。
        verify_tls13_signature_with_raw_key(message, &parse(cert)?.spki, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn parse(der: &CertificateDer<'_>) -> Result<Certificate, rustls::Error> {
    Certificate::parse(der.clone().into_owned()).ok_or_else(|| carry(fault(UNTRUSTED)))
}

/// 让错误码随 rustls 的错误传出，由 [`crate::fault::handshake`] 取回。
fn carry(fault: Fault) -> rustls::Error {
    CertificateError::Other(OtherError(Arc::new(fault))).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pem: &[u8]) -> Certificate {
        pem::certificates(pem).next().unwrap().unwrap()
    }

    fn code(trust: &Trust, leaf: &Certificate, sent: &[Certificate], now: i64) -> String {
        let result = trust.0.verify(leaf, sent, &names::server_name("localhost").unwrap(), now);
        result.map_or_else(|fault| fault.code().to_owned(), |()| "OK".to_owned())
    }

    /// 公共根证书不经过私有信任文件的那条路径，真实网站的证书又不能放进测试。
    #[test]
    fn public_roots_are_known_only_by_name_and_key() {
        let ca = read(include_bytes!("../../../test/fixtures/tls-ca.pem"));
        let leaf = read(include_bytes!("../../../test/fixtures/tls-server.pem"));
        let expired = read(include_bytes!("../../../test/fixtures/tls-expired-server.pem"));
        let other = read(include_bytes!("../../../test/fixtures/tls-wrong-ca.pem"));
        let anchor = |ca: &Certificate| anchor_from_trusted_cert(&ca.der).unwrap().to_owned();
        let namesake = TrustAnchor { subject: anchor(&ca).subject, ..anchor(&other) };
        let now = UnixTime::now().as_secs() as i64;
        let verify = |root, leaf, sent: &[_]| code(&Trust::new(Vec::new(), Vec::leak(vec![root])), leaf, sent, now);
        assert_eq!(verify(anchor(&ca), &leaf, &[]), "OK");
        assert_eq!(verify(anchor(&ca), &expired, &[]), "CERT_HAS_EXPIRED");
        assert_eq!(verify(anchor(&other), &leaf, &[]), "UNABLE_TO_VERIFY_LEAF_SIGNATURE");
        assert_eq!(verify(anchor(&other), &leaf, &[ca]), "SELF_SIGNED_CERT_IN_CHAIN");
        assert_eq!(verify(namesake, &leaf, &[]), "CERT_SIGNATURE_FAILURE");
    }

    #[test]
    fn the_first_second_is_valid_and_the_last_is_not() {
        let trust = Trust::from_pem(include_bytes!("../../../test/fixtures/tls-ca.pem"));
        let leaf = read(include_bytes!("../../../test/fixtures/tls-server.pem"));
        // 2026-11-04T08:42:57Z 至 2126-10-11T08:42:57Z
        let (from, until) = (1_793_781_777, 4_947_381_777);
        for (now, expected) in
            [(from - 1, "CERT_NOT_YET_VALID"), (from, "OK"), (until - 1, "OK"), (until, "CERT_HAS_EXPIRED")]
        {
            assert_eq!(code(&trust, &leaf, &[], now), expected, "{now}");
        }
    }
}
