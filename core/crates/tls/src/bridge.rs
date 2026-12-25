//! 本机桥的服务器身份。

use aws_lc_rs::rand::fill;
use base64::{Engine, engine::general_purpose::STANDARD};
use rcgen::{CertificateParams, CustomExtension, DistinguishedName, DnType, KeyPair, SerialNumber};
use serde::{Deserialize, Serialize};
use std::fmt;
use time::{Duration, OffsetDateTime};

/// 本代监管者持有的回环身份。私钥只经父子通道交给入口，绝不随桥配置交给系统扩展。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeIdentity {
    /// PKCS#8 PEM。
    pub key: String,
    /// 自签名叶证书的 PEM。
    pub cert: String,
    /// 同一张证书 DER 的 base64。扩展只信任逐字节相同的叶证书。
    pub certificate: String,
    /// 扩展在提交任何目标之前出示的 32 字节令牌，base64。
    pub token: String,
}

impl BridgeIdentity {
    /// 生成新的密钥、证书和令牌。
    pub fn create() -> Self {
        let now = OffsetDateTime::now_utc();
        let mut params = CertificateParams::default();
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(365);
        // 首字节固定为 1，序列号总是正数且长度不变。
        params.serial_number = Some(SerialNumber::from_slice(&[&[1][..], &random::<16>()].concat()));
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "TwinFerry Loopback");
        // 系统的证书校验对编码很挑剔。扩展全部写成最短 DER，不用生成库自带的字段。
        params.custom_extensions = vec![
            extension(&[2, 5, 29, 19], true, &[0x30, 0]), // basicConstraints：不是 CA
            extension(&[2, 5, 29, 15], true, &[3, 2, 7, 0x80]), // keyUsage：digitalSignature
            extension(&[2, 5, 29, 37], false, &[0x30, 10, 6, 8, 0x2b, 6, 1, 5, 5, 7, 3, 1]), // extKeyUsage：serverAuth
            extension(&[2, 5, 29, 17], false, &[0x30, 6, 0x87, 4, 127, 0, 0, 1]), // subjectAltName：127.0.0.1
        ];
        let key = KeyPair::generate().expect("系统随机数可用");
        let leaf = params.self_signed(&key).expect("固定结构的证书总能签发");
        Self {
            key: key.serialize_pem(),
            cert: leaf.pem(),
            certificate: STANDARD.encode(leaf.der()),
            token: STANDARD.encode(random::<32>()),
        }
    }
}

fn extension(oid: &[u64], critical: bool, content: &[u8]) -> CustomExtension {
    let mut extension = CustomExtension::from_oid_content(oid, content.to_vec());
    extension.set_criticality(critical);
    extension
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    fill(&mut bytes).expect("系统随机数可用");
    bytes
}

impl fmt::Debug for BridgeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeIdentity").field("certificate", &self.certificate).finish_non_exhaustive()
    }
}
