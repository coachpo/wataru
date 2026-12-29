//! 规则库文件格式 `wataru.geo/1`。
//!
//! 每个分组是一段 gzip 文本的 Base64，切成定长字符串存放，可以单独解开。首行写明版本和组名，
//! 防止分组错位或混入另一版本；其后每行一条：GeoSite 是域名，GeoIP 是十六进制的 `起-止`，
//! 左闭右开，IPv6 的键加 2^128。

use crate::address::{Range, bits};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, bufread::MultiGzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, Ipv6Addr},
};
use wataru_base::{Fault, Result};

pub const FORMAT: &str = "wataru.geo/1";
const CHUNK: usize = 4096;

/// 地理分组。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    Cn,
    Foreign,
}

impl Region {
    /// 不区分大小写。
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Cn, Self::Foreign].into_iter().find(|region| text.eq_ignore_ascii_case(region.name()))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Foreign => "foreign",
        }
    }
}

/// 两个地理分组各一份。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regions<T> {
    pub cn: T,
    pub foreign: T,
}

impl<T> Regions<T> {
    /// 按固定次序逐组生成，前一组失败时不再处理后一组。
    pub fn build(mut make: impl FnMut(Region) -> Result<T>) -> Result<Self> {
        Ok(Self { cn: make(Region::Cn)?, foreign: make(Region::Foreign)? })
    }

    pub fn get(&self, region: Region) -> &T {
        match region {
            Region::Cn => &self.cn,
            Region::Foreign => &self.foreign,
        }
    }
}

/// `kind` 为 `geosite` 或 `geoip`。
fn header(version: &str, kind: &str, region: Region) -> String {
    format!("{version} {kind}:{}\n", region.name())
}

/// 打包一个分组。`body` 每行一条，末尾没有换行。
pub fn pack(version: &str, kind: &str, region: Region, body: &str) -> Vec<String> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    let text = header(version, kind, region) + body;
    let bytes = gzip.write_all(text.as_bytes()).and_then(|()| gzip.finish()).expect("写入内存不会失败");
    let encoded = STANDARD.encode(bytes);
    let chunks = encoded.as_bytes().chunks(CHUNK);
    chunks.map(|chunk| str::from_utf8(chunk).expect("Base64 只含 ASCII").to_owned()).collect()
}

/// 解开一个分组，把首行之后的正文交给 `read`。
pub fn unpack<T>(
    version: &str,
    kind: &str,
    region: Region,
    chunks: &[&str],
    read: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    let bytes = STANDARD.decode(chunks.concat()).map_err(|_| Fault::plain("规则库分组不是有效的 Base64"))?;
    let mut text = Vec::new();
    MultiGzDecoder::new(&*bytes).read_to_end(&mut text).map_err(|_| Fault::plain("规则库分组无法解压"))?;
    let text = String::from_utf8_lossy(&text);
    let body = text.strip_prefix(&header(version, kind, region)).filter(|body| !body.is_empty());
    read(body.ok_or_else(|| Fault::plain("规则库版本或分组不一致"))?)
}

/// 一个分组的条目数。首行不是条目，最后一条之后没有换行，因此换行数就是条目数。解开后不得超过 `limit` 字节。
pub fn count_lines(chunks: &[String], limit: u64) -> Result<usize> {
    let bytes = STANDARD.decode(chunks.concat()).map_err(|_| Fault::plain("规则库分组不是有效的 Base64"))?;
    let mut rows = MultiGzDecoder::new(&*bytes).take(limit + 1);
    let (mut count, mut size, mut buffer) = (0, 0, [0; 8192]);
    loop {
        let read = rows.read(&mut buffer).map_err(|_| Fault::plain("规则库分组无法解压"))?;
        size += read as u64;
        if size > limit {
            return Err(Fault::plain("规则库分组解开后过大"));
        }
        if read == 0 {
            return Ok(count);
        }
        count += buffer[..read].iter().filter(|byte| **byte == b'\n').count();
    }
}

/// 一个区间在 GeoIP 正文中的写法。
pub fn range_text(range: &Range) -> String {
    let (first, last) = (bits(range.first), bits(range.last));
    if range.first.is_ipv4() {
        return format!("{first:x}-{:x}", last + 1);
    }
    let (family, end) = last.checked_add(1).map_or((2, 0), |end| (1, end));
    format!("1{first:032x}-{family}{end:032x}")
}

/// 读取 GeoIP 正文。区间必须升序且互不重叠：查询用二分，投影按次序做集合运算。
pub fn read_ranges(text: &str) -> Result<Vec<Range>> {
    let mut ranges: Vec<Range> = Vec::new();
    for line in text.lines() {
        let (start, end) = line.split_once('-').ok_or_else(|| Fault::plain("GeoIP 地址范围缺少分隔符"))?;
        let range = read_range(start, end)
            .filter(|range| ranges.last().is_none_or(|previous| previous.last < range.first))
            .ok_or_else(|| Fault::plain("GeoIP 地址范围无效"))?;
        ranges.push(range);
    }
    Ok(ranges)
}

