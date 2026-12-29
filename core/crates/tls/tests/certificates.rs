//! 证书与主机身份的接受范围。
//!
//! 每一行都经真实握手。期望值取自 OpenSSL 3.5 对同一组证书的结果，比它更严和错误码不同的几处单独注明。

mod support;

use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, DnValue, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    KeyPair, KeyUsagePurpose, NameConstraints, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_ED25519, SanType,
};
use rustls::version::{TLS12, TLS13};
use support::*;
use time::OffsetDateTime;
use tokio::{io::AsyncReadExt, net::TcpListener};
use wataru_tls::{ServerTls, TlsStream, Trust, WebTls};

const OK: &str = "OK";
const NAME: &str = "ERR_TLS_CERT_ALTNAME_INVALID";
const EXPIRED: &str = "CERT_HAS_EXPIRED";
const EARLY: &str = "CERT_NOT_YET_VALID";
const LEAF: &str = "UNABLE_TO_VERIFY_LEAF_SIGNATURE";
const SELF_SIGNED: &str = "DEPTH_ZERO_SELF_SIGNED_CERT";
const IN_CHAIN: &str = "SELF_SIGNED_CERT_IN_CHAIN";
const NO_ISSUER: &str = "UNABLE_TO_GET_ISSUER_CERT";
const NO_ISSUER_LOCALLY: &str = "UNABLE_TO_GET_ISSUER_CERT_LOCALLY";
const SIGNATURE: &str = "CERT_SIGNATURE_FAILURE";
const NOT_CA: &str = "INVALID_CA";
const PURPOSE: &str = "INVALID_PURPOSE";
const PATH: &str = "PATH_LENGTH_EXCEEDED";
/// OpenSSL 没有给出名称的问题。
const OTHER: &str = "ERR_TUNNEL_CERTIFICATE";

/// 逐条握手，汇总全部不符的结果。
#[derive(Default)]
struct Matrix(Vec<String>);

impl Matrix {
    async fn check(&mut self, case: &str, trust: &[&Identity], chain: &[&Identity], name: &str, expected: &str) {
        let tls = ServerTls::new(bundle(chain.iter().copied()).as_bytes(), chain[0].key.serialize_pem().as_bytes());
        let tls = tls.unwrap_or_else(|fault| panic!("{case}: {fault}"));
        let serve = async |listener| accept(&listener, &tls).await.ok().map(|(stream, _)| stream);
        self.connect(case, trust, name, serve, expected).await;
    }

    /// 服务端不核对自己的证书，也不核对私钥是否匹配。
    async fn present(&mut self, case: &str, trust: &[&Identity], leaf: &Identity, key: &KeyPair, expected: &str) {
        let tls = presenting(&[&TLS13], leaf.der.clone(), key);
        let serve = async |listener: TcpListener| {
            tls.accept(wataru_tls::Transport::from(listener.accept().await.unwrap().0)).await.ok().map(TlsStream::from)
        };
        self.connect(case, trust, "exit.test", serve, expected).await;
    }

    async fn connect(
        &mut self,
        case: &str,
        trust: &[&Identity],
        name: &str,
        serve: impl AsyncFnOnce(TcpListener) -> Option<TlsStream>,
        expected: &str,
    ) {
        let (listener, port) = listen().await;
        let trust = Trust::from_pem(bundle(trust.iter().copied()).as_bytes());
        let attempt = Attempt { name, trust, ..Attempt::to(port) };
        let server = async {
            let mut received = Vec::new();
            if let Some(mut stream) = serve(listener).await {
                let _ = stream.read_to_end(&mut received).await;
            }
            assert!(received.is_empty(), "核对完成前不得发送任何应用字节");
        };
        let (outcome, ()) = tokio::join!(attempt.outcome(), server);
        if outcome != expected {
            self.0.push(format!("{case}: 期望 {expected}，得到 {outcome}"));
        }
    }

    fn finish(self) {
        assert!(self.0.is_empty(), "{:#?}", self.0);
    }
}

fn days(count: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::days(count)
}

fn expired(mut params: CertificateParams) -> CertificateParams {
    (params.not_before, params.not_after) = (days(-20), days(-10));
    params
}

fn early(mut params: CertificateParams) -> CertificateParams {
    (params.not_before, params.not_after) = (days(10), days(20));
    params
}

fn with(mut params: CertificateParams, change: impl FnOnce(&mut CertificateParams)) -> CertificateParams {
    change(&mut params);
    params
}

fn copy(key: &KeyPair) -> KeyPair {
    KeyPair::from_pem(&key.serialize_pem()).unwrap()
}

