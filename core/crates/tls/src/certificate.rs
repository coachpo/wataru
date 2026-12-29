//! 校验服务器证书链时用到的证书内容。
//!
//! 用户的私有 CA 和证书多半由 openssl 命令生成，判断标准因此与 OpenSSL 的服务器用途校验一致。
//! 读不懂的扩展按不支持处理，不能当作没有这个扩展。

use crate::{
    der::{
        BIT_STRING, BOOLEAN, Element, INTEGER, OCTET_STRING, OID, SEQUENCE, SET, array, bits, boolean, elements, exact,
        fields, integer, oid, only,
    },
    trust::UNTRUSTED,
};
use rustls::{
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, SubjectPublicKeyInfoDer},
};
use std::collections::HashSet;
use time::{Date, Month};
use webpki::RawPublicKeyEntity;

const NULL: u8 = 5;
const UTF8_STRING: u8 = 12;
const NUMERIC_STRING: u8 = 18;
const PRINTABLE_STRING: u8 = 19;
const T61_STRING: u8 = 20;
const IA5_STRING: u8 = 22;
const UTC_TIME: u8 = 23;
const GENERALIZED_TIME: u8 = 24;
const UNIVERSAL_STRING: u8 = 28;
const BMP_STRING: u8 = 30;

const COMMON_NAME: &[u8] = &[0x55, 4, 3];
const SERVER_AUTH: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 1];

/// 公钥类型。
const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 1];
const RSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 10];
const EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1];

const SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1d, 14];
const KEY_USAGE: &[u8] = &[0x55, 0x1d, 15];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 17];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 19];
const NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 30];
const CRL_DISTRIBUTION: &[u8] = &[0x55, 0x1d, 31];
const AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1d, 35];
const EXTENDED_KEY_USAGE: &[u8] = &[0x55, 0x1d, 37];
const NETSCAPE_TYPE: &[u8] = &[0x60, 0x86, 0x48, 1, 0x86, 0xf8, 0x42, 1, 1];

/// 标为关键时仍可接受的扩展。
const SUPPORTED: [&[u8]; 12] = [
    KEY_USAGE,
    SUBJECT_ALT_NAME,
    BASIC_CONSTRAINTS,
    NAME_CONSTRAINTS,
    CRL_DISTRIBUTION,
    EXTENDED_KEY_USAGE,
    NETSCAPE_TYPE,
    &[0x55, 0x1d, 32],                // certificatePolicies
    &[0x55, 0x1d, 33],                // policyMappings
    &[0x55, 0x1d, 36],                // policyConstraints
    &[0x55, 0x1d, 54],                // inhibitAnyPolicy
    &[0x2b, 6, 1, 5, 5, 7, 48, 1, 5], // OCSP noCheck
];
/// 没有标为关键也不能忽略的扩展。它们另有整条链的核对规则，服务器证书用不到。
const REFUSED: [&[u8]; 3] = [
    &[0x2b, 6, 1, 5, 5, 7, 1, 7],  // RFC 3779 地址资源
    &[0x2b, 6, 1, 5, 5, 7, 1, 8],  // RFC 3779 自治系统资源
    &[0x2b, 6, 1, 5, 5, 7, 1, 14], // 代理证书
];

/// GeneralName 中各种类的标签。
const OTHER_NAME: u8 = 0xa0;
const EMAIL: u8 = 0x81;
const DNS_NAME: u8 = 0x82;
const DIRECTORY_NAME: u8 = 0xa4;
const URI: u8 = 0x86;
const ADDRESS: u8 = 0x87;
const REGISTERED_ID: u8 = 0x88;

/// 密钥用途。
const DIGITAL_SIGNATURE: u8 = 0x80;
const KEY_ENCIPHERMENT: u8 = 0x20;
const KEY_AGREEMENT: u8 = 0x08;
const KEY_CERT_SIGN: u8 = 0x04;
/// Netscape 证书类型。
const NETSCAPE_SERVER: u8 = 0x40;
const NETSCAPE_CA: u8 = 0x04;

