//! 严格的 DER 读取。
//!
//! 通用的解析库会放过多余的字段、不规范的整数和对象标识，接受 OpenSSL 拒绝的证书。
//! 这里的函数都要求内容恰好读完、整数等基本类型写法规范，否则返回 `None`。

pub const BOOLEAN: u8 = 0x01;
pub const INTEGER: u8 = 0x02;
pub const BIT_STRING: u8 = 0x03;
pub const OCTET_STRING: u8 = 0x04;
pub const OID: u8 = 0x06;
pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;

#[derive(Clone, Copy)]
pub struct Element<'a> {
    pub tag: u8,
    pub value: &'a [u8],
    /// 包含标签和长度的完整编码。
    pub raw: &'a [u8],
}

/// 依次相连的全部元素。
pub fn elements(mut input: &[u8]) -> Option<Vec<Element<'_>>> {
    let mut found = Vec::new();
    while !input.is_empty() {
        let (&[tag, first], rest) = input.split_first_chunk()?;
        let (header, length) = match first {
            0..=0x7f => (2, usize::from(first)),
            0x81 => (3, usize::from(*rest.first()?)),
            0x82 => (4, usize::from(u16::from_be_bytes(*rest.first_chunk()?))),
            // 证书不会超过 64 KiB。
            _ => return None,
        };
        let (raw, rest) = input.split_at_checked(header + length)?;
        found.push(Element { tag, value: &raw[header..], raw });
        input = rest;
    }
    Some(found)
}

/// 恰好这么多个元素，标签不限。
pub fn array<const N: usize>(input: &[u8]) -> Option<[Element<'_>; N]> {
    elements(input)?.try_into().ok()
}

/// 恰好是给定标签的元素各一个。
pub fn exact<const N: usize>(input: &[u8], tags: [u8; N]) -> Option<[Element<'_>; N]> {
    array(input).filter(|found| found.map(|element| element.tag) == tags)
}

/// 唯一一个元素的内容。
pub fn only(input: &[u8], tag: u8) -> Option<&[u8]> {
    exact(input, [tag]).map(|[element]| element.value)
}

/// 按给定的次序各至多一个，缺少的为 `None`。
pub fn fields<const N: usize>(input: &[u8], tags: [u8; N]) -> Option<[Option<Element<'_>>; N]> {
    let mut rest = elements(input)?.into_iter().peekable();
    let found = tags.map(|tag| rest.next_if(|element| element.tag == tag));
    rest.next().is_none().then_some(found)
}

/// 核对整数的内容。
pub fn integer(value: &[u8]) -> Option<&[u8]> {
    match value {
        [] | [0, 0..=0x7f, ..] | [0xff, 0x80..=0xff, ..] => None,
        _ => Some(value),
    }
}

/// 核对对象标识的内容。
pub fn oid(value: &[u8]) -> Option<&[u8]> {
    let mut start = true;
    for byte in value {
        if start && *byte == 0x80 {
            return None;
        }
        start = byte & 0x80 == 0;
    }
    (start && !value.is_empty()).then_some(value)
}

/// 位串中的各字节，未使用的位必须为零。
pub fn bits(value: &[u8]) -> Option<&[u8]> {
    let (unused, bits) = value.split_first()?;
    let clear = bits.last().map_or(0, |last| last.trailing_zeros());
    (*unused < 8 && clear >= u32::from(*unused)).then_some(bits)
}

/// 布尔值的内容。DER 规定真值为 0xff，有些工具写成别的非零值。
pub fn boolean(value: &[u8]) -> Option<bool> {
    let [value] = value else { return None };
    Some(*value != 0)
}