/// 不写 AKID 的服务器证书，同名签发者只能靠先后次序区分。
fn anonymous() -> CertificateParams {
    with(server(), |params| params.use_authority_key_identifier_extension = false)
}

/// 带 CA 标记的服务器证书，不少人直接拿 CA 配置签发。
fn issuing() -> CertificateParams {
    with(server(), |params| params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained))
}

#[tokio::test]
async fn chains_must_end_at_a_trusted_root_within_its_validity() {
    let mut matrix = Matrix::default();
    let root = Identity::issue(None, authority("Root"));
    let other = Identity::issue(None, authority("Other"));
    let leaf = Identity::issue(Some(&root), server());
    matrix.check("域名身份", &[&root], &[&leaf], "exit.test", OK).await;
    matrix.check("IP 身份", &[&root], &[&leaf], "127.0.0.1", OK).await;
    matrix.check("CA 不可信", &[&other], &[&leaf], "exit.test", LEAF).await;
    matrix.check("CA 不可信且名称不符", &[&other], &[&leaf], "other.test", LEAF).await;
    matrix.check("只信任叶证书本身", &[&leaf], &[&leaf], "exit.test", LEAF).await;
    let tampered = Identity::issue(Some(&root), server()).rewrite(Some(&other), |_| {});
    matrix.check("签名不符", &[&root], &[&tampered], "exit.test", SIGNATURE).await;

    let late = Identity::issue(Some(&root), expired(server()));
    matrix.check("叶证书过期", &[&root], &[&late], "exit.test", EXPIRED).await;
    matrix.check("过期优先于不可信", &[&other], &[&late], "exit.test", EXPIRED).await;
    matrix.check("过期优先于名称不符", &[&root], &[&late], "other.test", EXPIRED).await;
    let soon = Identity::issue(Some(&root), early(server()));
    matrix.check("叶证书未生效", &[&root], &[&soon], "exit.test", EARLY).await;

    let old = Identity::issue(None, expired(authority("Root")));
    let old_leaf = Identity::issue(Some(&old), server());
    matrix.check("根证书过期", &[&old], &[&old_leaf], "exit.test", EXPIRED).await;
    let renewed = Identity::with_key(None, authority("Root"), copy(&old.key));
    matrix.check("续期后的根与旧根并存", &[&old, &renewed], &[&old_leaf], "exit.test", OK).await;
    matrix.check("只信任旧根，对端附带新根", &[&old], &[&old_leaf, &renewed], "exit.test", EXPIRED).await;
    let future = Identity::issue(None, early(authority("Root")));
    let future_leaf = Identity::issue(Some(&future), server());
    matrix.check("根证书未生效", &[&future], &[&future_leaf], "exit.test", EARLY).await;
    matrix.finish();
}

#[tokio::test]
async fn a_self_signed_server_certificate_is_trusted_only_as_the_exact_copy() {
    let mut matrix = Matrix::default();
    let unrelated = Identity::issue(None, authority("Root"));
    for (kind, params) in [
        ("无 basicConstraints", anonymous()),
        ("CA:FALSE", with(anonymous(), |params| params.is_ca = IsCa::ExplicitNoCa)),
        ("CA:TRUE", with(issuing(), |params| params.use_authority_key_identifier_extension = false)),
    ] {
        let own = Identity::issue(None, params.clone());
        let imitation = Identity::issue(None, params.clone());
        matrix.check(&format!("{kind}，已信任"), &[&own], &[&own], "exit.test", OK).await;
        matrix.check(&format!("{kind}，重复发送"), &[&own], &[&own, &own], "exit.test", OK).await;
        matrix.check(&format!("{kind}，名称不符"), &[&own], &[&own], "other.test", NAME).await;
        matrix.check(&format!("{kind}，未信任"), &[&unrelated], &[&own], "exit.test", SELF_SIGNED).await;
        matrix.check(&format!("{kind}，同名仿造"), &[&own], &[&imitation], "exit.test", SELF_SIGNED).await;
        let reissued = Identity::with_key(None, params.clone(), copy(&own.key));
        matrix.check(&format!("{kind}，同一密钥的另一张"), &[&own], &[&reissued], "exit.test", SELF_SIGNED).await;
        let late = Identity::issue(None, expired(params));
        matrix.check(&format!("{kind}，过期"), &[&late], &[&late], "exit.test", EXPIRED).await;
    }
    let signer = Identity::issue(
        None,
        with(issuing(), |params| {
            params.use_authority_key_identifier_extension = false;
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        }),
    );
    matrix.check("只能签发证书", &[&signer], &[&signer], "exit.test", PURPOSE).await;
    matrix.finish();
}

