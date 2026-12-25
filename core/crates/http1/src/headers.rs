//! 报文字段的有序集合。

use bytes::{Bytes, BytesMut};
use std::fmt;

/// 按收到的顺序保存字段名和值的原始字节，不合并重复字段，不改大小写。按名查找忽略大小写。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Headers(pub(crate) Vec<(Bytes, Bytes)>);

impl Headers {
    /// 第一个同名字段的值。
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.all(name).next()
    }

    /// 全部同名字段的值。
    pub fn all(&self, name: &str) -> impl Iterator<Item = &[u8]> {
        self.iter().filter(move |(field, _)| field.eq_ignore_ascii_case(name.as_bytes())).map(|(_, value)| value)
    }

    /// 把同名字段合起来看作逗号分隔的列表，判断其中有没有 `token`，忽略大小写。
    pub fn has_token(&self, name: &str, token: &str) -> bool {
        self.all(name).flat_map(items).any(|item| item.eq_ignore_ascii_case(token.as_bytes()))
    }

    /// 在末尾追加。名和值会原样写进报文，调用方保证其中没有换行等控制字符。
    pub fn push(&mut self, name: impl Into<Bytes>, value: impl Into<Bytes>) {
        self.0.push((name.into(), value.into()));
    }

    /// 删除全部同名字段。
    pub fn remove(&mut self, name: &str) {
        self.0.retain(|(field, _)| !field.eq_ignore_ascii_case(name.as_bytes()));
    }

    /// 按收到的顺序遍历名和值。
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.0.iter().map(|(name, value)| (&name[..], &value[..]))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 只显示字段名：值里可能有 Cookie 和授权凭据。
impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.iter().map(|(name, _)| name)).finish()
    }
}

/// 逗号分隔的各项，去掉两侧空白。
pub(crate) fn items(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value.split(|byte| *byte == b',').map(<[u8]>::trim_ascii)
}

pub(crate) fn write_fields<'a>(fields: impl Iterator<Item = (&'a [u8], &'a [u8])>, out: &mut BytesMut) {
    for (name, value) in fields {
        write_field(name, value, out);
    }
}

pub(crate) fn write_field(name: &[u8], value: &[u8], out: &mut BytesMut) {
    for part in [name, b": ", value, b"\r\n"] {
        out.extend_from_slice(part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(lines: &[(&'static str, &'static str)]) -> Headers {
        let mut headers = Headers::default();
        for (name, value) in lines {
            headers.push(*name, *value);
        }
        headers
    }

    #[test]
    fn fields_keep_their_order_spelling_and_repetition() {
        let mut headers = headers(&[("X-A", "1"), ("Host", "h"), ("x-a", "2")]);
        assert_eq!(headers.get("x-A"), Some(&b"1"[..]));
        assert_eq!(headers.all("X-a").collect::<Vec<_>>(), [b"1", b"2"]);
        assert_eq!(headers.iter().map(|(name, _)| name).collect::<Vec<_>>(), [&b"X-A"[..], b"Host", b"x-a"]);
        headers.remove("X-A");
        assert_eq!(headers.iter().collect::<Vec<_>>(), [(&b"Host"[..], &b"h"[..])]);
        headers.remove("HOST");
        assert!(headers.is_empty());
    }

    #[test]
    fn tokens_are_whole_list_items() {
        let headers = headers(&[("Connection", "X-Hop ,\tClose"), ("connection", ""), ("Connection", "keep-alive")]);
        for token in ["x-hop", "close", "Keep-Alive"] {
            assert!(headers.has_token("connection", token), "{token}");
        }
        for other in ["hop", "keep", "x-hop , close"] {
            assert!(!headers.has_token("connection", other), "{other}");
        }
    }
}