fn read_range(start: &str, end: &str) -> Option<Range> {
    let ((family, first), end) = (read_key(start)?, read_key(end)?);
    // 止端不含在内。IPv6 的止端可以是 2^129，减一后仍是族内最后一个地址。
    let (last_family, last) = match end {
        (high, 0) => (high.checked_sub(1)?, u128::MAX),
        (high, low) => (high, low - 1),
    };
    if family != last_family || last < first {
        return None;
    }
    let (first, last) = match family {
        0 => (Ipv4Addr::from_bits(first.try_into().ok()?).into(), Ipv4Addr::from_bits(last.try_into().ok()?).into()),
        1 => (Ipv6Addr::from_bits(first).into(), Ipv6Addr::from_bits(last).into()),
        _ => return None,
    };
    Some(Range { first, last })
}

/// 键超出 128 位的部分和低 128 位。
fn read_key(text: &str) -> Option<(u128, u128)> {
    let hex = |text: &str| {
        text.bytes().try_fold(0, |value, byte| Some(value << 4 | u128::from(char::from(byte).to_digit(16)?)))
    };
    match text.len() {
        1..=32 => Some((0, hex(text)?)),
        33 => text.split_at_checked(1).and_then(|(high, low)| Some((hex(high)?, hex(low)?))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::cidrs;

    #[test]
    fn every_gzip_member_contributes_to_the_group_and_its_limits() {
        let chunks = pack("v1", "geosite", Region::Foreign, "a.test");
        let mut bytes = STANDARD.decode(chunks.concat()).unwrap();
        let mut member = GzEncoder::new(Vec::new(), Compression::default());
        member.write_all(b"\nb.test").unwrap();
        bytes.extend(member.finish().unwrap());
        let read = |encoded: &str| unpack("v1", "geosite", Region::Foreign, &[encoded], |s| Ok(s.to_owned()));
        let encoded = STANDARD.encode(&bytes);
        assert_eq!(read(&encoded).unwrap(), "a.test\nb.test");
        let limit = u64::try_from(b"v1 geosite:foreign\na.test\nb.test".len()).unwrap();
        assert_eq!(count_lines(std::slice::from_ref(&encoded), limit).unwrap(), 2);
        assert!(count_lines(&[encoded], limit - 1).is_err());
        bytes.pop();
        let truncated = STANDARD.encode(&bytes);
        assert!(read(&truncated).is_err());
        assert!(count_lines(&[truncated], limit).is_err());
    }

    #[test]
    fn a_group_opens_only_under_its_own_version_and_name() {
        let body = (0..3000).map(|n| format!("{}.test", n * 7919 % 10007)).collect::<Vec<_>>().join("\n");
        let packed = pack("v1", "geosite", Region::Cn, &body);
        let (last, full) = packed.split_last().unwrap();
        assert!(!full.is_empty() && full.iter().all(|chunk| chunk.len() == CHUNK) && !last.is_empty());

        let open = |packed: &[String], version, kind, region| {
            let chunks: Vec<_> = packed.iter().map(String::as_str).collect();
            unpack(version, kind, region, &chunks, |body| Ok(body.to_owned())).map_err(|fault| fault.to_string())
        };
        assert_eq!(open(&packed, "v1", "geosite", Region::Cn).unwrap(), body);
        let mismatch = Err("规则库版本或分组不一致".to_owned());
        assert_eq!(open(&packed, "v2", "geosite", Region::Cn), mismatch);
        assert_eq!(open(&packed, "v1", "geoip", Region::Cn), mismatch);
        assert_eq!(open(&packed, "v1", "geosite", Region::Foreign), mismatch);
        assert_eq!(open(&pack("v1", "geoip", Region::Cn, ""), "v1", "geoip", Region::Cn), mismatch);
        assert_eq!(open(full, "v1", "geosite", Region::Cn).unwrap_err(), "规则库分组无法解压");
    }

    #[test]
    fn ranges_must_ascend_without_overlap_inside_one_family() {
        let v6 = |family: u8, low: &str| format!("{family}{low:0>32}");
        let (start, end, top) = (v6(1, "0"), v6(1, "10"), v6(1, &"f".repeat(32)));
        let text = format!("1000000-1000100\n1000100-1000200\nffffff00-100000000\n{start}-{end}\n{top}-{}", v6(2, "0"));
        let ranges = read_ranges(&text).unwrap();
        assert_eq!(ranges.iter().map(range_text).collect::<Vec<_>>().join("\n"), text);
        let last = "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/128";
        assert_eq!(cidrs(&ranges), ["1.0.0.0/24", "1.0.1.0/24", "255.255.255.0/24", "::/124", last]);

        let invalid = "GeoIP 地址范围无效";
        for (text, message) in [
            ("1000000".to_owned(), "GeoIP 地址范围缺少分隔符"),
            ("1-2\n\n3-4".to_owned(), "GeoIP 地址范围缺少分隔符"),
            ("2-2".to_owned(), invalid),
            ("2-1".to_owned(), invalid),
            ("1-3\n2-4".to_owned(), invalid),
            ("5-6\n1-2".to_owned(), invalid),
            ("-1".to_owned(), invalid),
            ("+1-+2".to_owned(), invalid),
            ("ffffffff-100000001".to_owned(), invalid),
            ("100000000-100000001".to_owned(), invalid),
            (format!("1-{end}"), invalid),
            (format!("{start}-{end}\n1-2"), invalid),
            (format!("{top}-{}", v6(2, "1")), invalid),
            (format!("{}-{}", v6(2, "0"), v6(2, "1")), invalid),
        ] {
            assert_eq!(read_ranges(&text).unwrap_err().to_string(), message, "{text}");
        }
    }
}