#[tokio::test]
async fn intermediates_come_from_the_peer_until_a_local_one_is_used() {
    let mut matrix = Matrix::default();
    let root = Identity::issue(None, authority("Root"));
    let other = Identity::issue(None, authority("Other"));
    let middle = Identity::issue(Some(&root), authority("Middle"));
    let lower = Identity::issue(Some(&middle), authority("Lower"));
    let leaf = Identity::issue(Some(&middle), server());
    let deep = Identity::issue(Some(&lower), server());
    matrix.check("一级中间证书", &[&root], &[&leaf, &middle], "exit.test", OK).await;
    matrix.check("二级中间证书", &[&root], &[&deep, &lower, &middle], "exit.test", OK).await;
    matrix.check("附带根证书", &[&root], &[&leaf, &middle, &root], "exit.test", OK).await;
    matrix.check("次序颠倒并夹杂无关证书", &[&root], &[&deep, &other, &middle, &lower], "exit.test", OK).await;
    matrix.check("本地补全中间证书", &[&root, &middle], &[&leaf], "exit.test", OK).await;
    matrix.check("缺中间证书", &[&root], &[&leaf], "exit.test", LEAF).await;
    matrix.check("只信任中间证书", &[&middle], &[&leaf], "exit.test", NO_ISSUER).await;
    matrix.check("只信任中间证书，对端给出全链", &[&middle], &[&leaf, &middle, &root], "exit.test", NO_ISSUER).await;
    matrix.check("本地给下级，对端给上级", &[&root, &lower], &[&deep, &middle], "exit.test", NO_ISSUER).await;
    matrix.check("根不可信", &[&other], &[&leaf, &middle], "exit.test", NO_ISSUER_LOCALLY).await;
    matrix.check("根不可信，对端附带根", &[&other], &[&leaf, &middle, &root], "exit.test", IN_CHAIN).await;

    let late = Identity::issue(Some(&root), expired(authority("Middle")));
    let renewed = Identity::with_key(Some(&root), authority("Middle"), copy(&late.key));
    let leaf = Identity::issue(Some(&late), server());
    matrix.check("中间证书过期", &[&root], &[&leaf, &late], "exit.test", EXPIRED).await;
    matrix.check("中间证书已续期", &[&root], &[&leaf, &late, &renewed], "exit.test", OK).await;

    // 互相签发的两张证书不能让建链绕圈。
    let first = Identity::issue(None, authority("First"));
    let second = Identity::issue(Some(&first), authority("Second"));
    let back = Identity::with_key(Some(&second), authority("First"), copy(&first.key));
    let leaf = Identity::issue(Some(&second), server());
    matrix.check("互相签发", &[&root], &[&leaf, &second, &back], "exit.test", NO_ISSUER_LOCALLY).await;

    let limited =
        |limit| with(authority("Root"), |params| params.is_ca = IsCa::Ca(BasicConstraints::Constrained(limit)));
    // 根证书换代时签给自己新密钥的证书不占层数。
    let root = Identity::issue(None, limited(0));
    let successor = Identity::issue(Some(&root), authority("Root"));
    let leaf = Identity::issue(Some(&successor), issuing());
    matrix.check("pathlen:0，自签发的中间证书", &[&root], &[&leaf, &successor], "exit.test", OK).await;

    for (limit, direct, below) in [(0, PATH, PATH), (1, OK, PATH)] {
        let root = Identity::issue(None, limited(limit));
        let middle = Identity::issue(Some(&root), authority("Middle"));
        let lower = Identity::issue(Some(&middle), authority("Lower"));
        let own = Identity::issue(Some(&root), server());
        let leaf = Identity::issue(Some(&middle), server());
        let deep = Identity::issue(Some(&lower), server());
        matrix.check(&format!("pathlen:{limit}，直接签发"), &[&root], &[&own], "exit.test", OK).await;
        matrix.check(&format!("pathlen:{limit}，一级中间"), &[&root], &[&leaf, &middle], "exit.test", direct).await;
        let chain = [&deep, &lower, &middle];
        matrix.check(&format!("pathlen:{limit}，二级中间"), &[&root], &chain, "exit.test", below).await;
    }
    matrix.finish();
}