/// 名称中的一项属性：类型、内容的类别与规范化后的内容。
type Attribute = (Vec<u8>, u8, Vec<u8>);
type Name = Vec<Vec<Attribute>>;

pub struct Certificate {
    pub der: CertificateDer<'static>,
    pub spki: SubjectPublicKeyInfoDer<'static>,
    /// 签发者名称的 DER 内容，不含外层标签。
    pub issuer_der: Vec<u8>,
    subject: Name,
    issuer: Name,
    serial: Vec<u8>,
    key_id: Option<Vec<u8>>,
    authority: Authority,
    signature_algorithm: Vec<u8>,
    key_algorithm: Vec<u8>,
    /// 起止时间。写法不规范时为空，证书仍可读出，但核对有效期总是失败。
    validity: Option<(i64, i64)>,
    version: u8,
    basic: Option<Basic>,
    usage: Option<u8>,
    netscape: Option<u8>,
    /// 扩展用途允许 TLS 服务器。
    server_auth: bool,
    /// 带有不能忽略、读不懂或重复的扩展，或者前后写明的签名算法不同。它出现在链中，整条链都不可信。
    pub unsupported: bool,
    /// 对下级证书名称的约束。
    pub constraints: Option<Constraints>,
    /// RSA 公钥不足 2048 位。
    pub weak: bool,

    /// 有备用名扩展，但它是空的。此时没有可接受的域名，也不能改看 CN。
    pub nameless: bool,
    pub dns: Vec<String>,
    pub ip: Vec<Vec<u8>>,
    pub common_names: Vec<String>,
}

struct Basic {
    ca: bool,
    path_len: Option<u8>,
}

/// 签发资格，从低到高。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Issuing {
    Denied,
    /// 没有 basicConstraints，只能从密钥用途或版本推断。只有根证书可以这样。
    Implied,
    Declared,
}

/// 名称约束涉及的种类。只记录 webpki 不能完整执行的两种。
#[derive(Clone, Copy)]
pub struct Constraints {
    pub dns: bool,
    pub email: bool,
}

/// 证书声明的签发者标识，用来区分同名的不同 CA。
#[derive(Default)]
struct Authority {
    key_id: Option<Vec<u8>>,
    serial: Option<Vec<u8>>,
    /// 签发者自己的签发者。
    issuer: Option<Name>,
}

impl Certificate {
    /// 结构或编码有误时返回 `None`。时间和扩展的内容有误时仍可读出，由核对证书链的一方拒绝。
    pub fn parse(der: CertificateDer<'static>) -> Option<Self> {
        let [signed, algorithm, signature] = exact(only(&der, SEQUENCE)?, [SEQUENCE, SEQUENCE, BIT_STRING])?;
        bits(signature.value)?;
        const FIELDS: [u8; 10] = [0xa0, INTEGER, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE, 0x81, 0x82, 0xa3];
        let [version, serial, inner, issuer, validity, subject, key, issuer_id, subject_id, extensions] =
            fields(signed.value, FIELDS)?;
        let (inner, key) = (inner?, key?);
        for id in [issuer_id, subject_id].into_iter().flatten() {
            bits(id.value)?;
        }
        let signature_algorithm = algorithm_id(inner.value)?;
        algorithm_id(algorithm.value)?;
        let [key_algorithm, key_bits] = exact(key.value, [SEQUENCE, BIT_STRING])?;
        let key_algorithm = algorithm_id(key_algorithm.value)?;
        let key_bits = bits(key_bits.value)?;
        let [from, until] = array(validity?.value)?;
        // 太短的时间 OpenSSL 读不出，算编码有误。
        let long_enough =
            |time: &Element<'_>| matches!((time.tag, time.value.len()), (UTC_TIME, 13..) | (GENERALIZED_TIME, 15..));
        if !long_enough(&from) || !long_enough(&until) {
            return None;
        }
        let subject = subject?.value;
        let mut this = Self {
            spki: SubjectPublicKeyInfoDer::from(key.raw).into_owned(),
            issuer_der: issuer?.value.to_vec(),
            subject: distinguished_name(subject)?,
            issuer: distinguished_name(issuer?.value)?,
            serial: integer(serial?.value)?.to_vec(),
            key_id: None,
            authority: Authority::default(),
            signature_algorithm: signature_algorithm.to_vec(),
            key_algorithm: key_algorithm.to_vec(),
            validity: instant(&from).zip(instant(&until)),
            version: optional(version, |version| small(only(version, INTEGER)?))?.unwrap_or(0),
            basic: None,
            usage: None,
            netscape: None,
            server_auth: true,
            unsupported: inner.raw != algorithm.raw,
            constraints: None,
            weak: key_algorithm == RSA && modulus_bits(key_bits).is_none_or(|bits| bits < 2048),
            nameless: false,
            dns: Vec::new(),
            ip: Vec::new(),
            common_names: common_names(subject)?,
            der: der.clone(),
        };
        let mut seen = HashSet::new();
        for extension in optional(extensions, |list| elements(only(list, SEQUENCE)?))?.unwrap_or_default() {
            let [id, critical, value] = fields(extension.value, [OID, BOOLEAN, OCTET_STRING])?;
            let id = oid(id?.value).filter(|_| extension.tag == SEQUENCE)?;
            let critical = optional(critical, boolean)?.unwrap_or(false);
            this.unsupported |= REFUSED.contains(&id)
                || critical && !SUPPORTED.contains(&id)
                || this.examine(id, value?.value).is_none()
                || !seen.insert(id);
        }
        Some(this)
    }

