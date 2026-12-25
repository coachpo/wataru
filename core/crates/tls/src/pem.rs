//! PEM 文件的读取。
//!
//! 常见的 PEM 库会跳过不认识或残缺的段。用来读信任文件，就会悄悄少信任几张证书，或把损坏当成成功。
//! 这里沿用 OpenSSL 的读法：接受 BOM、CRLF、正文缩进和旧式标签，遇到第一处损坏即停止。

use crate::certificate::Certificate;
use base64::{
    Engine,
    alphabet::STANDARD,
    engine::{GeneralPurpose, GeneralPurposeConfig},
};
use rustls::pki_types::CertificateDer;
use twinferry_base::{Fault, Result};

/// OpenSSL 不核对最后一个字符中多余的比特，这样写出的证书能用。
const BASE64: GeneralPurpose =
    GeneralPurpose::new(&STANDARD, GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true));
const BOM: &[u8] = b"\xef\xbb\xbf";
const CERTIFICATE: [&[u8]; 3] = [b"CERTIFICATE", b"X509 CERTIFICATE", b"TRUSTED CERTIFICATE"];
const COLUMNS: usize = 64;

/// 一个完整的 PEM 段。
pub struct Block<'a> {
    pub label: &'a [u8],
    /// 正文之前的 `Proc-Type` 等头部，只有旧式加密私钥会用到。
    pub headers: Vec<u8>,
    pub der: Vec<u8>,
}

/// 段残缺或无法解码，后续内容也不再可信。
#[derive(Debug)]
pub struct Broken;

/// 依次读出各段。得到 [`Broken`] 之后不应继续。
pub struct Blocks<'a>(pub &'a [u8]);

impl<'a> Blocks<'a> {
    /// 下一行，不含行尾空白。
    fn line(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            return None;
        }
        let end = self.0.iter().position(|byte| *byte == b'\n').map_or(self.0.len(), |index| index + 1);
        let (line, rest) = self.0.split_at(end);
        self.0 = rest;
        Some(&line[..line.iter().rposition(|byte| *byte > b' ').map_or(0, |index| index + 1)])
    }

    fn body(&mut self, label: &'a [u8]) -> Result<Block<'a>, Broken> {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let (mut blank, mut last) = (false, false);
        loop {
            let line = self.line().ok_or(Broken)?;
            if let Some(end) = line.strip_prefix(b"-----END ") {
                if end.strip_suffix(b"-----") != Some(label) {
                    return Err(Broken);
                }
                break;
            }
            if !blank && !line.is_empty() {
                before.extend_from_slice(line);
                continue;
            }
            // 空行分开头部与正文，只能有一个；其后的正文必须是标准的 64 列排版。
            if blank && (line.is_empty() || last || line.len() > COLUMNS) {
                return Err(Broken);
            }
            last = blank && line.len() < COLUMNS;
            blank = true;
            after.extend_from_slice(line);
        }
        let (headers, mut text) = if blank { (before, after) } else { (Vec::new(), before) };
        text.retain(|byte| !matches!(byte, b' ' | b'\t' | b'\r'));
        let der = BASE64.decode(text).ok().filter(|der| !der.is_empty()).ok_or(Broken)?;
        Ok(Block { label, headers, der })
    }
}

impl<'a> Iterator for Blocks<'a> {
    type Item = Result<Block<'a>, Broken>;

    fn next(&mut self) -> Option<Self::Item> {
        // 直接拼接的证书束，每个文件开头都可能带 BOM。
        self.0 = self.0.strip_prefix(BOM).unwrap_or(self.0);
        loop {
            let begin = self.line()?.strip_prefix(b"-----BEGIN ");
            if let Some(label) = begin.and_then(|rest| rest.strip_suffix(b"-----")) {
                return Some(self.body(label));
            }
        }
    }
}

/// 依次读出证书，跳过完好的其他段。
pub fn certificates(pem: &[u8]) -> impl Iterator<Item = Result<Certificate, Broken>> {
    Blocks(pem).filter_map(|block| match block {
        Ok(block) if !CERTIFICATE.contains(&block.label) => None,
        Ok(block) if block.headers.is_empty() => {
            Some(Certificate::parse(CertificateDer::from(block.der)).ok_or(Broken))
        }
        _ => Some(Err(Broken)),
    })
}

/// 桌面预检：文件中的每一张证书都必须完好。前一张足以建立连接，也不能掩盖后面的损坏。
pub fn check_pem(pem: &[u8]) -> Result<()> {
    let invalid = || Fault::new("ERR_CONFIG", "请选择 PEM 格式的信任证书。").with_field("caFile");
    let (mut start, mut end, mut open) = (0, 0, false);
    for line in pem.split_inclusive(|byte| *byte == b'\n') {
        end += line.len();
        // 单独的回车也另起一行。
        let Some(begin) = line.split(|byte| *byte == b'\r').find_map(boundary) else { continue };
        if begin == open {
            return Err(invalid());
        }
        open = begin;
        if !open {
            // 从上一张证书结束处读起：前缀、缩进和行尾也要按实际读取的方式检查。
            if !matches!(certificates(&pem[start..end]).next(), Some(Ok(_))) {
                return Err(invalid());
            }
            start = end;
        }
    }
    if start == 0 || open { Err(invalid()) } else { Ok(()) }
}

/// 写明证书起止的行，`true` 为开始。缩进或结尾有多余文本的标记读取时不起作用，同样要找出来。
fn boundary(line: &[u8]) -> Option<bool> {
    let line = line.strip_prefix(BOM).unwrap_or(line);
    let line = &line[line.iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count()..];
    [(b"-----BEGIN ".as_slice(), true), (b"-----END ", false)].into_iter().find_map(|(mark, begin)| {
        let label = line.strip_prefix(mark)?;
        let closed = |name: &[u8]| label.strip_prefix(name).is_some_and(|rest| rest.starts_with(b"-----"));
        CERTIFICATE.into_iter().any(closed).then_some(begin)
    })
}