#[tokio::test]
async fn issuers_sharing_a_name_are_told_apart_by_identifier_then_by_order() {
    let mut matrix = Matrix::default();
    // 重新生成出口身份后，新旧 CA 同名。
    let old = Identity::issue(None, authority("Wataru Exit CA"));
    let new = Identity::issue(None, authority("Wataru Exit CA"));
    let leaf = Identity::issue(Some(&new), server());
    matrix.check("仍使用旧 CA", &[&old], &[&leaf], "exit.test", LEAF).await;
    matrix.check("新旧 CA 并存", &[&old, &new], &[&leaf], "exit.test", OK).await;
    let leaf = Identity::issue(Some(&new), anonymous());
    matrix.check("没有标识，旧 CA 在前", &[&old, &new], &[&leaf], "exit.test", SIGNATURE).await;
    matrix.check("没有标识，新 CA 在前", &[&new, &old], &[&leaf], "exit.test", OK).await;
    let similar = Identity::issue(None, authority(" wataru  EXIT ca"));
    matrix.check("名称只差大小写和空白", &[&similar, &new], &[&leaf], "exit.test", SIGNATURE).await;
    let modern = Identity::with_key(None, authority("Wataru Exit CA"), KeyPair::generate_for(&PKCS_ED25519).unwrap());
    matrix.check("算法不同的同名 CA 在前", &[&modern, &new], &[&leaf], "exit.test", OK).await;
    // 同名的下级在前时，即使根证书能直接核对叶证书的签名，也不能绕开已经选定的路径。
    let subordinate = Identity::issue(Some(&new), authority("Wataru Exit CA"));
    matrix.check("同名下级在前", &[&subordinate, &new], &[&leaf], "exit.test", SIGNATURE).await;
    matrix.finish();
}

#[tokio::test]
async fn issuers_need_the_right_to_sign_server_certificates() {
    let mut matrix = Matrix::default();
    let ca = |change: fn(&mut CertificateParams)| with(authority("CA"), change);
    let unknown = extension(&[1, 2, 3, 4], true, &[5, 0]);
    let garbled = extension(&[2, 5, 29, 30], false, &[0x30, 4, 0x30, 2, 5, 0]);
    for (kind, params, as_root, as_middle) in [
        ("没有任何扩展", bare("CA"), PURPOSE, PURPOSE),
        ("CA:FALSE", ca(|params| (params.is_ca, params.key_usages) = (IsCa::ExplicitNoCa, vec![])), PURPOSE, PURPOSE),
        ("只有 keyCertSign", ca(|params| params.is_ca = IsCa::NoCa), OK, NOT_CA),
        ("没有 keyUsage", ca(|params| params.key_usages.clear()), OK, OK),
        ("不能签发证书", ca(|params| params.key_usages = vec![KeyUsagePurpose::CrlSign]), OTHER, OTHER),
        (
            "只用于客户端",
            ca(|params| params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth]),
            PURPOSE,
            PURPOSE,
        ),
        (
            "用途含服务器",
            ca(|params| {
                params.extended_key_usages =
                    vec![ExtendedKeyUsagePurpose::ClientAuth, ExtendedKeyUsagePurpose::ServerAuth];
            }),
            OK,
            OK,
        ),
        ("未知的关键扩展", with(authority("CA"), |params| params.custom_extensions = vec![unknown]), OTHER, OTHER),
        // OpenSSL 把读不懂的扩展报成找不到签发者。
        ("名称约束编码有误", with(authority("CA"), |params| params.custom_extensions = vec![garbled]), OTHER, OTHER),
    ] {
        let own = Identity::issue(None, params.clone());
        let leaf = Identity::issue(Some(&own), anonymous());
        matrix.check(&format!("根证书{kind}"), &[&own], &[&leaf], "exit.test", as_root).await;
        let root = Identity::issue(None, authority("Root"));
        let middle = Identity::issue(Some(&root), params);
        let leaf = Identity::issue(Some(&middle), anonymous());
        matrix.check(&format!("中间证书{kind}"), &[&root], &[&leaf, &middle], "exit.test", as_middle).await;
    }

    // 早期工具生成的根证书没有扩展，仍可作根，不能作中间证书。
    let v1 = Identity::issue(None, authority("V1")).v1(None);
    let leaf = Identity::issue(Some(&v1), anonymous());
    matrix.check("v1 根证书", &[&v1], &[&leaf], "exit.test", OK).await;
    let root = Identity::issue(None, authority("Root"));
    let middle = Identity::issue(Some(&root), authority("V1")).v1(Some(&root));
    let leaf = Identity::issue(Some(&middle), anonymous());
    matrix.check("v1 中间证书", &[&root], &[&leaf, &middle], "exit.test", PURPOSE).await;
    matrix.finish();
}