    /// 记下影响判断的扩展，内容有误时返回 `None`。
    fn examine(&mut self, id: &[u8], value: &[u8]) -> Option<()> {
        match id {
            BASIC_CONSTRAINTS => {
                let [ca, path_len] = fields(only(value, SEQUENCE)?, [BOOLEAN, INTEGER])?;
                let ca = optional(ca, boolean)?.unwrap_or(false);
                self.basic = Some(Basic { ca, path_len: optional(path_len, small)? });
            }
            KEY_USAGE => {
                let usage = bits(only(value, BIT_STRING)?)?;
                // 写明用途却一种也没有，同样是有误。
                self.usage = Some(*usage.first().filter(|_| usage.iter().any(|byte| *byte != 0))?);
            }
            NETSCAPE_TYPE => self.netscape = Some(bits(only(value, BIT_STRING)?)?.first().copied().unwrap_or_default()),
            EXTENDED_KEY_USAGE => {
                self.server_auth = false;
                for purpose in elements(only(value, SEQUENCE)?)? {
                    self.server_auth |= oid(purpose.value).filter(|_| purpose.tag == OID)? == SERVER_AUTH;
                }
            }
            SUBJECT_KEY_ID => self.key_id = Some(only(value, OCTET_STRING)?.to_vec()),
            AUTHORITY_KEY_ID => self.authority = Authority::parse(only(value, SEQUENCE)?)?,
            NAME_CONSTRAINTS => self.constraints = Some(Constraints::parse(only(value, SEQUENCE)?)?),
            CRL_DISTRIBUTION => {
                for point in elements(only(value, SEQUENCE)?)? {
                    distribution_point(point.value).filter(|()| point.tag == SEQUENCE)?;
                }
            }
            SUBJECT_ALT_NAME => {
                let names = general_names(only(value, SEQUENCE)?)?;
                self.nameless = names.is_empty();
                for name in names {
                    match name.tag {
                        DNS_NAME => self.dns.push(String::from_utf8_lossy(name.value).into_owned()),
                        ADDRESS => self.ip.push(name.value.to_vec()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Some(())
    }

    /// 名称、标识和算法都吻合，`issuer` 可能是签发者。不核对签名。
    pub fn issued_by(&self, issuer: &Self) -> bool {
        self.issuer == issuer.subject
            && self.authority.matches(issuer)
            && can_sign(&issuer.key_algorithm, &self.signature_algorithm)
    }

    /// 主体与签发者同名。
    pub fn self_issued(&self) -> bool {
        self.subject == self.issuer
    }

    pub fn self_signed(&self) -> bool {
        self.issued_by(self)
    }

    /// 核对签名。算法不受支持时返回 `None`。
    pub fn signed_with(
        &self,
        key: &SubjectPublicKeyInfoDer<'_>,
        algorithms: &WebPkiSupportedAlgorithms,
    ) -> Option<bool> {
        let key = RawPublicKeyEntity::try_from(key).ok()?;
        let [signed, algorithm, signature] = exact(only(&self.der, SEQUENCE)?, [SEQUENCE, SEQUENCE, BIT_STRING])?;
        let signature = signature.value.strip_prefix(&[0])?;
        let candidates = algorithms.all.iter().filter(|known| known.signature_alg_id().as_ref() == algorithm.value);
        candidates.map(|known| key.verify_signature(*known, signed.raw, signature)).find_map(|result| match result {
            Err(webpki::Error::UnsupportedSignatureAlgorithmForPublicKeyContext(_)) => None,
            result => Some(result.is_ok()),
        })
    }

    /// 不在有效期内的错误码。到期的那一秒已经失效。
    pub fn lapse(&self, now: i64) -> Option<&'static str> {
        match self.validity {
            None => Some(UNTRUSTED),
            Some((_, until)) if now >= until => Some("CERT_HAS_EXPIRED"),
            Some((from, _)) if now < from => Some("CERT_NOT_YET_VALID"),
            Some(_) => None,
        }
    }

    pub fn not_after(&self) -> Option<i64> {
        self.validity.map(|(_, until)| until)
    }

    pub fn issuing(&self) -> Issuing {
        match &self.basic {
            _ if !self.signs() => Issuing::Denied,
            Some(basic) if basic.ca => Issuing::Declared,
            Some(_) => Issuing::Denied,
            None if self.usage.is_some() || self.netscape.is_some_and(|kinds| kinds & NETSCAPE_CA != 0) => {
                Issuing::Implied
            }
            None if self.version == 0 && self.self_signed() => Issuing::Implied,
            None => Issuing::Denied,
        }
    }

    /// 密钥用途允许签发证书。
    pub fn signs(&self) -> bool {
        self.usage.is_none_or(|usage| usage & KEY_CERT_SIGN != 0)
    }

    /// 用途允许出现在服务器证书链中：作为签发者，或直接作为服务器证书。
    pub fn serves(&self, as_issuer: bool) -> bool {
        self.server_auth
            && if as_issuer {
                self.issuing() != Issuing::Denied
            } else {
                self.netscape.is_none_or(|kinds| kinds & NETSCAPE_SERVER != 0)
                    && self
                        .usage
                        .is_none_or(|usage| usage & (DIGITAL_SIGNATURE | KEY_ENCIPHERMENT | KEY_AGREEMENT) != 0)
            }
    }

    /// 密钥用途允许为 TLS 1.2 的密钥交换签名。OpenSSL 对 RSA 证书没有这项要求。
    pub fn signs_key_exchange(&self) -> bool {
        self.key_algorithm == RSA || self.usage.is_none_or(|usage| usage & DIGITAL_SIGNATURE != 0)
    }

    /// 下级签发者的数量上限。
    pub fn path_len(&self) -> Option<u32> {
        self.basic.as_ref().and_then(|basic| basic.path_len).map(u32::from)
    }

    /// webpki 能把它当作服务器证书处理：必须是 v3，并且没有 CA 标记。
    pub fn plain_leaf(&self) -> bool {
        self.version == 2 && self.basic.as_ref().is_none_or(|basic| !basic.ca)
    }
}

impl Authority {
    fn parse(value: &[u8]) -> Option<Self> {
        let [key_id, issuer, serial] = fields(value, [0x80, 0xa1, 0x82])?;
        let issuers = optional(issuer, general_names)?.unwrap_or_default();
        let issuer = issuers.into_iter().find(|name| name.tag == DIRECTORY_NAME);
        Some(Self {
            key_id: key_id.map(|id| id.value.to_vec()),
            serial: optional(serial, integer)?.map(<[u8]>::to_vec),
            issuer: optional(issuer, |value| distinguished_name(only(value, SEQUENCE)?))?,
        })
    }

    /// 双方都写明的项必须相同。
    fn matches(&self, issuer: &Certificate) -> bool {
        self.key_id.as_ref().zip(issuer.key_id.as_ref()).is_none_or(|(expected, actual)| expected == actual)
            && self.serial.as_ref().is_none_or(|serial| *serial == issuer.serial)
            && self.issuer.as_ref().is_none_or(|name| *name == issuer.issuer)
    }
}

impl Constraints {
    fn parse(value: &[u8]) -> Option<Self> {
        let mut this = Self { dns: false, email: false };
        for trees in fields(value, [0xa0, 0xa1])?.into_iter().flatten() {
            for tree in elements(trees.value)? {
                // 只能有名称。数量限制没有定义用途，webpki 也不接受。
                let [base] = general_names(tree.value)?.try_into().ok().filter(|_| tree.tag == SEQUENCE)?;
                this.dns |= base.tag == DNS_NAME;
                this.email |= base.tag == EMAIL;
            }
        }
        Some(this)
    }
}

/// 读出可以省略的字段。省略时为 `Some(None)`，内容有误时为 `None`。
fn optional<'a, T>(field: Option<Element<'a>>, read: impl Fn(&'a [u8]) -> Option<T>) -> Option<Option<T>> {
    field.map_or(Some(None), |field| read(field.value).map(Some))
}

/// 名称的比较形式。文本不区分大小写、多余空白和编码方式，同一 RDN 中的属性不计次序。
fn distinguished_name(value: &[u8]) -> Option<Name> {
    let sets = elements(value)?.into_iter();
    sets.map(|set| relative_name(set.value).filter(|_| set.tag == SET)).collect()
}

fn relative_name(set: &[u8]) -> Option<Vec<Attribute>> {
    let mut found = Vec::new();
    for attribute in elements(set)? {
        let [kind, content] = array(attribute.value)?;
        let kind = oid(kind.value).filter(|_| (attribute.tag, kind.tag) == (SEQUENCE, OID))?;
        let (class, content) = match content.tag {
            // OpenSSL 对这两种类型逐字节比较。
            NUMERIC_STRING => (content.tag, content.value.to_vec()),
            BIT_STRING => (content.tag, bits(content.value).map(|_| content.value.to_vec())?),
            _ => {
                let text = text(&content)?;
                let words = text.split([' ', '\t', '\n', '\x0b', '\x0c', '\r']).filter(|word| !word.is_empty());
                (0, words.collect::<Vec<_>>().join(" ").to_ascii_lowercase().into_bytes())
            }
        };
        found.push((kind.to_vec(), class, content));
    }
    found.sort();
    Some(found)
}

/// 主体中的各个 CN。`subject` 已经核对过。
fn common_names(subject: &[u8]) -> Option<Vec<String>> {
    let mut found = Vec::new();
    for set in elements(subject)? {
        for attribute in elements(set.value)? {
            let [kind, content] = array(attribute.value)?;
            found.extend(text(&content).filter(|_| kind.value == COMMON_NAME));
        }
    }
    Some(found)
}

fn text(content: &Element<'_>) -> Option<String> {
    match content.tag {
        UTF8_STRING => str::from_utf8(content.value).ok().map(str::to_owned),
        NUMERIC_STRING | PRINTABLE_STRING | T61_STRING | IA5_STRING => {
            Some(content.value.iter().map(|byte| char::from(*byte)).collect())
        }
        BMP_STRING => wide(content.value, 2),
        UNIVERSAL_STRING => wide(content.value, 4),
        _ => None,
    }
}

/// 每个字符占固定字节数的文本。
fn wide(value: &[u8], width: usize) -> Option<String> {
    let units = value.chunks(width);
    units
        .map(|unit| {
            let code = unit.iter().fold(0, |code, byte| code << 8 | u32::from(*byte));
            char::from_u32(code).filter(|_| unit.len() == width)
        })
        .collect()
}

/// 核对一组通用名称。X.400 地址和 EDI 名称没有用处，一律视为有误。
fn general_names(value: &[u8]) -> Option<Vec<Element<'_>>> {
    let names = elements(value)?;
    for name in &names {
        match name.tag {
            EMAIL | DNS_NAME | URI | ADDRESS => {}
            DIRECTORY_NAME => _ = distinguished_name(only(name.value, SEQUENCE)?)?,
            REGISTERED_ID => _ = oid(name.value)?,
            OTHER_NAME => {
                let [kind, content] = exact(name.value, [OID, 0xa0])?;
                oid(kind.value)?;
                let [content] = array(content.value)?;
                any(&content)?;
            }
            _ => return None,
        }
    }
    Some(names)
}

/// 核对 CRL 分发点。
fn distribution_point(value: &[u8]) -> Option<()> {
    let [location, reasons, issuer] = fields(value, [0xa0, 0x81, 0xa2])?;
    if let Some(location) = location {
        let [full, relative] = fields(location.value, [0xa0, 0xa1])?;
        optional(full, general_names)?;
        optional(relative, relative_name)?;
        if full.is_some() == relative.is_some() {
            return None;
        }
    }
    optional(reasons, bits)?;
    optional(issuer, general_names)?;
    Some(())
}

/// 算法标识中的对象标识，其后至多有一项参数。
fn algorithm_id(value: &[u8]) -> Option<&[u8]> {
    let parts = elements(value)?;
    let (id, parameters) = parts.split_first()?;
    if id.tag != OID || parameters.len() > 1 {
        return None;
    }
    parameters.iter().try_for_each(any)?;
    oid(id.value)
}

/// 核对类型不固定的内容，只认得证书中实际用到的几种。
fn any(element: &Element<'_>) -> Option<()> {
    match element.tag {
        OID => oid(element.value).map(drop),
        NULL => element.value.is_empty().then_some(()),
        SEQUENCE | OCTET_STRING | UTF8_STRING | PRINTABLE_STRING | IA5_STRING => Some(()),
        _ => None,
    }
}

/// 这种公钥能否用于这种签名。
fn can_sign(key: &[u8], signature: &[u8]) -> bool {
    match signature {
        RSA_PSS => key == RSA || key == RSA_PSS,
        // md2、md5、sha1、sha256、sha384、sha512、sha224 WithRSAEncryption
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 2 | 4 | 5 | 11..=14] => key == RSA,
        // ecdsa-with-SHA1，以及 SHA224 到 SHA512
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 1] | [0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 1..=4] => key == EC,
        // Ed25519 等算法两者相同。
        _ => key == signature,
    }
}

/// RSA 公钥的位数。
fn modulus_bits(key: &[u8]) -> Option<usize> {
    let [modulus, _] = exact(only(key, SEQUENCE)?, [INTEGER, INTEGER])?;
    match integer(modulus.value)? {
        [0, magnitude @ ..] => Some(magnitude.len() * 8),
        magnitude @ [first @ 0..=0x7f, ..] => Some(magnitude.len() * 8 - first.leading_zeros() as usize),
        _ => None,
    }
}

/// 一个字节以内的非负整数。
fn small(value: &[u8]) -> Option<u8> {
    match integer(value)? {
        [number @ 0..=0x7f] | [0, number] => Some(*number),
        _ => None,
    }
}

/// 有效期的一端，必须写到秒并以 Z 结尾。
fn instant(time: &Element<'_>) -> Option<i64> {
    let digits = time.value.strip_suffix(b"Z").filter(|digits| digits.iter().all(u8::is_ascii_digit))?;
    let pair = |at: usize| (digits[at] - b'0') * 10 + digits[at + 1] - b'0';
    let (year, rest) = match (time.tag, digits.len()) {
        (UTC_TIME, 12) if pair(0) < 50 => (2000 + i32::from(pair(0)), 2),
        (UTC_TIME, 12) => (1900 + i32::from(pair(0)), 2),
        (GENERALIZED_TIME, 14) => (100 * i32::from(pair(0)) + i32::from(pair(2)), 4),
        _ => return None,
    };
    let date = Date::from_calendar_date(year, Month::try_from(pair(rest)).ok()?, pair(rest + 2)).ok()?;
    Some(date.with_hms(pair(rest + 4), pair(rest + 6), pair(rest + 8)).ok()?.assume_utc().unix_timestamp())
}