#[tokio::test]
async fn server_certificates_must_allow_tls() {
    let mut matrix = Matrix::default();
    let root = Identity::issue(None, authority("Root"));
    let other = Identity::issue(None, authority("Other"));
    let usage = |usages: &[KeyUsagePurpose]| with(server(), |params| params.key_usages = usages.to_vec());
    let purpose =
        |purposes: &[ExtendedKeyUsagePurpose]| with(server(), |params| params.extended_key_usages = purposes.to_vec());
    let extra = |oid: &[u64], critical, content: &[u8]| {
        with(server(), |params| params.custom_extensions = vec![extension(oid, critical, content)])
    };
    const NETSCAPE: &[u64] = &[2, 16, 840, 1, 113730, 1, 1];
    for (kind, params, expected) in [
        ("keyEncipherment", usage(&[KeyUsagePurpose::KeyEncipherment]), OK),
        ("keyAgreement", usage(&[KeyUsagePurpose::KeyAgreement]), OK),
        ("没有 keyUsage", usage(&[]), OK),
        ("只有 keyCertSign", usage(&[KeyUsagePurpose::KeyCertSign]), PURPOSE),
        ("只有 dataEncipherment", usage(&[KeyUsagePurpose::DataEncipherment]), PURPOSE),
        ("没有扩展用途", purpose(&[]), OK),
        ("服务器与客户端", purpose(&[ExtendedKeyUsagePurpose::ClientAuth, ExtendedKeyUsagePurpose::ServerAuth]), OK),
        ("只有客户端", purpose(&[ExtendedKeyUsagePurpose::ClientAuth]), PURPOSE),
        ("只有 anyExtendedKeyUsage", purpose(&[ExtendedKeyUsagePurpose::Any]), PURPOSE),
        ("Netscape 服务器", extra(NETSCAPE, false, &[3, 2, 6, 0x40]), OK),
        ("Netscape 客户端", extra(NETSCAPE, false, &[3, 2, 7, 0x80]), PURPOSE),
        ("未知的关键扩展", extra(&[1, 2, 3, 4], true, &[5, 0]), OTHER),
        ("未知的普通扩展", extra(&[1, 2, 3, 4], false, &[5, 0]), OK),
        (
            "代理证书",
            extra(&[1, 3, 6, 1, 5, 5, 7, 1, 14], false, &[0x30, 12, 0x30, 10, 6, 8, 0x2b, 6, 1, 5, 5, 7, 21, 1]),
            OTHER,
        ),
        // OpenSSL 把读不懂的扩展报成找不到签发者。
        ("CRL 分发点编码有误", extra(&[2, 5, 29, 31], false, &[0x30, 4, 0x30, 2, 5, 0]), OTHER),
        ("地址资源", extra(&[1, 3, 6, 1, 5, 5, 7, 1, 7], false, &[0x30, 8, 0x30, 6, 4, 2, 0, 1, 0x30, 0]), OTHER),
        (
            "自治系统资源",
            extra(&[1, 3, 6, 1, 5, 5, 7, 1, 8], false, &[0x30, 9, 0xa0, 7, 0x30, 5, 2, 3, 0, 0xfd, 0xe8]),
            OTHER,
        ),
        ("CA:TRUE", issuing(), OK),
        ("CA:TRUE 且过期", expired(issuing()), EXPIRED),
    ] {
        let leaf = Identity::issue(Some(&root), params);
        matrix.check(kind, &[&root], &[&leaf], "exit.test", expected).await;
    }
    let leaf = Identity::issue(Some(&root), issuing());
    matrix.check("CA:TRUE，名称不符", &[&root], &[&leaf], "other.test", NAME).await;
    matrix.check("CA:TRUE，CA 不可信", &[&other], &[&leaf], "exit.test", LEAF).await;
    let tampered = Identity::issue(Some(&root), issuing()).rewrite(Some(&other), |_| {});
    matrix.check("CA:TRUE，签名不符", &[&root], &[&tampered], "exit.test", SIGNATURE).await;
    // 以下两种 OpenSSL 分别报签名无效和找不到签发者。
    let relabeled = Identity::issue(Some(&root), issuing()).rewrite(Some(&root), |fields| {
        fields[2] = wrap(0x30, &[6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 3]);
    });
    matrix.check("CA:TRUE，写明的算法不是所用的算法", &[&root], &[&relabeled], "exit.test", OTHER).await;
    let repeated = with(issuing(), |params| {
        params.custom_extensions = vec![extension(&[2, 5, 29, 15], false, &[3, 2, 7, 0x80])];
    });
    let repeated = Identity::issue(Some(&root), repeated);
    matrix.check("CA:TRUE，密钥用途重复", &[&root], &[&repeated], "exit.test", OTHER).await;

    // 不带扩展文件签发的旧证书只有 CN。
    let old = Identity::issue(Some(&root), bare("exit.test")).v1(Some(&root));
    matrix.check("v1", &[&root], &[&old], "exit.test", OK).await;
    matrix.check("v1，名称不符", &[&root], &[&old], "other.test", NAME).await;
    matrix.check("v1，CA 不可信", &[&other], &[&old], "exit.test", LEAF).await;
    let tampered = Identity::issue(Some(&root), bare("exit.test")).v1(Some(&other));
    matrix.check("v1，签名不符", &[&root], &[&tampered], "exit.test", SIGNATURE).await;

    for algorithm in [&PKCS_ECDSA_P384_SHA384, &PKCS_ED25519] {
        let key = || KeyPair::generate_for(algorithm).unwrap();
        let root = Identity::with_key(None, authority("Root"), key());
        let leaf = Identity::with_key(Some(&root), server(), key());
        matrix.check(&format!("{algorithm:?}"), &[&root], &[&leaf], "exit.test", OK).await;
    }
    matrix.finish();
}

/// 证书是公开的，出示它不能证明身份。
#[tokio::test]
async fn a_server_must_hold_the_private_key() {
    let mut matrix = Matrix::default();
    let root = Identity::issue(None, authority("Root"));
    let own = with(anonymous(), |params| params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained));
    for (kind, trust, leaf) in [
        ("普通证书", Some(&root), Identity::issue(Some(&root), server())),
        ("CA:TRUE", Some(&root), Identity::issue(Some(&root), issuing())),
        ("v1", Some(&root), Identity::issue(Some(&root), bare("exit.test")).v1(Some(&root))),
        ("自签名", None, Identity::issue(None, own)),
    ] {
        let trust = trust.unwrap_or(&leaf);
        matrix.present(&format!("{kind}，私钥正确"), &[trust], &leaf, &leaf.key, OK).await;
        for algorithm in [&PKCS_ECDSA_P256_SHA256, &PKCS_ED25519] {
            let other = KeyPair::generate_for(algorithm).unwrap();
            matrix.present(&format!("{kind}，私钥不符 {algorithm:?}"), &[trust], &leaf, &other, OTHER).await;
        }
    }
    matrix.finish();
}

/// TLS 1.2 用证书的私钥为密钥交换签名，密钥用途必须写明允许。
#[tokio::test]
async fn website_certificates_must_allow_signing_the_key_exchange() {
    let root = Identity::issue(None, authority("Root"));
    let web = WebTls::new(&Trust::from_pem(root.pem().as_bytes()));
    for (usage, version, expected) in [
        (KeyUsagePurpose::DigitalSignature, &TLS12, OK),
        (KeyUsagePurpose::KeyAgreement, &TLS12, PURPOSE),
        (KeyUsagePurpose::KeyAgreement, &TLS13, OK),
    ] {
        let leaf = Identity::issue(Some(&root), with(server(), |params| params.key_usages = vec![usage]));
        let tls = presenting(&[version], leaf.der.clone(), &leaf.key);
        let (inner, outer) = tokio::io::duplex(4096);
        let (client, _) = tokio::join!(web.connect(inner, "exit.test"), tls.accept(outer));
        assert_eq!(client.as_ref().map_or_else(|fault| fault.code(), |_| OK), expected, "{usage:?} {version:?}");
    }
}

/// 有效签名不能弥补错误的编码：OpenSSL 读不出的证书在这里也不能用。
#[tokio::test]
async fn misencoded_certificates_are_refused_even_when_properly_signed() {
    type Damage = fn(&mut Vec<Vec<u8>>);
    let mut matrix = Matrix::default();
    fn subject(attribute: &[u8]) -> Vec<u8> {
        wrap(0x30, &wrap(0x31, &wrap(0x30, &[&[6, 3, 0x55, 4, 3], attribute].concat())))
    }
    fn extend(extensions: &[u8], extra: &[u8]) -> Vec<u8> {
        wrap(0xa3, &wrap(0x30, &[content(content(extensions)), extra].concat()))
    }
    const INTACT: &str = "完好";
    let damages: [(&str, Damage); 13] = [
        (INTACT, |_| {}),
        ("序列号有多余的前导零", |fields| fields[1] = vec![2, 2, 0, 1]),
        ("序列号是空的", |fields| fields[1] = vec![2, 0]),
        ("有效期有第三个时间", |fields| fields[4] = wrap(0x30, &[content(&fields[4]), &[5, 0]].concat())),
        ("主体名称的类型不是文本", |fields| fields[5] = subject(&[&[26, 9][..], b"exit.test"].concat())),
        ("主体名称不是有效的 UTF-8", |fields| fields[5] = subject(&[12, 1, 0xff])),
        ("主体属性多出一项", |fields| fields[5] = subject(&[&[12, 9][..], b"exit.test", &[5, 0]].concat())),
        ("主体名称后有多余内容", |fields| fields[5] = wrap(0x30, &[content(&fields[5]), &[5, 0]].concat())),
        ("扩展多出一项", |fields| fields[7] = extend(&fields[7], &[0x30, 9, 6, 3, 0x2a, 3, 4, 4, 0, 5, 0])),
        ("扩展的标识不规范", |fields| fields[7] = extend(&fields[7], &[0x30, 7, 6, 3, 0x2a, 0x80, 4, 4, 0])),
        ("扩展后有多余内容", |fields| fields[7] = wrap(0xa3, &[content(&fields[7]), &[5, 0]].concat())),
        ("主体唯一标识不是位串", |fields| fields.insert(7, vec![0x82, 1, 9])),
        ("末尾有多余字段", |fields| fields.push(vec![5, 0])),
    ];
    let root = Identity::issue(None, authority("Root"));
    for (case, damage) in damages {
        let refused = |code| if case == INTACT { OK } else { code };
        // webpki 只核对前一种叶证书，后一种和自签名证书由自己核对。
        for (kind, params) in [("普通证书", server()), ("CA:TRUE", issuing())] {
            let leaf = Identity::issue(Some(&root), params).rewrite(Some(&root), damage);
            matrix.present(&format!("{kind}：{case}"), &[&root], &leaf, &leaf.key, refused(OTHER)).await;
        }
        let own = Identity::issue(None, anonymous()).rewrite(None, damage);
        matrix.present(&format!("自签名：{case}"), &[&own], &own, &own.key, refused(OTHER)).await;
        let issuer = Identity::issue(None, authority("Issuer"));
        let leaf = Identity::issue(Some(&issuer), anonymous());
        let issuer = issuer.rewrite(None, damage);
        matrix.check(&format!("根证书：{case}"), &[&issuer], &[&leaf], "exit.test", refused(LEAF)).await;
    }
    matrix.finish();
}

#[tokio::test]
async fn only_names_in_the_certificate_are_accepted() {
    let mut matrix = Matrix::default();
    let root = Identity::issue(None, authority("Root"));
    let dns = |name: &str| SanType::DnsName(name.try_into().unwrap());
    let ip = |address: &str| SanType::IpAddress(address.parse().unwrap());
    let named =
        |common_name: &str, names: Vec<SanType>| with(bare(common_name), |params| params.subject_alt_names = names);
    for (kind, params, name, expected) in [
        ("域名不符", server(), "other.test", NAME),
        ("IP 不符", server(), "127.0.0.2", NAME),
        ("大小写与尾点", named("x", vec![dns("EXIT.test.")]), "exit.TEST.", OK),
        ("通配符", named("x", vec![dns("*.tunnel.test")]), "exit.tunnel.test", OK),
        ("部分通配符", named("x", vec![dns("e*.tunnel.test")]), "exit.tunnel.test", OK),
        ("通配符不跨级", named("x", vec![dns("*.tunnel.test")]), "a.exit.tunnel.test", NAME),
        ("顶级通配符", named("x", vec![dns("*.test")]), "exit.test", NAME),
        ("IPv6", named("x", vec![ip("2001:db8::1")]), "2001:db8:0::1", OK),
        ("映射地址不等于 IPv4", named("x", vec![ip("::ffff:127.0.0.1")]), "127.0.0.1", NAME),
        ("写成域名的 IP", named("x", vec![dns("127.0.0.1")]), "127.0.0.1", NAME),
        ("备用名不符时不看 CN", named("exit.test", vec![dns("other.test")]), "exit.test", NAME),
        ("没有备用名时看 CN", named("exit.test", vec![]), "exit.test", OK),
        ("CN 不符", named("other.test", vec![]), "exit.test", NAME),
        (
            "CN 写成双字节文本",
            with(bare(""), |params| {
                let name = DnValue::BmpString("exit.test".try_into().unwrap());
                params.distinguished_name.push(DnType::CommonName, name);
            }),
            "exit.test",
            OK,
        ),
        (
            "备用名是空的，不看 CN",
            with(bare("exit.test"), |params| {
                params.custom_extensions = vec![extension(&[2, 5, 29, 17], false, &[0x30, 0])];
            }),
            "exit.test",
            NAME,
        ),
        (
            "邮箱备用名不影响 CN",
            named("exit.test", vec![SanType::Rfc822Name("a@exit.test".try_into().unwrap())]),
            "exit.test",
            OK,
        ),
        ("只有 IP 备用名时看 CN", named("exit.test", vec![ip("127.0.0.1")]), "exit.test", OK),
        (
            "只有 URI 备用名时看 CN",
            named("exit.test", vec![SanType::URI("https://other.test/".try_into().unwrap())]),
            "exit.test",
            OK,
        ),
        ("CN 不能用于 IP", named("127.0.0.1", vec![]), "127.0.0.1", NAME),
        ("国际化域名", named("x", vec![dns("xn--fsqu00a.test")]), "例子.test", OK),
        (
            "没有任何名称",
            with(named("", vec![]), |params| _ = params.distinguished_name.remove(DnType::CommonName)),
            "exit.test",
            NAME,
        ),
    ] {
        let leaf = Identity::issue(Some(&root), params);
        matrix.check(kind, &[&root], &[&leaf], name, expected).await;
    }
    matrix.finish();
}

#[tokio::test]
async fn name_constraints_are_enforced_or_the_chain_is_refused() {
    let mut matrix = Matrix::default();
    let dns = |name: &str| GeneralSubtree::DnsName(name.into());
    let network = |address: [u8; 4]| GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix(address, 8));
    let permit = |tree| NameConstraints { permitted_subtrees: vec![tree], excluded_subtrees: vec![] };
    let exclude = |tree| NameConstraints { permitted_subtrees: vec![], excluded_subtrees: vec![tree] };
    let by_name = || with(server(), |params| params.subject_alt_names.truncate(1));
    let by_address = || with(server(), |params| _ = params.subject_alt_names.remove(0));
    for (kind, constraints, params, name, expected) in [
        ("允许的域名", permit(dns("test")), by_name(), "exit.test", OK),
        ("未允许的域名", permit(dns("tunnel.test")), by_name(), "exit.test", OTHER),
        ("排除的域名", exclude(dns("exit.test")), by_name(), "exit.test", OTHER),
        ("允许的地址", permit(network([127, 0, 0, 0])), by_address(), "127.0.0.1", OK),
        ("未允许的地址", permit(network([10, 0, 0, 0])), by_address(), "127.0.0.1", OTHER),
        ("未允许的 CN", permit(dns("tunnel.test")), bare("exit.test"), "exit.test", OTHER),
        ("地址身份，CN 未允许", permit(dns("tunnel.test")), by_address(), "127.0.0.1", OTHER),
        // OpenSSL 会接受以下两种。这里不能完整执行约束，宁可拒绝。
        ("CA:TRUE 的叶证书", permit(dns("test")), issuing(), "exit.test", OTHER),
        ("邮箱约束", permit(GeneralSubtree::Rfc822Name("test".into())), by_name(), "exit.test", OTHER),
    ] {
        let constrained = with(authority("CA"), |params| params.name_constraints = Some(constraints));
        let own = Identity::issue(None, constrained.clone());
        let leaf = Identity::issue(Some(&own), params.clone());
        matrix.check(&format!("根证书约束：{kind}"), &[&own], &[&leaf], name, expected).await;
        let root = Identity::issue(None, authority("Root"));
        let middle = Identity::issue(Some(&root), constrained);
        let leaf = Identity::issue(Some(&middle), params);
        matrix.check(&format!("中间证书约束：{kind}"), &[&root], &[&leaf, &middle], name, expected).await;
    }
    matrix.finish();
}

#[tokio::test]
async fn refusals_name_the_problem_and_never_look_like_a_line_failure() {
    let root = Identity::issue(None, authority("Root"));
    let leaf = Identity::issue(Some(&root), server());
    let tls = ServerTls::new(leaf.pem().as_bytes(), leaf.key.serialize_pem().as_bytes()).unwrap();
    let (listener, port) = listen().await;
    tokio::spawn(async move {
        loop {
            let _ = accept(&listener, &tls).await;
        }
    });
    let trust = Trust::from_pem(root.pem().as_bytes());
    let fault = Attempt { name: "other.test", trust, ..Attempt::to(port) }.dial().await.unwrap_err();
    assert_eq!(fault.to_string(), "证书不包含身份 other.test，证书中的名称: DNS:exit.test, IP:127.0.0.1");
    assert_eq!(fault.stage, None);
    // 公共根证书不包含私有 CA，私有信任也绝不回退到公共根证书。
    let public = Attempt { name: "exit.test", trust: Trust::bundled(), ..Attempt::to(port) };
    assert_eq!(public.outcome().await, LEAF);
    let empty = Attempt { name: "exit.test", trust: Trust::from_pem(b""), ..Attempt::to(port) };
    assert_eq!(empty.outcome().await, LEAF);
}
